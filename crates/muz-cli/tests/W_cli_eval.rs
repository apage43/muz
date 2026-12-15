//! `mz eval`: values are shown even when checks fail, and one expression can
//! be printed on its own.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::{Project, piece};

fn failing_piece() -> String {
    piece(
        "evals",
        "c4:q e4:q g4:q c5:q",
        "let xs = [1, 2, 3]\ncheck len(xs) > 5, \"need more points\"\n",
    )
}

#[test]
fn eval_shows_values_and_the_failing_checks_and_succeeds() {
    let p = Project::new();
    p.write("evals.mz", &failing_piece());
    let text = p.mz(&["eval", "evals.mz"]);
    assert!(text.ok, "{}", text.all());
    assert!(text.stdout.contains("piece: evals"));
    assert!(text.stdout.contains("failing checks:"), "{}", text.stdout);
    assert!(
        text.stdout
            .contains("error[check:assert]: need more points: `3 > 5` is false"),
        "{}",
        text.stdout
    );

    let json = p.mz(&["eval", "--json", "evals.mz"]);
    assert!(json.ok, "{}", json.all());
    let doc: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(doc["piece"], "evals");
    let failing = doc["failing_checks"].as_array().expect("failing_checks");
    assert_eq!(failing.len(), 1, "{failing:?}");
    let assertion = &failing[0]["detail"]["Assertion"];
    assert_eq!(assertion["message"], "need more points");
    assert_eq!(assertion["comparison"]["lhs"], "3");
    assert_eq!(assertion["comparison"]["rhs"], "5");

    // `mz check` stays the gate.
    assert!(!p.mz(&["check", "evals.mz"]).ok);
}

#[test]
fn eval_prints_one_expression() {
    let p = Project::new();
    p.write("evals.mz", &failing_piece());
    let run = p.mz(&["eval", "evals.mz", "len(xs) * 2"]);
    assert!(run.ok, "{}", run.all());
    assert_eq!(run.stdout.trim(), "6");

    // Bindings, parts and builtins of the file are in scope; units are kept.
    let run = p.mz(&["eval", "evals.mz", "map(xs, fn(x) => x * 1beats)"]);
    assert_eq!(
        run.stdout.trim(),
        "[1beats, 2beats, 3beats]",
        "{}",
        run.all()
    );
    let run = p.mz(&["eval", "evals.mz", "len(notes(lead))"]);
    assert_eq!(run.stdout.trim(), "4", "{}", run.all());

    let run = p.mz(&[
        "eval",
        "--json",
        "evals.mz",
        "{n: len(xs), at: 2beats, xs: xs}",
    ]);
    assert!(run.ok, "{}", run.all());
    let value: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(value, serde_json::json!({"n": 3, "at": 2, "xs": [1, 2, 3]}));
}

#[test]
fn a_failing_expression_points_into_the_expression() {
    let p = Project::new();
    p.write("evals.mz", &failing_piece());
    for (expr, code, carets) in [
        ("nope + 1", "E0320", "^^^^"),
        ("1 +", "E0114", "^"),
        ("1 / 0", "E0334", "^^^^^"),
    ] {
        let run = p.mz(&["eval", "evals.mz", expr]);
        assert!(!run.ok, "`{expr}` succeeded: {}", run.all());
        assert!(
            run.stderr.contains(&format!("error[{code}]")),
            "{}",
            run.stderr
        );
        assert!(run.stderr.contains("  --> <eval>:1:"), "{}", run.stderr);
        assert!(
            run.stderr.contains(&format!(" | {expr}\n")),
            "{}",
            run.stderr
        );
        assert!(
            run.stderr.lines().any(|l| l.trim_end().ends_with(carets)),
            "{}",
            run.stderr
        );
    }
}

#[test]
fn a_directory_piece_evaluates_in_its_piece_file() {
    let p = Project::new();
    std::fs::create_dir(p.path("proj")).unwrap();
    p.write(
        "proj/piece.mz",
        &piece("dirp", "c4:w", "let level = -3dB\n"),
    );
    let run = p.mz(&["eval", "proj", "level * 2"]);
    assert!(run.ok, "{}", run.all());
    assert_eq!(run.stdout.trim(), "-6dB");
}

#[test]
fn curves_and_devices_print_their_contents() {
    let p = Project::new();
    p.write("evals.mz", &failing_piece());
    let curve = "curve([[0beats, 400Hz], [4beats, 2000Hz]])";
    let run = p.mz(&["eval", "evals.mz", curve]);
    assert!(run.ok, "{}", run.all());
    assert_eq!(
        run.stdout.trim(),
        "<curve linear: [[0beats, 400Hz], [4beats, 2000Hz]]>"
    );
    let run = p.mz(&["eval", "--json", "evals.mz", curve]);
    let value: serde_json::Value =
        serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
    assert_eq!(value["points"], serde_json::json!([[0, 400], [4, 2000]]));

    // Note fields stored as `f32` read as written, not as their widening.
    let run = p.mz(&["eval", "--json", "evals.mz", "notes(lead)[0]"]);
    let value: serde_json::Value =
        serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
    assert_eq!(value["velocity"], serde_json::json!(0.8), "{value}");

    let run = p.mz(&[
        "eval",
        "--json",
        "evals.mz",
        "synth.studio(cutoff_hz = 1234Hz)",
    ]);
    let value: serde_json::Value =
        serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
    assert_eq!(value["type_id"], "synth.studio");
    assert_eq!(value["params"]["cutoff_hz"], serde_json::json!(1234));
}

#[test]
fn expression_probes_use_the_same_quantity_rules_as_checked_sources() {
    let p = Project::new();
    p.write(
        "units.mz",
        &piece("units", "c4:w", "fn plus(x) = x + 1\nlet times = [1s]\n"),
    );
    for (expr, diagnostic) in [
        ("1s + 1", "E0342"),
        ("plus(1s)", "E0342"),
        ("times[0] + 1", "E0342"),
        ("1 / 4beats", "1beats / 4"),
        ("1 / 0Hz", "E0334"),
    ] {
        let run = p.mz(&["eval", "units.mz", expr]);
        assert!(
            !run.ok && run.stderr.contains(diagnostic),
            "{expr} {}",
            run.all()
        );
    }
    for (expr, display) in [
        ("1 / 2Hz", "0.5s"),
        ("1 / 500ms", "2Hz"),
        ("1/4beats", "0.25beats"),
    ] {
        let run = p.mz(&["eval", "units.mz", expr]);
        assert!(run.ok, "{}", run.all());
        assert_eq!(run.stdout.trim(), display);
    }
}

#[test]
fn eval_tracks_mapped_pitch_arguments_through_performance() {
    let p = Project::new();
    let src = r#"piece origins
meter 4/4
tempo 120bpm
form a:1
fn hit(x) = note(x, 1beats)
let pitches = [c4, c4, c4]
part lead : Poly {
    score { | #{seq(map(pitches, hit))} #{hit(60)} | }
    with displace(10ms), roll(2)
}
track line = lead -> synth.studio() -> master
"#;
    p.write("origins.mz", src);
    let run = p.mz(&["eval", "--json", "origins.mz"]);
    assert!(run.ok, "{}", run.all());
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    let perf = &doc["part_performance"]["lead"];
    let tones = doc["performed"]["lead"]["tones"].as_array().unwrap();
    assert_eq!(tones.len(), 8);
    let positions: Vec<_> = src
        .match_indices("c4")
        .map(|(i, _)| i)
        .chain([src.find("60").unwrap()])
        .collect();
    let snippet = |loc: &serde_json::Value| {
        assert!(loc["file"].as_str().unwrap().ends_with("origins.mz"));
        let span = &loc["span"];
        &src[span["start"].as_u64().unwrap() as usize..span["end"].as_u64().unwrap() as usize]
    };
    assert!(tones.iter().any(|t| t["tone_id"] != t["score_tone_id"]));
    for (i, tone) in tones.iter().enumerate() {
        let id = tone["score_tone_id"].as_u64().unwrap().to_string();
        let loc = &perf["tone_pitch_sources"][&id];
        assert_eq!(loc["span"]["start"], positions[i / 2]);
        assert_eq!(snippet(loc), if i < 6 { "c4" } else { "60" });
        let calls = perf["tone_calls"][&id].as_array().unwrap();
        assert_eq!(snippet(&calls[0]), "note(x, 1beats)");
        assert_eq!(
            snippet(&calls[1]),
            if i < 6 {
                "map(pitches, hit)"
            } else {
                "hit(60)"
            }
        );
    }
}

#[test]
fn closed_report_pipe_does_not_change_command_status() {
    use std::process::Command;
    let p = Project::new();
    p.write("evals.mz", &failing_piece());
    for (args, status) in [
        (&["eval", "--json", "evals.mz"][..], 0),
        (&["check", "--json", "evals.mz"][..], 1),
        (&["tokens"][..], 0),
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = Command::new(env!("CARGO_BIN_EXE_mz"))
            .current_dir(p.dir.path())
            .args(args)
            .stdout(writer)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(status), "{args:?} {stderr}");
        assert!(
            !stderr.contains("Broken pipe") && !stderr.contains("panicked"),
            "{stderr}"
        );
        if status == 0 {
            assert!(stderr.is_empty(), "{stderr}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn other_report_write_errors_still_fail() {
    let p = Project::new();
    p.write("evals.mz", &failing_piece());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_mz"))
        .current_dir(p.dir.path())
        .args(["eval", "--json", "evals.mz"])
        .stdout(
            std::fs::File::options()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
}

#[test]
fn ignored_clock_warning_leaves_eval_json_readable() {
    let p = Project::new();
    p.write(
        "spine.mz",
        "piece source\ntempo 100bpm\nform a:1\nlet pitch = c4\n",
    );
    std::fs::create_dir(p.path("bench")).unwrap();
    p.write(
        "bench/probe.mz",
        r#"piece probe
use "../spine.mz" as upstream
part lead : Poly = note(upstream.pitch, 4beats)
track line = lead -> synth.studio() -> master
"#,
    );
    let run = p.mz(&["eval", "--json", "bench/probe.mz"]);
    assert!(run.ok, "{}", run.all());
    assert_eq!(run.stderr.matches("W0322").count(), 1, "{}", run.all());
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(doc["piece"], "probe");
}
