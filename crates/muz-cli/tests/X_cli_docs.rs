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

#[test]
fn the_installed_collaboration_walkthrough_reproduces_the_chosen_render() {
    let p = Project::new();
    let language = p.mz(&["docs", "lang"]);
    let desk = p.mz(&["docs", "desk"]);
    assert!(language.ok && desk.ok);
    let source = language
        .stdout
        .split_once("### Four bars, two ways")
        .unwrap()
        .1
        .split_once("```mz\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    std::fs::create_dir(p.path("take")).unwrap();
    let mut parts = [String::new(), String::new(), String::new()];
    let mut current = 0;
    for line in source.lines() {
        match line.split_whitespace().next() {
            Some("use") => current = 2,
            Some("meter") => current = 0,
            Some("let") if line.starts_with("let written") => current = 1,
            Some("let") if line.starts_with("let reply") => current = 2,
            Some("override" | "check") => current = 1,
            Some("track") => current = if line.starts_with("track low") { 2 } else { 1 },
            _ => {}
        }
        parts[current].push_str(line);
        parts[current].push('\n');
    }
    for (name, text) in ["spine", "lead", "low"].iter().zip(&parts) {
        p.write(&format!("take/{name}.mz"), text);
    }
    let lead = "take/lead.mz";
    p.write(lead, &parts[1].replace("b3:q c4:q g4:q", "b3:q c4:q a4:q"));
    let broken = p.mz(&["check", lead]);
    assert!(
        !broken.ok && broken.all().contains("range"),
        "{}",
        broken.all()
    );
    p.write(lead, &parts[1]);

    // Exercise the exact shell transcript with only the built CLI on the
    // project side of PATH. The example must work without a source checkout.
    let tutorial = desk
        .stdout
        .split_once("## From a four-bar phrase")
        .unwrap()
        .1
        .split_once("\n## ")
        .unwrap()
        .0;
    let commands: Vec<_> = tutorial
        .split("```sh\n")
        .skip(1)
        .map(|block| block.split_once("\n```").unwrap().0)
        .collect();
    assert_eq!(commands.len(), 3);
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_mz"), p.path("mz")).unwrap();
    let run = std::process::Command::new("/bin/sh")
        .args(["-eu", "-c", &commands.join("\n")])
        .current_dir(p.dir.path())
        .env("PATH", format!("{}:/usr/bin:/bin", p.dir.path().display()))
        .env("HOME", p.dir.path())
        .env("XDG_CACHE_HOME", p.path("cache"))
        .env("XDG_DATA_HOME", p.path("data"))
        .env("XDG_CONFIG_HOME", p.path("config"))
        .env("XDG_RUNTIME_DIR", p.path("runtime"))
        .env_remove("MZ_PROFILE")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        std::fs::read_to_string(p.path("take/low.mz"))
            .unwrap()
            .contains("@ -8dB")
    );
    assert_ne!(
        std::fs::read(p.path("take/A.wav")).unwrap(),
        std::fs::read(p.path("take/B.wav")).unwrap()
    );
    assert!(p.path("answer.wav").exists());
    assert!(p.path("answer.mid").exists());
    assert!(
        p.mz(&["request", "take", "--json"])
            .stdout
            .contains("\"chosen_candidate_id\": \"B\"")
    );
}
