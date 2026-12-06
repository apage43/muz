//! Inspecting, stopping and restarting the daemon on a socket (`mz daemon status|stop|restart`
//! and the desk's restart control).
//!
//! A stop first asks the daemon to shut down (`DaemonRequest::Shutdown`). A daemon from
//! another build cannot read that request, and a hung one does not answer it, so the stop then
//! signals the daemon's process: `SIGTERM`, then `SIGKILL`. The process is found from the pid
//! the daemon writes into `<socket>.lock`, or, for a daemon too old to write it, from the
//! process table (an `mz-daemon` whose arguments name the socket).
use crate::{
    AttachError, DaemonClient, DaemonSpawn, attach_or_spawn,
    client::{ClientError, probe},
    daemon::ErrorCode,
    daemon_socket_path,
};
use muz_proto::{DAEMON_PROTOCOL_VERSION, DaemonRequest, DaemonResponse, DaemonStatus};
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// How long a daemon has to answer `Status` or `Shutdown`.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a daemon has to exit after `SIGTERM` before it gets `SIGKILL`.
const TERM_GRACE: Duration = Duration::from_secs(3);
/// How long a daemon has to disappear after `SIGKILL`.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// How long a daemon that accepted `Shutdown` has to exit before it is signalled: longer than
/// its own wait for running jobs.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// The daemon's process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonProcess {
    pub pid: u32,
    /// The program file it runs was replaced or deleted since it started (a rebuild).
    pub program_replaced: bool,
    /// The project directory it was started for, from its arguments.
    pub root: Option<PathBuf>,
}

/// What is known about the daemon on a socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonReport {
    pub socket: PathBuf,
    pub process: Option<DaemonProcess>,
    /// Its answer to `Status`; `None` when nothing answered or it speaks another protocol.
    pub status: Option<DaemonStatus>,
    /// Something listens on the socket but cannot serve this build's requests.
    pub other_build: bool,
}
impl DaemonReport {
    pub fn running(&self) -> bool {
        self.process.is_some() || self.status.is_some() || self.other_build
    }
    /// The project the daemon serves: from its answer, else from its arguments.
    pub fn root(&self) -> Option<PathBuf> {
        self.status
            .as_ref()
            .map(|s| PathBuf::from(&s.root))
            .or_else(|| self.process.as_ref().and_then(|p| p.root.clone()))
    }
}

/// Asks the daemon on `socket`, if any, what it is doing, and finds its process.
pub fn daemon_report(socket: &Path) -> DaemonReport {
    let (status, other_build) = match DaemonClient::connect_if_running(socket) {
        Err(_) => (None, false),
        Ok(mut conn) => match conn.call(&DaemonRequest::Status, ANSWER_TIMEOUT) {
            Ok(DaemonResponse::Status(status)) if status.protocol == DAEMON_PROTOCOL_VERSION => {
                (Some(status), false)
            }
            // A timeout is a hung daemon, not another build; everything else here is.
            Err(ClientError::Timeout(_)) => (None, false),
            _ => (None, true),
        },
    };
    DaemonReport {
        socket: socket.to_owned(),
        process: find_process(socket),
        status,
        other_build,
    }
}

/// How [`stop_daemon`] behaves.
#[derive(Clone, Copy, Debug)]
pub struct StopOptions {
    /// Cancel running jobs instead of refusing to stop while they run.
    pub force: bool,
    /// How long a daemon that accepted `Shutdown` has to exit before it is signalled.
    pub timeout: Duration,
}
impl Default for StopOptions {
    fn default() -> Self {
        Self {
            force: false,
            timeout: DEFAULT_STOP_TIMEOUT,
        }
    }
}

/// How a daemon was stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopMethod {
    /// It accepted `Shutdown` and exited.
    Requested,
    /// It exited on `SIGTERM`.
    Terminated,
    /// It needed `SIGKILL`.
    Killed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped {
    pub pid: Option<u32>,
    pub method: StopMethod,
}

#[derive(Debug, thiserror::Error)]
pub enum StopError {
    /// The daemon refused: jobs are running and `force` was not set.
    #[error("{message}")]
    Busy { message: String },
    /// The daemon cannot take `Shutdown` and its process cannot be found to signal.
    #[error("mz-daemon on `{}` did not stop and its process could not be located", socket.display())]
    NoProcess { socket: PathBuf },
    #[error("could not signal mz-daemon (pid {pid}): {source}")]
    Signal { pid: u32, source: io::Error },
    #[error("mz-daemon (pid {pid}) is still running after {waited:?}")]
    StillRunning { pid: u32, waited: Duration },
}

/// Stops the daemon on `socket`. `Ok(None)` when none was running.
pub fn stop_daemon(socket: &Path, options: StopOptions) -> Result<Option<Stopped>, StopError> {
    let process = find_process(socket).map(|p| p.pid);
    let accepted = match DaemonClient::connect_if_running(socket) {
        Err(_) => None,
        Ok(mut conn) => match conn.call(
            &DaemonRequest::Shutdown {
                force: options.force,
            },
            ANSWER_TIMEOUT,
        ) {
            Ok(DaemonResponse::ShuttingDown { pid }) => Some(pid),
            Ok(DaemonResponse::Error { code, message })
                if ErrorCode::parse(&code) == ErrorCode::Busy =>
            {
                return Err(StopError::Busy { message });
            }
            // Another build (it cannot parse `Shutdown`), or a hung daemon: signal it.
            _ => None,
        },
    };
    if let Some(pid) = accepted
        && wait_gone(pid, options.timeout)
    {
        return Ok(Some(Stopped {
            pid: Some(pid),
            method: StopMethod::Requested,
        }));
    }
    let Some(pid) = accepted.or(process) else {
        return if DaemonClient::connect_if_running(socket).is_ok() {
            Err(StopError::NoProcess {
                socket: socket.to_owned(),
            })
        } else {
            Ok(None)
        };
    };
    if !alive(pid) {
        return Ok(Some(Stopped {
            pid: Some(pid),
            method: StopMethod::Requested,
        }));
    }
    signal(pid, libc::SIGTERM)?;
    if wait_gone(pid, TERM_GRACE) {
        return Ok(Some(Stopped {
            pid: Some(pid),
            method: StopMethod::Terminated,
        }));
    }
    signal(pid, libc::SIGKILL)?;
    if wait_gone(pid, KILL_GRACE) {
        return Ok(Some(Stopped {
            pid: Some(pid),
            method: StopMethod::Killed,
        }));
    }
    Err(StopError::StillRunning {
        pid,
        waited: TERM_GRACE + KILL_GRACE,
    })
}

/// What [`restart_daemon`] did.
#[derive(Debug)]
pub struct Restarted {
    pub stopped: Option<Stopped>,
    /// The project the new daemon serves.
    pub root: PathBuf,
    /// The new daemon's process id.
    pub pid: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum RestartError {
    #[error(transparent)]
    Stop(#[from] StopError),
    /// No project was given and the stopped daemon's could not be found.
    #[error(
        "no project directory specified and the previous mz-daemon's project could not be determined"
    )]
    NoRoot,
    #[error(transparent)]
    Start(#[from] AttachError),
}

/// Stops the daemon on `socket` and starts one with `spawn` for `root`, or for the project
/// the stopped daemon served when `root` is `None`.
pub fn restart_daemon(
    socket: &Path,
    root: Option<&Path>,
    spawn: &DaemonSpawn,
    options: StopOptions,
    label: &str,
) -> Result<Restarted, RestartError> {
    let root = match root {
        Some(root) => root.to_owned(),
        None => daemon_report(socket).root().ok_or(RestartError::NoRoot)?,
    };
    let stopped = stop_daemon(socket, options)?;
    let attached = attach_or_spawn(&root, socket, spawn, label)?;
    let pid = match attached.spawned {
        Some(pid) => pid,
        None => probe(socket, ANSWER_TIMEOUT)
            .map_err(AttachError::from)?
            .map_or(0, |info| info.pid),
    };
    drop(attached);
    Ok(Restarted { stopped, pid, root })
}

/// The `mz-daemon` process that owns `socket`: the pid in `<socket>.lock` when that process
/// is an `mz-daemon`, else an `mz-daemon` whose arguments name `socket`.
pub fn find_process(socket: &Path) -> Option<DaemonProcess> {
    let from_lock = fs::read_to_string(socket.with_extension("lock"))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|&pid| daemon_args(pid).is_some());
    let pid = from_lock.or_else(|| {
        fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let args = daemon_args(pid)?;
            serves_socket(&args, socket).then_some(pid)
        })
    })?;
    if !alive(pid) {
        return None;
    }
    let args = daemon_args(pid)?;
    Some(DaemonProcess {
        pid,
        program_replaced: fs::read_link(format!("/proc/{pid}/exe"))
            .is_ok_and(|exe| exe.to_string_lossy().ends_with(" (deleted)")),
        root: args
            .first()
            .filter(|a| !a.starts_with('-'))
            .map(PathBuf::from),
    })
}

/// The arguments (after the program) of `pid` when it is an `mz-daemon` serving a project.
fn daemon_args(pid: u32) -> Option<Vec<String>> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut args = cmdline
        .split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned());
    let program = args.next()?;
    if Path::new(&program).file_name()? != "mz-daemon" {
        return None;
    }
    let args: Vec<String> = args.collect();
    // Workers and `--status` are the same program, not the daemon.
    (!args.first().is_some_and(|a| a.starts_with("--"))).then_some(args)
}

/// `mz-daemon [ROOT] [SOCKET]` serves `socket`: named, or the default when not named.
fn serves_socket(args: &[String], socket: &Path) -> bool {
    match args.get(1) {
        Some(named) => Path::new(named) == socket,
        None => socket == daemon_socket_path(None),
    }
}

/// The process exists and is not a zombie.
fn alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The state follows the parenthesised command name.
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state != "Z" && state != "X"),
        Err(_) => false,
    }
}

fn wait_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn signal(pid: u32, signal: libc::c_int) -> Result<(), StopError> {
    let pid_t = libc::pid_t::try_from(pid).map_err(|_| StopError::Signal {
        pid,
        source: io::Error::from(io::ErrorKind::InvalidInput),
    })?;
    // SAFETY: `kill` has no memory-safety preconditions.
    if unsafe { libc::kill(pid_t, signal) } == 0 {
        return Ok(());
    }
    let source = io::Error::last_os_error();
    // Already gone between the check and the signal.
    if source.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(StopError::Signal { pid, source })
}
