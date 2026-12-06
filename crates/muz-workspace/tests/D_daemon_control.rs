//! `daemon_report`, `stop_daemon` and `restart_daemon` against real processes: the real
//! `mz-daemon` binary, and stand-ins named `mz-daemon` that cannot read requests (a daemon
//! from another build) or that ignore `SIGTERM`. Every process serves a socket inside a
//! temporary directory and is stopped by the test.
#![allow(non_snake_case)]

use muz_workspace::{
    DaemonSpawn, StopMethod, StopOptions, client::probe, daemon_report, restart_daemon, stop_daemon,
};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant},
};

const PIECE: &str = "piece control_probe\nmeter 4/4\ntempo 120bpm\nform a:1\n\npart lead : Poly {\n  score { | c4:q e4:q g4:h | }\n}\n\ntrack lead_t = lead -> synth.studio() -> master\n";

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    socket: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("p.mz"), PIECE).unwrap();
    let run = dir.path().join("run");
    fs::create_dir(&run).unwrap();
    Fixture {
        root: root.canonicalize().unwrap(),
        socket: run.join("daemon.sock"),
        _dir: dir,
    }
}

/// Kills and reaps a process the test started, whatever the test did to it.
struct Reap(Child);
impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < give_up, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start_real_daemon(f: &Fixture) -> Reap {
    let child = Command::new(env!("CARGO_BIN_EXE_mz-daemon"))
        .arg(&f.root)
        .arg(&f.socket)
        .spawn()
        .unwrap();
    eventually("the daemon to answer", || {
        probe(&f.socket, Duration::from_secs(1))
            .ok()
            .flatten()
            .is_some()
    });
    Reap(child)
}

/// A process named `mz-daemon` that runs `script` and cannot read any request; it records its
/// pid in the socket's lock file as a daemon does.
fn start_stand_in(f: &Fixture, script: &str) -> Reap {
    let program = f.socket.parent().unwrap().join("mz-daemon");
    symlink("/bin/sh", &program).unwrap();
    let child = Command::new(&program)
        .arg("-c")
        .arg(script)
        .spawn()
        .unwrap();
    let pid = child.id();
    // Until the exec the child shows this test's command line, and until its loop starts a
    // `sleep` the script's `trap` may not have run.
    eventually("the stand-in to start", || {
        fs::read_to_string(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.contains(script))
            && fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                .is_ok_and(|c| !c.trim().is_empty())
    });
    fs::write(f.socket.with_extension("lock"), format!("{pid}\n")).unwrap();
    Reap(child)
}

#[test]
fn D_report_names_the_daemon_and_a_stop_request_ends_it() {
    let f = fixture();
    let mut daemon = start_real_daemon(&f);
    let pid = daemon.0.id();
    let lock = fs::read_to_string(f.socket.with_extension("lock")).unwrap();
    assert_eq!(lock.trim(), pid.to_string());

    let report = daemon_report(&f.socket);
    assert!(report.running());
    assert!(!report.other_build);
    let status = report
        .status
        .as_ref()
        .expect("a current daemon answers Status");
    assert_eq!(status.pid, pid);
    assert_eq!(status.jobs, 0);
    assert_eq!(Path::new(&status.root), f.root);
    let process = report.process.as_ref().expect("its process is found");
    assert_eq!(process.pid, pid);
    assert!(!process.program_replaced);
    assert_eq!(report.root().as_deref(), Some(f.root.as_path()));

    let stopped = stop_daemon(&f.socket, StopOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(stopped.method, StopMethod::Requested);
    assert_eq!(stopped.pid, Some(pid));
    assert!(daemon.0.wait().unwrap().success());
    assert!(!f.socket.exists(), "a daemon that stops removes its socket");
    assert!(!daemon_report(&f.socket).running());
    assert_eq!(
        stop_daemon(&f.socket, StopOptions::default()).unwrap(),
        None
    );
}

/// Stops whatever daemon serves the socket when the test ends.
struct StopOnDrop(PathBuf);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let force = StopOptions {
            force: true,
            ..StopOptions::default()
        };
        let _ = stop_daemon(&self.0, force);
    }
}

#[test]
fn D_restart_replaces_the_daemon_for_the_same_project() {
    let f = fixture();
    let _stop = StopOnDrop(f.socket.clone());
    let mut old = start_real_daemon(&f);
    let old_pid = old.0.id();
    let spawn = DaemonSpawn::program(env!("CARGO_BIN_EXE_mz-daemon"));
    let restarted = restart_daemon(
        &f.socket,
        None,
        &spawn,
        StopOptions::default(),
        "control test",
    )
    .unwrap();
    assert!(old.0.wait().unwrap().success());
    assert_eq!(restarted.stopped.unwrap().pid, Some(old_pid));
    assert_eq!(restarted.root, f.root);
    assert_ne!(restarted.pid, old_pid);
    let info = probe(&f.socket, Duration::from_secs(1)).unwrap().unwrap();
    assert_eq!(info.pid, restarted.pid);
    assert_eq!(info.root, f.root);
}

#[test]
fn D_a_daemon_that_cannot_read_the_request_is_terminated() {
    let f = fixture();
    let mut stand_in = start_stand_in(&f, "while :; do sleep 0.05; done");
    let pid = stand_in.0.id();
    let report = daemon_report(&f.socket);
    assert_eq!(report.process.as_ref().map(|p| p.pid), Some(pid));
    let stopped = stop_daemon(&f.socket, StopOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(stopped.method, StopMethod::Terminated);
    assert_eq!(stopped.pid, Some(pid));
    assert!(stand_in.0.wait().is_ok());
}

#[test]
fn D_a_daemon_that_ignores_sigterm_is_killed() {
    let f = fixture();
    let mut stand_in = start_stand_in(&f, "trap '' TERM; while :; do sleep 0.05; done");
    let stopped = stop_daemon(&f.socket, StopOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(stopped.method, StopMethod::Killed);
    assert!(stand_in.0.wait().is_ok());
}

#[test]
fn D_a_recorded_pid_that_is_not_a_daemon_is_never_signalled() {
    let f = fixture();
    let bystander = Reap(Command::new("sleep").arg("30").spawn().unwrap());
    fs::write(
        f.socket.with_extension("lock"),
        format!("{}\n", bystander.0.id()),
    )
    .unwrap();
    assert!(!daemon_report(&f.socket).running());
    assert_eq!(
        stop_daemon(&f.socket, StopOptions::default()).unwrap(),
        None
    );
    let alive = fs::read_to_string(format!("/proc/{}/stat", bystander.0.id())).unwrap();
    assert!(!alive.contains(") Z "), "the bystander was not killed");
}
