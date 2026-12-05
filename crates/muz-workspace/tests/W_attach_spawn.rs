//! `attach_or_spawn` with the real `mz-daemon` binary: a long-lived client (the desk) attaches
//! to the daemon serving its project and starts one when none runs, creating the runtime
//! directory as needed. Every daemon here serves a socket inside a temporary directory and is
//! stopped by the test.
#![allow(non_snake_case)]

use muz_workspace::{AttachError, DaemonSpawn, attach::compile, attach_or_spawn};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const PIECE: &str = "piece spawn_probe\nmeter 4/4\ntempo 120bpm\nform a:1\n\npart lead : Poly {\n  score { | c4:q e4:q g4:h | }\n}\n\ntrack lead_t = lead -> synth.studio() -> master\n";

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("p.mz"), PIECE).unwrap();
    (dir, root)
}

/// Stops a daemon this test started, and waits until its socket no longer answers.
struct Stop(u32, PathBuf);
impl Drop for Stop {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0 as i32, libc::SIGTERM) };
        let give_up = Instant::now() + Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(&self.1).is_ok() && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn daemon_program() -> DaemonSpawn {
    DaemonSpawn::program(env!("CARGO_BIN_EXE_mz-daemon"))
}

#[test]
fn W_attach_spawns_a_daemon_when_none_runs_and_attaches_to_it_after() {
    let (_dir, root) = project();
    let runtime = tempfile::tempdir().unwrap();
    // The runtime directory does not exist yet: starting the daemon creates it.
    let dir = runtime.path().join("run").join("mz");
    let socket = dir.join("daemon.sock");

    let first = attach_or_spawn(&root, &socket, &daemon_program(), "mz desk (test)").unwrap();
    let pid = first.spawned.expect("no daemon ran, so one was started");
    let _stop = Stop(pid, socket.clone());
    assert!(first.session.is_daemon());
    assert_eq!(first.session.root(), root);
    let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);

    // A second client attaches to the running daemon instead of starting another.
    let mut second =
        attach_or_spawn(&root, &socket, &daemon_program(), "mz desk (test 2)").unwrap();
    assert_eq!(second.spawned, None);

    // The started daemon holds a compile session for the piece.
    let piece = root.join("p.mz");
    assert!(compile(&mut second.session, &piece).unwrap().ok);
    fs::write(&piece, format!("// edited\n\n{PIECE}")).unwrap();
    let warm = compile(&mut second.session, &piece).unwrap();
    assert!(warm.ok, "{warm:?}");
    assert!(warm.recompiled.recomputed_nothing(), "{warm:?}");

    // A project the daemon does not serve is refused; the daemon is not replaced.
    let (_other_dir, other) = project();
    let refused =
        attach_or_spawn(&other, &socket, &daemon_program(), "mz desk (other)").unwrap_err();
    assert_eq!(refused.code(), "E0541", "{refused}");
    assert!(
        matches!(refused, AttachError::OtherProject { ref daemon_root, .. } if *daemon_root == root)
    );
}

#[test]
fn W_attach_spawn_failures_are_typed() {
    let (_dir, root) = project();
    let runtime = tempfile::tempdir().unwrap();

    // No such program.
    let socket = runtime.path().join("a").join("daemon.sock");
    let missing = DaemonSpawn::program("/nonexistent/mz-daemon");
    let error = attach_or_spawn(&root, &socket, &missing, "t").unwrap_err();
    assert_eq!(error.code(), "E0548", "{error}");

    // The runtime directory cannot be created.
    let blocker = runtime.path().join("file");
    fs::write(&blocker, "").unwrap();
    let socket = blocker.join("mz").join("daemon.sock");
    let error = attach_or_spawn(&root, &socket, &daemon_program(), "t").unwrap_err();
    assert_eq!(error.code(), "E0548", "{error}");
    assert!(
        error.to_string().contains(&blocker.display().to_string()),
        "{error}"
    );

    // A program that starts and exits without serving: its exit and log are reported.
    let socket = runtime.path().join("b").join("daemon.sock");
    let quits = DaemonSpawn {
        args: vec![
            "-c".into(),
            "echo cannot serve >&2; exit 3".into(),
            "sh".into(),
        ],
        ..DaemonSpawn::program("/bin/sh")
    };
    let error = attach_or_spawn(&root, &socket, &quits, "t").unwrap_err();
    assert_eq!(error.code(), "E0549", "{error}");
    let text = error.to_string();
    assert!(
        text.contains("exit status: 3") && text.contains("cannot serve"),
        "{text}"
    );
    assert!(Path::new(&socket.with_extension("log")).is_file());
}
