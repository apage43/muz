//! `mz docs` carries the standard library and pack references the help promises.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::Project;

fn shipped(rel: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(rel),
    )
    .unwrap()
}

#[test]
fn X_cli_docs_std_and_packs_print_the_library_references() {
    let p = Project::new();
    for (topic, rel) in [
        ("std", "std/README.md"),
        ("stdlib", "std/README.md"),
        ("packs", "packs/README.md"),
    ] {
        let run = p.mz(&["docs", topic]);
        assert!(run.ok, "{topic}: {}", run.all());
        assert_eq!(run.stdout.trim_end(), shipped(rel).trim_end(), "{topic}");
    }
    let index = p.mz(&["docs"]);
    assert!(index.stdout.contains(", std, packs"), "{}", index.stdout);
    let unknown = p.mz(&["docs", "nonsense"]);
    assert!(!unknown.ok);
    assert!(unknown.stderr.contains("std, packs"), "{}", unknown.all());
}

#[test]
fn the_field_reference_is_scoped_and_includes_live_signatures() {
    let p = Project::new();
    let help = p.mz(&["docs", "fields"]);
    assert!(help.ok, "{}", help.all());
    let (score, rest) = help.stdout.split_once("## Performance modifiers").unwrap();
    let (perform, signal) = rest.split_once("## Patch signals").unwrap();
    for name in ["n.velocity", "pattern.map_notes(", "from_notes(", "glide_s"] {
        assert!(score.contains(name), "{name}");
    }
    for name in [
        "n.onset",
        "n.release",
        "n.bar_len",
        "read only",
        "humanize(",
    ] {
        assert!(perform.contains(name), "{name}");
    }
    for name in [
        "note.velocity",
        "audio.in_l",
        "song.tempo",
        "osc.sine(",
        "note.expr(",
        "constant",
    ] {
        assert!(signal.contains(name), "{name}");
    }
    assert!(!score.contains("n.onset"));
    assert!(!perform.contains("note.freq"));
}

#[test]
fn the_four_bar_example_changes_only_the_reprise_and_catches_a_high_note() {
    let doc = shipped("docs/language-reference.md");
    let (_, example) = doc.split_once("### Four bars, two ways").unwrap();
    let source = example
        .split_once("```mz\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let p = Project::new();
    p.write("phrase.mz", source);
    let run = p.mz(&["eval", "phrase.mz", "--json"]);
    assert!(run.ok, "{}", run.all());
    let result: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    let melody = result["performed"]["melody"]["tones"].as_array().unwrap();
    assert_eq!(melody.len(), 25);
    for (a, b) in melody[..9].iter().zip(&melody[12..21]) {
        assert_eq!(a["pitch_midi"], b["pitch_midi"]);
        assert!((a["dur_s"].as_f64().unwrap() - b["dur_s"].as_f64().unwrap()).abs() < 1e-9);
    }
    assert_eq!(melody[11]["pitch_midi"], 60.0);
    assert_eq!(melody[24]["pitch_midi"], 67.0);
    assert_eq!(
        result["performed"]["answers"]["tones"]
            .as_array()
            .unwrap()
            .len(),
        8
    );
    p.write(
        "phrase.mz",
        &source.replace("b3:q c4:q g4:q", "b3:q c4:q a4:q"),
    );
    let checked = p.mz(&["check", "--no-daemon", "--json", "phrase.mz"]);
    assert!(!checked.ok);
    let report: Vec<serde_json::Value> = serde_json::from_str(&checked.stdout).unwrap();
    assert!(
        report
            .iter()
            .any(|r| r["gate_id"] == "range" && r["severity"] == "Fail" && r["target"] == "lead")
    );
}
