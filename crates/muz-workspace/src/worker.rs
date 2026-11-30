use anyhow::{Result, ensure};
use muz_proto::{DaemonRequest, DaemonResponse};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

#[path = "worker_jobs.rs"]
mod jobs;

pub struct SupervisedWorkerPool {
    program: PathBuf,
    args: Vec<OsString>,
    timeout: Duration,
    worker_crash_count: AtomicU64,
    slots: std::sync::Mutex<usize>,
    available: std::sync::Condvar,
}
impl SupervisedWorkerPool {
    pub fn new(program: impl Into<PathBuf>, args: Vec<OsString>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            args,
            timeout,
            worker_crash_count: AtomicU64::new(0),
            slots: std::sync::Mutex::new(
                std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .clamp(1, 4),
            ),
            available: Default::default(),
        }
    }
    pub fn worker_crash_count(&self) -> u64 {
        self.worker_crash_count.load(Ordering::Relaxed)
    }
    pub fn execute(&self, root: &Path, request: &DaemonRequest) -> DaemonResponse {
        let mut slots = self
            .available
            .wait_while(self.slots.lock().unwrap(), |n| *n == 0)
            .unwrap();
        *slots -= 1;
        drop(slots);
        let result = self.run(root, request);
        *self.slots.lock().unwrap() += 1;
        self.available.notify_one();
        result.unwrap_or_else(|e| {
            self.worker_crash_count.fetch_add(1, Ordering::Relaxed);
            DaemonResponse::Error {
                code: "worker.crashed".into(),
                message: e.to_string(),
            }
        })
    }
    fn run(&self, root: &Path, request: &DaemonRequest) -> Result<DaemonResponse> {
        let (mut stream, peer) = UnixStream::pair()?;
        let input: std::os::fd::OwnedFd = peer.try_clone()?.into();
        let output: std::os::fd::OwnedFd = peer.into();
        let mut child = ChildGuard(Some(
            Command::new(&self.program)
                .args(&self.args)
                .current_dir(root)
                .process_group(0)
                .stdin(Stdio::from(input))
                .stdout(Stdio::from(output))
                .stderr(Stdio::null())
                .spawn()?,
        ));
        let deadline = Instant::now() + self.timeout;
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
            ensure!(n > 0, "worker.closed");
            bytes = &bytes[n..];
        }
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut response = Vec::new();
        let mut buf = [0; 8192];
        loop {
            stream.set_read_timeout(Some(remaining()?))?;
            let n = stream.read(&mut buf)?;
            if n == 0 {
                break;
            }
            ensure!(
                response.len() + n <= crate::daemon::FRAME_LIMIT,
                "worker.frame"
            );
            response.extend_from_slice(&buf[..n]);
        }
        loop {
            if let Some(status) = child.0.as_mut().unwrap().try_wait()? {
                child.0.take();
                ensure!(status.success(), "{status}");
                return Ok(serde_json::from_slice(&response)?);
            }
            thread::sleep(remaining()?.min(Duration::from_millis(1)));
        }
    }
}
struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
        }
    }
}
pub fn worker_main() -> Result<()> {
    let request = serde_json::from_reader(
        io::stdin()
            .lock()
            .take(crate::daemon::FRAME_LIMIT as u64 + 1),
    )?;
    let result = jobs::execute(Path::new("."), request).unwrap_or_else(|e| DaemonResponse::Error {
        code: "target.failed".into(),
        message: e.to_string(),
    });
    Ok(serde_json::to_writer(io::stdout().lock(), &result)?)
}
