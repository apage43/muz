//! Start the real CLI in a private runtime with a silent sink and a synthetic plugin.
#![cfg(all(feature = "desk", target_os = "linux"))]
#![allow(non_snake_case)]

use anyhow::{Context, Result, ensure};
use muz_proto::{DaemonRequest, DaemonResponse};
use muz_workspace::{
    ClientConfig, DaemonServer, Session, SupervisedWorkerPool, client::probe,
    live_process::LiveProcess,
};
use std::{
    fs,
    io::Read,
    net::Shutdown,
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

#[path = "F3_live_engine/fixture.rs"]
mod fixture;

const MZ: &str = env!("CARGO_BIN_EXE_mz");
const SOCKET: &str = "run/mz/daemon.sock";
const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn live_engine_replacement() -> Result<()> {
    // This integration binary also runs the service. Private hard links give
    // it a trusted sibling executable without touching a user's bin directory.
    let test = std::env::current_exe()?;
    match test.file_name().and_then(|name| name.to_str()) {
        Some("fixture-daemon") => {
            let pool = SupervisedWorkerPool::new(test, vec![], LIMIT);
            return Ok(DaemonServer::bind(Path::new("."), Path::new(SOCKET), pool)?.serve()?);
        }
        Some("fixture-desk") => return exercise(),
        _ => {}
    }
    let bin = tempfile::tempdir_in(test.parent().context("test directory")?)?;
    let root = tempfile::tempdir()?;
    for name in ["fixture-desk", "fixture-daemon"] {
        fs::hard_link(&test, bin.path().join(name))?;
    }
    std::os::unix::fs::symlink(MZ, bin.path().join("mz"))?;
    let status = Command::new(bin.path().join("fixture-desk"))
        .args(["--exact", "live_engine_replacement"])
        .current_dir(root.path())
        .env("XDG_RUNTIME_DIR", root.path().join("run"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env_remove("MZ_PROFILE")
        .status()?;
    ensure!(status.success(), "live engine fixture failed");
    Ok(())
}

struct Daemon(Child);

impl Daemon {
    fn start() -> Result<Self> {
        let exe = std::env::current_exe()?.with_file_name("fixture-daemon");
        let mut server = Self(
            Command::new(exe)
                .args(["--exact", "live_engine_replacement"])
                .spawn()?,
        );
        let deadline = Instant::now() + LIMIT;
        while probe(Path::new(SOCKET), LIMIT)?.is_none() {
            ensure!(server.0.try_wait()?.is_none(), "daemon exited");
            ensure!(Instant::now() < deadline, "daemon startup timed out");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(server)
    }

    fn stop(mut self) -> Result<()> {
        let mut admin = Session::connect(Path::new("."), ClientConfig::new(SOCKET))?;
        ensure!(matches!(
            admin.request(&DaemonRequest::Shutdown { force: false })?,
            DaemonResponse::ShuttingDown { .. }
        ));
        let deadline = Instant::now() + LIMIT;
        while self.0.try_wait()?.is_none() {
            ensure!(Instant::now() < deadline, "daemon shutdown timed out");
            thread::sleep(Duration::from_millis(10));
        }
        ensure!(self.0.wait()?.success());
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn attached() -> Result<LiveProcess> {
    let mut config = ClientConfig::new(SOCKET);
    config.client_id = Some(71);
    let session = Session::connect(Path::new("."), config)?;
    LiveProcess::start(Some(session), Path::new("nonexistent-client-program"))
}

fn reaped(pid: u32) -> Result<()> {
    let path = format!("/proc/{pid}");
    let deadline = Instant::now() + LIMIT;
    while Path::new(&path).try_exists()? {
        ensure!(Instant::now() < deadline, "worker {pid} still present");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn kill_worker(worker: &LiveProcess, parent: u32) -> Result<()> {
    let pid = worker.pid();
    let path = format!("/proc/{pid}");
    ensure!(fs::read_link(format!("{path}/exe"))? == fs::canonicalize(MZ)?);
    let status = fs::read_to_string(format!("{path}/status"))?;
    ensure!(status.lines().any(|s| {
        s.strip_prefix("PPid:")
            .is_some_and(|n| n.trim() == parent.to_string())
    }));
    // SAFETY: the target is the idle CLI child belonging to this test.
    ensure!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == 0);
    let mut channel = worker.stream().try_clone()?;
    channel.set_read_timeout(Some(LIMIT))?;
    assert_eq!(channel.read(&mut [0])?, 0);
    reaped(pid)
}

fn exercise() -> Result<()> {
    let first = LiveProcess::start(None, Path::new(MZ))?;
    kill_worker(&first, std::process::id())?;
    let next = LiveProcess::start(None, Path::new(MZ))?;
    assert!(next.epoch().generation > first.epoch().generation);
    let mut stale = next.stream().try_clone()?;
    stale.set_read_timeout(Some(LIMIT))?;
    let previous = next.epoch();
    let pid = next.pid();
    drop(next);
    assert_eq!(stale.read(&mut [0])?, 0);
    reaped(pid)?;

    let server = Daemon::start()?;
    let worker = attached()?;
    assert!(worker.epoch().generation > previous.generation);
    kill_worker(&worker, server.0.id())?;
    let replacement = attached()?;
    assert!(replacement.epoch().generation > worker.epoch().generation);
    assert!(replacement.epoch().lease_epoch > worker.epoch().lease_epoch);
    // Close only the watchdog's clone while the owning handle is still live.
    replacement.stream().try_clone()?.shutdown(Shutdown::Both)?;
    reaped(replacement.pid())?;
    let held = attached()?;
    server.stop()?;
    reaped(held.pid())?;

    let server = Daemon::start()?;
    let mut restored = attached()?;
    // A restarted daemon accepts the same client under a fresh transport lease.
    assert_eq!(restored.epoch().client_id, worker.epoch().client_id);
    assert_ne!(restored.epoch().lease_epoch, worker.epoch().lease_epoch);
    assert!(restored.epoch().generation > held.epoch().generation);
    restored.shutdown();
    reaped(restored.pid())?;
    attached_desk_survives_plugin_exit()?;
    server.stop()?;

    let last = LiveProcess::start(None, Path::new(MZ))?;
    assert!(last.epoch().generation > restored.epoch().generation);
    let pid = last.pid();
    drop(last);
    reaped(pid)
}

fn attached_desk_survives_plugin_exit() -> Result<()> {
    use muzdesk::{daemon_link::DaemonLinkConfig, engine::EngineCmd, state::DeskState};
    let root = std::env::current_dir()?;
    let plugin = fixture::Plugin::build(&root)?;
    let ws = plugin.workspace()?;
    let node = plugin.node(&ws);
    let mut desk = DeskState::from_compiled_workspace(
        ws,
        Some(root.clone()),
        Some(root.join("probe.mz")),
        true,
        String::new(),
    );
    desk.attach_daemon_now(DaemonLinkConfig {
        socket: root.join(SOCKET),
        attach: true,
        spawn: None,
        label: "test desk".into(),
    })
    .map_err(anyhow::Error::msg)?;
    desk.start_runtime(None, false);
    let engine = desk.services.engine.clone().context("no live engine")?;
    ensure!(
        engine.wait_until_ready(LIMIT),
        "plugin {node:?} startup failed: {:?}",
        engine.fault()
    );
    desk.review.note_draft.text = "Keep this take".into();
    plugin.mode("die")?;
    engine.send(EngineCmd::Play);
    let deadline = Instant::now() + LIMIT;
    while engine.fault().is_none() {
        desk.poll_background_jobs();
        ensure!(Instant::now() < deadline, "{}", plugin.log()?);
        thread::sleep(Duration::from_millis(10));
    }
    desk.poll_background_jobs();
    assert!(plugin.log()?.contains("die"));
    assert_eq!(desk.review.note_draft.text, "Keep this take");
    assert!(probe(Path::new(SOCKET), LIMIT)?.is_some());
    desk.save_note();
    let deadline = Instant::now() + LIMIT;
    while !desk.review.note_draft.text.is_empty() {
        desk.poll_background_jobs();
        ensure!(
            Instant::now() < deadline,
            "note did not save: {:?}",
            desk.error_banner
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(fs::read_dir(root.join(".muzdesk/notes"))?.any(|entry| {
        entry
            .ok()
            .and_then(|e| fs::read_to_string(e.path()).ok())
            .is_some_and(|t| t.contains("Keep this take"))
    }));
    engine.request_restart(false);
    let deadline = Instant::now() + LIMIT;
    while engine.recovering() {
        ensure!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(engine.fault(), None);
    assert_eq!(engine.telemetry().playing, 0);
    engine.shutdown();
    Ok(())
}

#[test]
fn inspect_json_excludes_plugin_stdout() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fixture::Plugin::build(dir.path())?;
    let output = Command::new(MZ)
        .current_dir(dir.path())
        .args([
            "devices",
            "inspect",
            "--no-daemon",
            "--json",
            "./probe.clap",
        ])
        .env("MZ_PROBE_NOISY", "1")
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "{stderr}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert!(report["params"].is_array());
    assert!(stderr.contains("probe diagnostic"));
    Ok(())
}
