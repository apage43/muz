//! Check the public CLI boundary, including stdout and files on refusal.
#![allow(non_snake_case)]

mod W_cli_common;
use W_cli_common::{Project, piece};

#[test]
fn strict_refusal_reports_both_lists_and_preserves_the_destination() {
    let p = Project::new();
    p.write("example.mz", &piece("example", "c4:w", ""));
    let run = p.mz(&[
        "dawproject",
        "example.mz",
        "-o",
        "song.mid",
        "--strict",
        "--json",
    ]);
    assert!(run.ok, "{}", run.all());
    let ok: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(ok["exported"], true);
    assert_eq!(ok["strict_blockers"], serde_json::json!([]));
    assert!(
        ok["outside_format"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["code"] == "graph.instrument")
    );
    let previous = std::fs::read(p.path("song.mid")).unwrap();
    p.write("example.mz", &piece("example", "c4:w@ks(24)", ""));
    for out in ["song.mid", "new.mid", "new.dawproject"] {
        let run = p.mz(&["dawproject", "example.mz", "-o", out, "--strict", "--json"]);
        assert!(!run.ok, "{}", run.all());
        let refused: serde_json::Value =
            serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
        assert_eq!(refused["exported"], false);
        assert_eq!(refused["passes_strict"], false);
        assert!(
            refused["strict_blockers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["code"] == "gesture.keyswitch"),
            "{refused}"
        );
        if out.ends_with(".mid") {
            assert_eq!(refused["outside_format"], ok["outside_format"]);
        }
        let human = p.mz(&["dawproject", "example.mz", "-o", out, "--strict"]);
        assert!(!human.ok);
        assert!(
            human.stderr.contains("strict blocker[") && human.stderr.contains("outside the format")
        );
        if out.ends_with(".mid") {
            assert!(human.stderr.contains("outside format["));
        }
    }
    assert_eq!(std::fs::read(p.path("song.mid")).unwrap(), previous);
    assert!(!p.path("new.mid").exists());
    assert!(!p.path("new.dawproject").exists());
    assert!(
        !p.dir.path().read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("partial"))
    );
}

#[test]
fn readable_is_opt_in_and_checks_replayed_note_edges_before_writing() {
    let p = Project::new();
    p.write("plain.mz", &piece("plain", "c4:w", ""));
    let export = |file: &str| {
        let r = p.mz(&["dawproject", file, "-o", "song.mid"]);
        assert!(r.ok, "{}", r.all());
    };
    export("plain.mz");
    let import = |args: &[&str]| {
        let mut cmd = vec![
            "import", "midi", "song.mid", "--part", "copy", "--piece", "plain.mz",
        ];
        cmd.extend_from_slice(args);
        p.mz(&cmd)
    };
    let exact = import(&[]);
    assert!(
        exact.ok
            && exact.stdout.contains("c4:92/25")
            && exact.stdout.contains("r:8/25")
            && exact.stdout.contains(".gate(100%)"),
        "{}",
        exact.all()
    );
    let readable = import(&["--readable", "0"]);
    assert!(
        readable.ok && readable.stdout.contains("c4:w") && readable.stdout.contains(".gate(92%)"),
        "{}",
        readable.all()
    );
    assert!(
        readable
            .stderr
            .contains("onset +0 ticks   release +0 ticks")
    );
    p.write("odd.mz", &piece("odd", "c4:1/3 r:11/3", ""));
    export("odd.mz");
    let refusal = import(&["--readable", "0", "-o", "copy.mz"]);
    assert!(
        !refusal.ok && refusal.stderr.contains("cannot reconstruct"),
        "{}",
        refusal.all()
    );
    assert!(!p.path("copy.mz").exists());
}
