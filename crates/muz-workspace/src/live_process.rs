//! One dedicated, full-duplex Unix socket per live engine. An attached Desk
//! consumes its transport session. A detached Desk uses a private socketpair.
//! No worker listener, command-line endpoint, plugin stdout or audio buffers
//! are involved in the control channel.
use crate::client::{Session, random_u64};
use anyhow::{Context, Result, ensure};
use muz_proto::live::Epoch;
use std::{
    fs::File,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const START: Duration = Duration::from_secs(5);
const STOP: Duration = Duration::from_millis(750);
const TICK: Duration = Duration::from_millis(25);
const EPOCH: &str = "MZ_LIVE_ENGINE_EPOCH";

pub struct LiveProcess {
    epoch: Epoch,
    pid: u32,
    stream: UnixStream,
    stopped: bool,
}

impl LiveProcess {
    /// The supplied program is only used without a daemon. The lease stays
    /// bound to this connection until the supervisor has reaped the worker.
    pub fn start(session: Option<Session>, program: &Path) -> Result<Self> {
        let (epoch, stream) = match session.filter(Session::is_daemon) {
            Some(session) => session.into_live_channel()?,
            None => detached(program)?,
        };
        let mut process = Self {
            epoch,
            pid: 0,
            stream,
            stopped: false,
        };
        process.pid =
            handshake(&mut process.stream, epoch, true).context("starting the live engine")?;
        Ok(process)
    }

    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// Worker-reported process ID for diagnostics. The supervisor retains
    /// the actual child handle and exclusively owns shutdown and reaping.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// Stop an idle or wedged engine, including outstanding socket clones.
    /// Avoid joining a control reader that may itself be waiting on the engine.
    pub fn shutdown(&mut self) {
        if !self.stopped {
            self.stopped = true;
            // A half-close allows the engine a short graceful EOF path. The
            // supervisor independently observes it even if the engine is hung.
            let _ = self.stream.shutdown(Shutdown::Write);
            let _ = disconnected(&self.stream, STOP);
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for LiveProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The authenticated generation in this process, or zero outside a worker.
pub fn worker_generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Entry point for `mz live-engine`, before loading plugins or opening a device.
/// The supervisor alone supplies a connected socket and its expected epoch.
pub fn worker_channel() -> Result<(Epoch, UnixStream)> {
    let epoch: Epoch =
        serde_json::from_str(&std::env::var(EPOCH).context("missing live supervisor")?)?;
    let stdin = io::stdin();
    let mut stream = UnixStream::from(stdin.as_fd().try_clone_to_owned()?);
    stream
        .peer_addr()
        .context("live input must be a connected Unix socket")?;
    // The clone is close-on-exec. Retire fd 0 so a plugin cannot accidentally
    // read the control channel or pass it to a subprocess as standard input.
    let null = File::open("/dev/null")?;
    // SAFETY: both descriptors are open, and fd 0 remains open after dup2.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    handshake(&mut stream, epoch, false)?;
    GENERATION.store(epoch.generation, Ordering::Release);
    Ok((epoch, stream))
}

// The inherited socket is the capability. Both peers must also present the
// same fixed-size version and epoch before any command bytes are consumed.
fn handshake(stream: &mut UnixStream, epoch: Epoch, client: bool) -> Result<u32> {
    let mut hello = [0u8; 36];
    hello[..8].copy_from_slice(b"MZDESK06");
    hello[8..16].copy_from_slice(&epoch.generation.to_le_bytes());
    hello[16..24].copy_from_slice(&epoch.client_id.to_le_bytes());
    hello[24..32].copy_from_slice(&epoch.lease_epoch.to_le_bytes());
    stream.set_write_timeout(Some(START))?;
    if client {
        stream.write_all(&hello)?;
        hello[..8].copy_from_slice(b"MZLIVE06");
    }
    let mut incoming = [0u8; 36];
    let mut rest = &mut incoming[..];
    let until = Instant::now() + START;
    while !rest.is_empty() {
        let remaining = until.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "live handshake timed out");
        stream.set_read_timeout(Some(remaining))?;
        let n = stream.read(rest)?;
        ensure!(n != 0, "live engine disconnected during handshake");
        rest = &mut rest[n..];
    }
    ensure!(
        incoming[..32] == hello[..32],
        "live engine protocol or epoch mismatch"
    );
    let pid = if client {
        let pid = u32::from_le_bytes(incoming[32..].try_into()?);
        ensure!(pid != 0, "missing live worker identity");
        pid
    } else {
        hello[..8].copy_from_slice(b"MZLIVE06");
        let pid = std::process::id();
        hello[32..].copy_from_slice(&pid.to_le_bytes());
        stream.write_all(&hello)?;
        pid
    };
    stream.set_write_timeout(None)?;
    stream.set_read_timeout(None)?;
    Ok(pid)
}

// Recovery accepts strictly newer generations, even when the next supervisor
// is a restarted daemon or Desk itself. CLOCK_MONOTONIC is shared across
// processes for the boot, unlike Instant's origin or an application counter.
pub(crate) fn next_generation() -> Result<u64> {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: a successful call initializes the entire timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let time = unsafe { time.assume_init() };
    let nanos = Duration::new(time.tv_sec as u64, time.tv_nsec as u32).as_nanos() as u64;
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let generation = nanos.max(last.checked_add(1).context("live generation exhausted")?);
        match LAST.compare_exchange_weak(last, generation, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(generation),
            Err(value) => last = value,
        }
    }
}

fn detached(program: &Path) -> Result<(Epoch, UnixStream)> {
    let epoch = Epoch {
        generation: next_generation()?,
        client_id: random_u64().max(1),
        lease_epoch: 1,
    };
    let (desk, engine) = UnixStream::pair()?;
    let program = program.to_owned();
    let (ready, launched) = mpsc::sync_channel(1);
    // Linux ties parent death to the thread that spawned the child. A
    // short-lived launcher thread must be able to hand LiveProcess to Desk.
    thread::Builder::new()
        .name("mz-live-supervisor".into())
        .spawn(move || match Supervisor::spawn(&program, epoch, &engine) {
            Ok(child) => {
                if ready.send(Ok(())).is_ok() {
                    child.run(&engine, || false);
                }
            }
            Err(e) => {
                let _ = ready.send(Err(e));
            }
        })?;
    launched.recv_timeout(START)??;
    Ok((epoch, desk))
}

pub(crate) struct Supervisor(Child);

impl Supervisor {
    pub(crate) fn spawn(program: &Path, epoch: Epoch, stream: &UnixStream) -> Result<Self> {
        let mut command = Command::new(program);
        command
            .arg("live-engine")
            .env(EPOCH, serde_json::to_string(&epoch)?)
            .stdin(Stdio::from(OwnedFd::from(stream.try_clone()?)))
            .stdout(Stdio::null());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let parent = std::process::id();
            // SAFETY: only raw, allocation-free syscalls between fork and exec.
            // Check getppid after arming the signal to close the parent-exit race.
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }
        Ok(Self(command.spawn().with_context(|| {
            format!("launching {} live-engine", program.display())
        })?))
    }

    pub(crate) fn run(mut self, socket: &UnixStream, stopping: impl Fn() -> bool) {
        while !stopping() && matches!(self.0.try_wait(), Ok(None)) {
            if disconnected(socket, TICK).unwrap_or(true) {
                // Allow the worker's normal EOF cleanup to finish first.
                for _ in 0..6 {
                    if !matches!(self.0.try_wait(), Ok(None)) {
                        break;
                    }
                    thread::sleep(TICK);
                }
                break;
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Child remembers a successful try_wait and will not signal a reused PID.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Observe peer loss without reading any command bytes or requiring the worker
/// to make progress. Linux also reports a half-close with unread bytes queued.
fn disconnected(socket: &UnixStream, timeout: Duration) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    let events = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let events = 0;
    let mut fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: fd points to exactly one initialized pollfd, valid for this call.
    let result = unsafe { libc::poll(&mut fd, 1, timeout.as_millis() as libc::c_int) };
    if result < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(result > 0)
}
