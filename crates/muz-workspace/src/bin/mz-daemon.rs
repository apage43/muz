use anyhow::Result;
use muz_workspace::{DaemonServer, SupervisedWorkerPool, daemon_socket_path, worker::worker_main};
use std::{path::PathBuf, time::Duration};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("--worker")) {
        return worker_main();
    }
    let root = first.map(PathBuf::from).unwrap_or(std::env::current_dir()?);
    let socket = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| daemon_socket_path(None));
    let pool = SupervisedWorkerPool::new(
        std::env::current_exe()?,
        vec!["--worker".into()],
        Duration::from_secs(300),
    );
    Ok(DaemonServer::bind(&root, &socket, pool)?.serve()?)
}
