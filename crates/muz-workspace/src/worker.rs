//! Supervised out-of-process workers for renders, checks and plugin scans.
//!
//! Each job runs in a fresh child process in its own process group. A job that crashes the
//! worker (signal, abort, non-zero exit), hangs past the timeout, or answers with garbage is
//! reported as a typed `WorkerFailure` (`DaemonResponse::Error` with a `worker.*` code and the
//! tail of the worker's stderr); the pool and the daemon carry on with the next job.
use crate::daemon::{ErrorCode, FRAME_LIMIT};
use anyhow::Result;
use muz_proto::{DaemonRequest, DaemonResponse};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::unix::{net::UnixStream, process::CommandExt, process::ExitStatusExt},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, Command, ExitStatus, Stdio},
    sync::{
        Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[path = "worker_jobs.rs"]
mod jobs;

/// Bytes of worker stderr kept for a failure report.
const STDERR_TAIL: usize = 4096;
/// Default limit for one `Render` job: a long piece with many stems renders for minutes.
pub const DEFAULT_RENDER_JOB_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);

/// Why a supervised job produced no response.
#[derive(Debug, thiserror::Error)]
pub enum WorkerFailure {
    #[error("worker could not start: {0}")]
    Spawn(io::Error),
    #[error("worker timed out after {timeout:?}{}", tail_suffix(stderr_tail))]
    Timeout {
        timeout: Duration,
        stderr_tail: String,
    },
    #[error("worker killed by signal {signal}{}{}", signal_name(*signal).map(|n| format!(" ({n})")).unwrap_or_default(), tail_suffix(stderr_tail))]
    Signal { signal: i32, stderr_tail: String },
    #[error("worker exited with status {code}{}", tail_suffix(stderr_tail))]
    Exit { code: i32, stderr_tail: String },
    #[error("invalid worker response frame: {detail}{}", tail_suffix(stderr_tail))]
    Protocol { detail: String, stderr_tail: String },
    #[error("worker pipe failed: {source}{}", tail_suffix(stderr_tail))]
    Io {
        source: io::Error,
        stderr_tail: String,
    },
    /// The client that asked for the job went away; the worker was killed.
    #[error("job cancelled: client disconnected")]
    Cancelled,
}
impl WorkerFailure {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Spawn(_) => ErrorCode::WorkerSpawn,
            Self::Timeout { .. } => ErrorCode::WorkerTimeout,
            Self::Signal { .. } | Self::Exit { .. } | Self::Io { .. } => ErrorCode::WorkerCrashed,
            Self::Protocol { .. } => ErrorCode::WorkerProtocol,
            Self::Cancelled => ErrorCode::WorkerCancelled,
        }
    }
    pub fn stderr_tail(&self) -> &str {
        match self {
            Self::Spawn(_) | Self::Cancelled => "",
            Self::Timeout { stderr_tail, .. }
            | Self::Signal { stderr_tail, .. }
            | Self::Exit { stderr_tail, .. }
            | Self::Protocol { stderr_tail, .. }
            | Self::Io { stderr_tail, .. } => stderr_tail,
        }
    }
}
fn tail_suffix(tail: &str) -> String {
    if tail.is_empty() {
        String::new()
    } else {
        format!("\n{tail}")
    }
}
fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        libc::SIGABRT => "SIGABRT",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGBUS => "SIGBUS",
        libc::SIGILL => "SIGILL",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGTERM => "SIGTERM",
        _ => return None,
    })
}

pub struct SupervisedWorkerPool {
    program: PathBuf,
    args: Vec<OsString>,
    timeout: Duration,
    render_timeout: Duration,
    worker_crash_count: AtomicU64,
    slots: Mutex<usize>,
    available: Condvar,
}
impl SupervisedWorkerPool {
    pub fn new(program: impl Into<PathBuf>, args: Vec<OsString>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            args,
            render_timeout: timeout.max(DEFAULT_RENDER_JOB_TIMEOUT),
            timeout,
            worker_crash_count: AtomicU64::new(0),
            slots: Mutex::new(
                std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .clamp(1, 4),
            ),
            available: Default::default(),
        }
    }
    /// Limit for `Render` jobs (default [`DEFAULT_RENDER_JOB_TIMEOUT`]); other jobs keep the
    /// pool's timeout.
    pub fn with_render_timeout(mut self, timeout: Duration) -> Self {
        self.render_timeout = timeout;
        self
    }
    fn timeout_for(&self, request: &DaemonRequest) -> Duration {
        match request {
            DaemonRequest::Render(_) => self.render_timeout,
            _ => self.timeout,
        }
    }
    /// Jobs that ended in a `WorkerFailure` since the pool was created.
    pub fn worker_crash_count(&self) -> u64 {
        self.worker_crash_count.load(Ordering::Relaxed)
    }
    pub fn execute(&self, root: &Path, request: &DaemonRequest) -> DaemonResponse {
        self.execute_cancellable(root, request, &AtomicBool::new(false))
    }
    /// [`Self::execute`], killing the worker as soon as `cancel` is set.
    pub fn execute_cancellable(
        &self,
        root: &Path,
        request: &DaemonRequest,
        cancel: &AtomicBool,
    ) -> DaemonResponse {
        match self.try_execute_cancellable(root, request, cancel) {
            Ok(response) => response,
            Err(failure) => DaemonResponse::Error {
                code: failure.code().as_str().into(),
                message: failure.to_string(),
            },
        }
    }
    /// Runs one job in a fresh worker process.
    pub fn try_execute(
        &self,
        root: &Path,
        request: &DaemonRequest,
    ) -> Result<DaemonResponse, WorkerFailure> {
        self.try_execute_cancellable(root, request, &AtomicBool::new(false))
    }
    /// [`Self::try_execute`], killing the worker (`WorkerFailure::Cancelled`) as soon as
    /// `cancel` is set.
    pub fn try_execute_cancellable(
        &self,
        root: &Path,
        request: &DaemonRequest,
        cancel: &AtomicBool,
    ) -> Result<DaemonResponse, WorkerFailure> {
        let mut slots = self
            .available
            .wait_while(
                self.slots.lock().unwrap_or_else(PoisonError::into_inner),
                |n| *n == 0,
            )
            .unwrap_or_else(PoisonError::into_inner);
        *slots -= 1;
        drop(slots);
        let result = if cancel.load(Ordering::SeqCst) {
            Err(WorkerFailure::Cancelled)
        } else {
            self.run(root, request, cancel)
        };
        *self.slots.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.available.notify_one();
        if result
            .as_ref()
            .is_err_and(|f| !matches!(f, WorkerFailure::Cancelled))
        {
            self.worker_crash_count.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
    fn run(
        &self,
        root: &Path,
        request: &DaemonRequest,
        cancel: &AtomicBool,
    ) -> Result<DaemonResponse, WorkerFailure> {
        let (mut stream, peer) = UnixStream::pair().map_err(WorkerFailure::Spawn)?;
        let input: std::os::fd::OwnedFd = peer.try_clone().map_err(WorkerFailure::Spawn)?.into();
        let output: std::os::fd::OwnedFd = peer.into();
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(root)
            .process_group(0)
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(output))
            .stderr(Stdio::piped());
        // The worker sees the asking client's environment, not the daemon's.
        if let Some(context) = crate::attach::job_context(request) {
            for (name, _) in std::env::vars_os() {
                if name.to_str().is_some_and(crate::attach::is_forwarded_var) {
                    command.env_remove(name);
                }
            }
            command.envs(
                context
                    .env
                    .iter()
                    .filter(|(name, _)| crate::attach::is_forwarded_var(name))
                    .map(|(name, value)| (name, value)),
            );
        }
        let mut child = command.spawn().map_err(WorkerFailure::Spawn)?;
        let stderr = StderrTail::start(child.stderr.take());
        let pid = child.id();
        let mut child = ChildGuard(Some(child));
        let timeout = self.timeout_for(request);
        let deadline = Instant::now() + timeout;
        let exchanged = exchange(&mut stream, request, deadline, || {
            if cancel.load(Ordering::SeqCst) {
                return Err(io::Error::other("worker.cancelled"));
            }
            exited(pid)
        });
        if exchanged.is_err() && cancel.load(Ordering::SeqCst) {
            drop(child); // kills and reaps the whole group
            return Err(WorkerFailure::Cancelled);
        }
        let status = child.wait_until(deadline);
        drop(child); // kills and reaps the group if the worker outlived the deadline
        let stderr_tail = stderr.finish();
        let status = match status {
            Ok(Some(status)) => status,
            Ok(None) => {
                return Err(WorkerFailure::Timeout {
                    timeout,
                    stderr_tail,
                });
            }
            Err(source) => {
                return Err(WorkerFailure::Io {
                    source,
                    stderr_tail,
                });
            }
        };
        if let Some(signal) = status.signal() {
            return Err(WorkerFailure::Signal {
                signal,
                stderr_tail,
            });
        }
        if !status.success() {
            return Err(WorkerFailure::Exit {
                code: status.code().unwrap_or(-1),
                stderr_tail,
            });
        }
        match exchanged {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| WorkerFailure::Protocol {
                detail: e.to_string(),
                stderr_tail,
            }),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(WorkerFailure::Timeout {
                timeout,
                stderr_tail,
            }),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Err(WorkerFailure::Protocol {
                detail: e.to_string(),
                stderr_tail,
            }),
            Err(source) => Err(WorkerFailure::Io {
                source,
                stderr_tail,
            }),
        }
    }
}

/// How often a response read wakes up to see whether the worker has exited.
const EXIT_POLL: Duration = Duration::from_millis(20);

/// Sends the request and reads the response: one newline-terminated frame, or whatever the
/// worker wrote before it closed its end or exited. The end of the pipe is not waited for,
/// because a child the job left behind may hold it open; the exit status tells the rest.
fn exchange(
    stream: &mut UnixStream,
    request: &DaemonRequest,
    deadline: Instant,
    mut exited: impl FnMut() -> io::Result<bool>,
) -> io::Result<Vec<u8>> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
    };
    let mut input = serde_json::to_vec(request)?;
    input.push(b'\n');
    let mut bytes = input.as_slice();
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining()?))?;
        let n = stream.write(bytes)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = Vec::new();
    let mut buf = [0; 8192];
    let mut worker_gone = false;
    loop {
        if worker_gone {
            // Everything the worker wrote is already buffered: drain it without waiting.
            stream.set_nonblocking(true)?;
        } else {
            stream.set_read_timeout(Some(remaining()?.min(EXIT_POLL)))?;
        }
        let n = match stream.read(&mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if worker_gone {
                    return Ok(response);
                }
                worker_gone = exited()?;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // The worker closed its end without reading all of its input (it answered early
            // or died): what it sent is all there is; its exit status tells the rest.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(response),
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Ok(response);
        }
        if response.len() + n > FRAME_LIMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "worker.frame"));
        }
        response.extend_from_slice(&buf[..n]);
        if let Some(end) = response.iter().position(|&b| b == b'\n') {
            response.truncate(end + 1);
            return Ok(response);
        }
    }
}

/// Whether the worker has exited, without reaping it (the process group id stays reserved
/// until the group is killed).
fn exited(pid: u32) -> io::Result<bool> {
    // SAFETY: zeroed `siginfo_t` is valid; `waitid` writes it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG;
    if unsafe { libc::waitid(libc::P_PID, pid, &mut info, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `si_pid` is valid to read after a successful `waitid`.
    Ok(unsafe { info.si_pid() } != 0)
}

/// Collects the last `STDERR_TAIL` bytes of the worker's stderr on a helper thread.
struct StderrTail(Option<mpsc::Receiver<Vec<u8>>>);
impl StderrTail {
    fn start(stderr: Option<ChildStderr>) -> Self {
        let Some(mut stderr) = stderr else {
            return Self(None);
        };
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new().spawn(move || {
            let mut tail = Vec::new();
            let mut buf = [0; 4096];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > 2 * STDERR_TAIL {
                    tail.drain(..tail.len() - STDERR_TAIL);
                }
            }
            let _ = tx.send(tail);
        });
        Self(spawned.ok().map(|_| rx))
    }
    /// Called after the whole process group is gone, so the pipe has reached EOF.
    fn finish(self) -> String {
        let Some(rx) = self.0 else {
            return String::new();
        };
        let tail = rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
        let tail = &tail[tail.len().saturating_sub(STDERR_TAIL)..];
        String::from_utf8_lossy(tail).trim_end().to_owned()
    }
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    /// Waits for the worker to exit, then kills whatever else is left in its process group
    /// and reaps it. `Ok(None)` when the deadline passed first (the group is killed).
    fn wait_until(&mut self, deadline: Instant) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.0.as_mut() else {
            return Ok(None);
        };
        let pid = child.id();
        loop {
            // Detect exit without reaping, so the process group id cannot be reused before
            // the group is killed below.
            if exited(pid)? {
                break;
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(1));
        }
        let mut child = self.0.take().unwrap();
        kill_group(pid);
        child.wait().map(Some)
    }
}
fn kill_group(pid: u32) {
    // SAFETY: plain syscall; the group id is still reserved by the unreaped leader.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            kill_group(child.id());
            let _ = child.wait();
        }
    }
}

/// Runs one job in the calling process (what a worker process does with its request).
pub fn run_job(root: &Path, request: DaemonRequest) -> Result<DaemonResponse> {
    jobs::execute(root, request)
}

/// Entry point of `mz-daemon --worker`: reads one request from stdin, runs it, writes one
/// response to stdout.
pub fn worker_main() -> Result<()> {
    worker_main_with(|request| run_job(Path::new("."), request))
}

/// Worker entry point with a custom job. A job error becomes `target.failed`; a panic becomes
/// `worker.panicked` with the panic message (the panic hook's report goes to stderr, which
/// the supervisor captures).
pub fn worker_main_with(job: impl FnOnce(DaemonRequest) -> Result<DaemonResponse>) -> Result<()> {
    let request: DaemonRequest =
        serde_json::from_reader(io::stdin().lock().take(FRAME_LIMIT as u64 + 1))?;
    let mut frame_out = redirect_stdout_to_stderr()?;
    let response = match catch_unwind(AssertUnwindSafe(|| job(request))) {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => DaemonResponse::Error {
            code: ErrorCode::TargetFailed.as_str().into(),
            message: format!("{e:#}"),
        },
        Err(payload) => DaemonResponse::Error {
            code: ErrorCode::WorkerPanicked.as_str().into(),
            message: payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default(),
        },
    };
    // One newline-terminated frame: the supervisor stops reading at the newline.
    let mut frame = serde_json::to_vec(&response)?;
    frame.push(b'\n');
    frame_out.write_all(&frame)?;
    Ok(frame_out.flush()?)
}

/// Points stdout at stderr and returns the original stdout (close-on-exec), so whatever a job
/// prints (a plugin, a vocal backend) lands in the stderr tail instead of corrupting the
/// response frame, and child processes never inherit the response pipe.
fn redirect_stdout_to_stderr() -> io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    io::stdout().lock().flush()?;
    // SAFETY: plain descriptor syscalls on the process's own standard descriptors.
    let saved = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    if saved < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        let error = io::Error::last_os_error();
        unsafe { libc::close(saved) };
        return Err(error);
    }
    // SAFETY: `saved` is a fresh descriptor this function owns.
    Ok(unsafe { std::fs::File::from_raw_fd(saved) })
}
