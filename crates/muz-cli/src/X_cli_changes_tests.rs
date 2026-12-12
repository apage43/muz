//! `mz changes list|rebase|discard`, re-applying an applied record, and how stage and request
//! refusals and answers read.

use super::{already_applied, discard, list, rebase};
use muz_proto::ParamOverrideOp;
use muz_types::ParamIdx;
use muz_workspace::{DaemonChoice, DaemonMode};
use std::path::Path;

const PIECE: &str = r#"piece changes_probe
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

fn op(node: &str, param: &str, from: f32, to: f32) -> ParamOverrideOp {
    ParamOverrideOp {
        scope: None,
        node_path: node.into(),
        param: ParamIdx(0),
        param_id: param.into(),
        from_value: from,
        to_value: to,
    }
}

fn stage(root: &Path, op: ParamOverrideOp) -> String {
    let out = crate::cli_collab::run_stage_param(
        root,
        "probe".into(),
        op,
        Some("p.mz".into()),
        Vec::new(),
        None,
    )
    .unwrap();
    out.strip_prefix("staged change ").unwrap().to_owned()
}

/// No daemon: the socket is in the test's own directory and nothing listens on it.
fn no_daemon(root: &Path) -> DaemonChoice {
    DaemonChoice {
        mode: DaemonMode::Auto,
        socket: Some(root.join(".no-daemon.sock")),
    }
}

#[test]
fn X_cli_changes_list_rebase_and_discard_stale_records() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    let first = stage(root, op("bass_trk", "gain_db", -8.0, -9.0));
    let second = stage(root, op("lead_trk", "gain_db", -3.0, -4.0));
    // Edits the value the first record changes, from its old value.
    let clash = stage(root, op("bass_trk", "gain_db", -8.0, -10.0));

    let listed = list(root, false, false).unwrap();
    assert!(listed.starts_with("staged changes (3)"), "{listed}");
    assert!(!listed.contains("stale"), "{listed}");
    assert!(listed.contains("bass_trk gain_db -8 -> -9"), "{listed}");

    crate::cli_collab::run_apply(root, &first).unwrap();
    let listed = list(root, false, false).unwrap();
    assert_eq!(listed.matches(", stale").count(), 2, "{listed}");
    assert!(listed.contains("mz changes rebase"), "{listed}");
    assert!(crate::cli_collab::run_apply(root, &second).is_err());

    let report = rebase(root, &no_daemon(root)).unwrap();
    assert!(report.contains("rebased 1 change(s)"), "{report}");
    assert!(report.contains(&format!("{second} -> ")), "{report}");
    assert!(report.contains(&format!("  {clash}: ")), "{report}");
    assert!(report.contains("store.param_anchor"), "{report}");
    let restaged = report
        .lines()
        .find_map(|l| l.trim().strip_prefix(&format!("{second} -> ")))
        .unwrap()
        .to_owned();
    let applied = crate::cli_collab::run_apply(root, &restaged).unwrap();
    assert!(applied.contains("-> revision 2"), "{applied}");

    // Nothing left to rebase but the clash, which still does not apply.
    let report = rebase(root, &no_daemon(root)).unwrap();
    assert!(!report.contains("rebased"), "{report}");
    assert!(report.contains(&clash), "{report}");

    assert_eq!(
        discard(root, &clash).unwrap(),
        format!("discarded change {clash}")
    );
    assert_eq!(list(root, false, false).unwrap(), "staged changes: (none)");
    assert_eq!(
        rebase(root, &no_daemon(root)).unwrap(),
        "no staged changes needed rebasing"
    );
    let history = list(root, true, false).unwrap();
    assert!(history.starts_with("changes (4)"), "{history}");
    assert_eq!(history.matches("] applied").count(), 2, "{history}");
    assert!(
        history.contains(&format!("[{second}] superseded by {restaged}")),
        "{history}"
    );
    assert!(
        history.contains(&format!("[{clash}] discarded")),
        "{history}"
    );
    let json: serde_json::Value = serde_json::from_str(&list(root, true, true).unwrap()).unwrap();
    assert_eq!(json["revision"], 2);
    assert_eq!(json["changes"].as_array().unwrap().len(), 4);
    // A discarded record cannot be discarded again.
    assert!(discard(root, &clash).is_err());
}

#[test]
fn X_cli_reapplying_an_applied_record_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    let id = stage(root, op("bass_trk", "gain_db", -8.0, -9.0));
    assert_eq!(already_applied(root, &id).unwrap(), None);
    let first = crate::cli_collab::run_apply(root, &id).unwrap();
    assert!(first.starts_with(&format!("applied change {id} -> revision 1")));
    let again = crate::cli_collab::run_apply(root, &id).unwrap();
    assert_eq!(
        again,
        format!("change {id} is already applied; nothing to do (revision 1)")
    );
}

#[test]
fn X_cli_a_stage_refusal_for_a_directory_names_the_project() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    let err = crate::cli_collab::run_stage_param(
        root,
        "probe".into(),
        op("lead_trk.studio", "cutoff", 900.0, -100.0),
        Some(".".into()),
        Vec::new(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with("store.edited_compile: the change would break the project: "),
        "{err}"
    );
    assert!(!err.contains("break :"), "{err}");
}

fn request_cli(root: &Path, args: &[&str]) -> anyhow::Result<String> {
    use clap::Parser;
    #[derive(Parser)]
    struct Args {
        #[command(flatten)]
        cmd: crate::cli_collab::RequestCmd,
    }
    let args = Args::try_parse_from(std::iter::once("request").chain(args.iter().copied()))?;
    crate::cli_collab::run_request(root, args.cmd)
}

#[test]
fn X_cli_resolves_recommendations_only_after_reading_every_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    for (specs, blind, flags, shown) in [
        (["A:first", "B:second"], false, [true, false], Some("A")),
        (
            ["A:first", "B:second:b.wav:recommended"],
            false,
            [false, true],
            Some("B"),
        ),
        (["A:first::false", "B:second"], false, [false, false], None),
        (["A:first", "B:second"], true, [false, false], None),
        (
            ["A:first", "B:second:b.wav:recommended"],
            true,
            [false, true],
            None,
        ),
    ] {
        let mut args = vec![
            "--prompt",
            "pick",
            "--json",
            "--candidate",
            specs[0],
            "--candidate",
            specs[1],
        ];
        if blind {
            args.push("--blind");
        }
        let made: muz_proto::RequestRecord =
            serde_json::from_str(&request_cli(root, &args).unwrap()).unwrap();
        assert_eq!(made.blind, blind);
        assert_eq!(
            made.candidates
                .iter()
                .map(|c| c.recommended)
                .collect::<Vec<_>>(),
            flags
        );
        assert_eq!(made.visible_recommendation(), shown);
    }
    for (a, b) in [
        ("A:a", "A:b"),
        ("A:a::recommended", "B:b::true"),
        ("A:a", "B:b::typo"),
        (":a", "B:b"),
    ] {
        assert!(
            request_cli(
                root,
                &["--prompt", "pick", "--candidate", a, "--candidate", b]
            )
            .is_err()
        );
    }
    let listed: serde_json::Value =
        serde_json::from_str(&request_cli(root, &["--json"]).unwrap()).unwrap();
    assert_eq!(listed["requests"].as_array().unwrap().len(), 5);
}

#[test]
fn X_cli_leaves_conflicting_historical_flags_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    let folder = root.join(".muzdesk/requests");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("01JA0000000000000000000000.toml");
    let source = r#"ulid = "01JA0000000000000000000000"
base_revision = 0
prompt = "pick"
[[candidates]]
id = "A"
label = "left"
recommended = true
[[candidates]]
id = "B"
label = "right"
recommended = true
"#;
    std::fs::write(&path, source).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&request_cli(root, &["--json"]).unwrap()).unwrap();
    let req: muz_proto::RequestRecord =
        serde_json::from_value(json["requests"][0].clone()).unwrap();
    assert!(!req.blind);
    assert!(req.candidates.iter().all(|c| c.recommended));
    assert_eq!(req.visible_recommendation(), None);
    assert_eq!(std::fs::read_to_string(path).unwrap(), source);
}

#[test]
fn X_cli_request_answers_read_without_debug_formatting() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    let made = request_cli(
        root,
        &[
            "--prompt",
            "which?",
            "--candidate",
            "A:first",
            "--candidate",
            "B:second",
        ],
    )
    .unwrap();
    let request = made
        .strip_prefix("recorded request ")
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_owned();
    let listed = request_cli(root, &[]).unwrap();
    assert!(listed.contains("answers: none"), "{listed}");
    let answered = request_cli(root, &["--answer", &request, "--pick", "A"]).unwrap();
    assert!(
        answered.ends_with(&format!("for request {request}: picked A")),
        "{answered}"
    );
    let commented = request_cli(root, &["--answer", &request, "--comment", "both fine"]).unwrap();
    assert!(commented.ends_with(": comment only"), "{commented}");
    let listed = request_cli(root, &[]).unwrap();
    assert!(listed.contains("answers: A, comment"), "{listed}");
    for text in [&answered, &commented, &listed] {
        assert!(!text.contains("Some(") && !text.contains("[\""), "{text}");
    }
}

#[test]
fn X_cli_a_record_staged_on_the_whole_project_names_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    let out = crate::cli_collab::run_stage_param(
        root,
        "probe".into(),
        op("bass_trk", "gain_db", -8.0, -9.0),
        Some(".".into()),
        Vec::new(),
        None,
    )
    .unwrap();
    let id = out.strip_prefix("staged change ").unwrap();
    let listed = list(root, false, false).unwrap();
    assert!(
        listed.contains(&format!("[{id}] staged: probe (bass_trk gain_db -8 -> -9)")),
        "{listed}"
    );
}

#[test]
fn X_cli_a_rebase_conflict_reads_its_reason_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    let first = stage(root, op("bass_trk", "gain_db", -8.0, -9.0));
    let clash = stage(root, op("bass_trk", "gain_db", -8.0, -10.0));
    crate::cli_collab::run_apply(root, &first).unwrap();
    let report = rebase(root, &no_daemon(root)).unwrap();
    let line = report
        .lines()
        .find(|l| l.trim_start().starts_with(&format!("{clash}: ")))
        .unwrap_or_else(|| panic!("{report}"));
    assert_eq!(line.matches("staged from -8").count(), 1, "{line}");
}

#[test]
fn stage_reviews_the_actual_linked_controls_before_accepting_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("p.mz");
    let src = PIECE
        .replace("track lead_trk", "let shared = -3dB\ntrack lead_trk")
        .replace("@ -3dB", "@ shared")
        .replace("@ -8dB", "@ shared");
    std::fs::write(&file, &src).unwrap();
    let run = |to, id| {
        crate::cli_collab::run_stage_param(
            dir.path(),
            "mix".into(),
            op("lead_trk", "gain_db", -3., to),
            Some("p.mz".into()),
            vec![],
            id,
        )
    };
    let msg = run(-6., None).unwrap_err().to_string();
    assert!(
        msg.contains("bass_trk.gain_db") && msg.contains("lead_trk.gain_db"),
        "{msg}"
    );
    let token = msg
        .split("--linked ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    assert!(run(-9., Some(token)).is_err());
    let staged = run(-6., Some(token)).unwrap();
    crate::cli_collab::run_apply(dir.path(), staged.strip_prefix("staged change ").unwrap())
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        src.replace("shared = -3dB", "shared = -6dB")
    );
}

#[test]
fn unrelated_archives_do_not_mark_a_targeted_change_stale() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    stage(root, op("bass_trk", "gain_db", -8., -9.));
    std::fs::create_dir(root.join("revisions")).unwrap();
    std::fs::write(root.join("revisions/old.mz"), PIECE).unwrap();
    let listing: serde_json::Value =
        serde_json::from_str(&list(root, false, true).unwrap()).unwrap();
    assert_eq!(listing["changes"][0]["stale"], false);
    assert!(listing["tree_digest"].is_null());
    assert!(!list(root, true, false).unwrap().contains("stale"));
}
