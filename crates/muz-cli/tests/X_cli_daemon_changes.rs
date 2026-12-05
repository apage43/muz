//! `mz apply` and `mz changes rebase` through a daemon started inside the test (in the test's
//! own runtime directory): both are fenced by the daemon's edit lease, a re-apply says so, and
//! a rebase conflict reads its reason once.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::Project;
use muz_workspace::{
    ClientConfig, DaemonServer, Session, SupervisedWorkerPool, daemon_socket_path,
};
use std::time::Duration;

const PIECE: &str = r#"piece daemon_changes
meter 4/4
tempo 120bpm
form a:1

part lead in a : Poly {
  score { | c4:q e4:q g4:h | }
}
part bass in a : Mono {
  score { | c2:h g2:h | }
}

track lead_trk = lead -> synth.studio(cutoff = 900Hz) -> master @ -3dB
track bass_trk = bass -> synth.studio() -> master @ -8dB
"#;

fn stage(p: &Project, node: &str, from: &str, to: &str) -> String {
    let from = format!("--from={from}");
    let to = format!("--to={to}");
    let run = p.mz(&[
        "stage",
        "p.mz",
        "--summary",
        "s",
        "--node",
        node,
        "--param",
        "gain_db",
        &from,
        &to,
    ]);
    assert!(run.ok, "{}", run.all());
    run.stdout
        .trim()
        .strip_prefix("staged change ")
        .unwrap()
        .to_owned()
}

#[test]
fn X_cli_apply_and_rebase_go_through_the_daemons_edit_lease() {
    let p = Project::new();
    p.write("p.mz", PIECE);
    let root = p.dir.path().canonicalize().unwrap();
    let first = stage(&p, "bass_trk", "-8", "-9");
    let second = stage(&p, "lead_trk", "-3", "-4");
    let clash = stage(&p, "bass_trk", "-8", "-10");

    let socket = daemon_socket_path(Some(&p.path(".xdg/run/mz")));
    // No job here renders, so the worker pool never starts a worker.
    let pool = SupervisedWorkerPool::new(p.path("no-worker"), Vec::new(), Duration::from_secs(10));
    let daemon = DaemonServer::bind(&root, &socket, pool)
        .unwrap()
        .spawn()
        .unwrap();

    let applied = p.mz(&["apply", &first, "--daemon"]);
    assert!(applied.ok, "{}", applied.all());
    assert!(
        applied
            .stdout
            .starts_with(&format!("applied change {first} -> revision 1")),
        "{}",
        applied.all()
    );
    let again = p.mz(&["apply", &first, "--daemon"]);
    assert!(again.ok, "{}", again.all());
    assert_eq!(
        again.stdout.trim(),
        format!("change {first} is already applied; nothing to do (revision 1)")
    );

    // Another client (a desk) holds the edit lease: the rebase waits for it like an apply.
    let mut desk = Session::connect(
        &root,
        ClientConfig {
            label: Some("mz desk (pid 4242)".into()),
            ..ClientConfig::new(socket.clone())
        },
    )
    .unwrap();
    desk.acquire_edit_lease().unwrap();
    let fenced = p.mz(&["changes", "rebase", "--daemon"]);
    assert!(!fenced.ok, "{}", fenced.all());
    assert!(
        fenced.stderr.contains("mz desk (pid 4242)"),
        "{}",
        fenced.all()
    );
    desk.release_edit_lease().unwrap();

    let rebased = p.mz(&["changes", "rebase", "--daemon"]);
    assert!(rebased.ok, "{}", rebased.all());
    let out = rebased.stdout;
    assert!(out.contains("rebased 1 change(s)"), "{out}");
    assert!(out.contains(&format!("  {second} -> ")), "{out}");
    let conflict = out
        .lines()
        .find(|l| l.trim_start().starts_with(&format!("{clash}: ")))
        .unwrap_or_else(|| panic!("no conflict line for {clash}: {out}"));
    assert!(conflict.contains("store.param_anchor"), "{conflict}");
    assert_eq!(
        conflict.matches("staged from -8").count(),
        1,
        "the reason repeats: {conflict}"
    );
    let (edit, _) = daemon.lease_holders();
    assert!(edit.is_none(), "the rebase left the edit lease held");

    let listed = p.mz(&["changes", "list"]);
    assert!(listed.ok, "{}", listed.all());
    assert_eq!(
        listed.stdout.matches(", stale").count(),
        1,
        "{}",
        listed.all()
    );
}
