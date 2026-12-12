//! `mz-daemon [ROOT] [SOCKET]`   serve the project at ROOT (default: current directory)
//! `mz-daemon --status [SOCKET]` print the daemon and telemetry state as JSON
//! `mz-daemon --worker`          internal: run one supervised job from stdin
use anyhow::Result;
use muz_workspace::{
    DaemonServer, SupervisedWorkerPool, TelemetryRead,
    client::{DEFAULT_REQUEST_TIMEOUT, probe, read_telemetry},
    daemon_socket_path,
    worker::worker_main,
};
use std::{ffi::OsStr, io, path::PathBuf, time::Duration};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    match first.as_deref().and_then(OsStr::to_str) {
        Some("--worker") => return worker_main(),
        Some("--status") => {
            let socket = args
                .next()
                .map(PathBuf::from)
                .unwrap_or_else(|| daemon_socket_path(None));
            return status(&socket);
        }
        _ => {}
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

fn status(socket: &std::path::Path) -> Result<()> {
    let daemon = match probe(socket, DEFAULT_REQUEST_TIMEOUT)? {
        Some(info) => serde_json::json!({
            "running": true,
            "root": info.root,
            "protocol": info.protocol,
            "revision": info.revision,
            "lease_epoch": info.lease_epoch,
        }),
        None => serde_json::json!({ "running": false }),
    };
    let telemetry = match read_telemetry(socket.parent()) {
        Ok(read) => {
            let state = match read {
                TelemetryRead::Live(_) => "live",
                TelemetryRead::Idle(_) => "idle",
                TelemetryRead::Stale(_) => "stale",
            };
            let s = read.snapshot();
            serde_json::json!({
                "state": state,
                "generation": s.generation,
                "playing": s.playing != 0,
                "sample_rate": s.sample_rate,
                "current_frame": s.current_frame,
                "current_tick": s.current_tick,
                "underrun_count": s.underrun_count,
                "missing_frames": s.missing_frames,
                "cpu_load_permille": s.cpu_load_permille,
                "peak_load_permille": s.peak_load_permille,
                "skipped_checkpoints": s.skipped_checkpoints,
                "active_strips": s.active_strips,
                "master_peak": [s.master_peak_l, s.master_peak_r],
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::json!({ "state": "absent" }),
        Err(e) => return Err(e.into()),
    };
    println!(
        "{}",
        serde_json::json!({ "socket": socket, "daemon": daemon, "telemetry": telemetry })
    );
    Ok(())
}
