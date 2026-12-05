//! `mz changes` and `mz request` from the command line.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::{Project, piece};

#[test]
fn X_cli_changes_commands_run_from_the_command_line() {
    let p = Project::new();
    p.write("p.mz", &piece("cli_changes", "c4:q e4:q g4:q c5:q", ""));
    let staged = p.mz(&[
        "stage",
        "p.mz",
        "--summary",
        "quieter",
        "--node",
        "lead_trk",
        "--param",
        "gain_db",
        "--from=-6",
        "--to=-7",
    ]);
    assert!(staged.ok, "{}", staged.all());
    let id = staged
        .stdout
        .trim()
        .strip_prefix("staged change ")
        .unwrap()
        .to_owned();
    let listed = p.mz(&["changes", "list"]);
    assert!(listed.ok, "{}", listed.all());
    assert!(
        listed
            .stdout
            .contains(&format!("[{id}] staged in p.mz: quieter"))
    );
    let rebased = p.mz(&["changes", "rebase", "--no-daemon"]);
    assert!(rebased.ok, "{}", rebased.all());
    assert_eq!(rebased.stdout.trim(), "no staged changes needed rebasing");
    let discarded = p.mz(&["changes", "discard", &id]);
    assert!(discarded.ok, "{}", discarded.all());
    assert_eq!(discarded.stdout.trim(), format!("discarded change {id}"));
    let applied = p.mz(&["apply", &id, "--no-daemon"]);
    assert!(!applied.ok);
    assert!(
        applied
            .stderr
            .contains(&format!("change `{id}` was discarded")),
        "{}",
        applied.all()
    );
}

#[test]
fn X_cli_a_malformed_change_id_is_named() {
    let p = Project::new();
    p.write("p.mz", &piece("cli_changes", "c4:q e4:q g4:q c5:q", ""));
    for args in [
        &["changes", "discard", "bogus"][..],
        &["apply", "bogus", "--no-daemon"][..],
    ] {
        let run = p.mz(args);
        assert!(!run.ok);
        assert!(
            run.stderr.contains(
                "store.ulid: `bogus` is not a valid record id (expected a 26-character ULID)"
            ),
            "{}",
            run.all()
        );
    }
}

#[test]
fn X_cli_a_pick_needs_an_answer() {
    let p = Project::new();
    let run = p.mz(&["request", "--pick", "A"]);
    assert!(!run.ok);
    assert!(run.stderr.contains("--answer"), "{}", run.all());
}

#[test]
fn X_cli_an_answer_needs_a_pick_or_a_comment() {
    let p = Project::new();
    p.write("p.mz", &piece("cli_request", "c4:q e4:q g4:q c5:q", ""));
    let made = p.mz(&["request", "--prompt", "which?", "--candidate", "A:first"]);
    assert!(made.ok, "{}", made.all());
    let request = made
        .stdout
        .trim()
        .strip_prefix("recorded request ")
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("{}", made.all()))
        .to_owned();
    let empty = p.mz(&["request", "--answer", &request]);
    assert!(!empty.ok, "{}", empty.all());
    assert!(
        empty
            .stderr
            .contains("an answer needs `--pick <candidate>`"),
        "{}",
        empty.all()
    );
    let listed = p.mz(&["request"]);
    assert!(listed.stdout.contains("answers: none"), "{}", listed.all());
}
