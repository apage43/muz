//! `mz check` presentation: underlined spans, each warning once, values and
//! limits with units, assertion messages, rule counts, and JSON that keeps
//! non-finite measurements.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::{Project, count, piece};

const TONE: &str = "c4:q e4:q g4:q c5:q";

#[test]
fn diagnostics_underline_the_whole_span() {
    let p = Project::new();
    let src = piece("under", TONE, "check 1 > 0 \"stray\"\n");
    p.write("under.mz", &src);
    let run = p.mz(&["check", "under.mz"]);
    assert!(!run.ok);
    let line = "check 1 > 0 \"stray\"";
    let token = "\"stray\"";
    let col = line.find(token).unwrap();
    let expected = format!("   | {}{}", " ".repeat(col), "^".repeat(token.len()));
    assert!(
        run.stderr.lines().any(|l| l == expected),
        "no `{expected}` in:\n{}",
        run.stderr
    );
}

#[test]
fn each_warning_is_printed_once() {
    let p = Project::new();
    // A short bar (W0301) and a rule that cannot run on a synth (a check warning).
    let src = piece("twice", "c4:q e4:q", "check lead: overrun\n");
    p.write("twice.mz", &src);
    let run = p.mz(&["check", "twice.mz"]);
    assert!(run.ok, "{}", run.all());
    assert_eq!(count(&run.all(), "warning[W0301]"), 1, "{}", run.all());
    assert_eq!(
        count(&run.all(), "warning[check:sample.overrun]"),
        1,
        "{}",
        run.all()
    );
    assert!(run.stdout.contains("has no `sampler.zones` instrument"));

    assert!(run.stdout.find("unverified").unwrap() < run.stdout.find("W0301").unwrap());

    // `--json` carries them as rows and leaves stderr alone.
    let json = p.mz(&["check", "--json", "twice.mz"]);
    assert!(json.ok);
    assert_eq!(count(&json.stderr, "W0301"), 0, "{}", json.stderr);
    assert_eq!(count(&json.stdout, "\"compile.W0301\""), 1);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json.stdout).unwrap();
    assert!(
        rows.iter()
            .any(|r| r["gate_id"] == "compile.W0301" && r["status"] == "Warned")
    );
    assert!(
        rows.iter()
            .any(|r| r["gate_id"] == "sample.overrun" && r["status"] == "Unverified")
    );
}

#[test]
fn failures_print_values_and_limits_with_units() {
    let p = Project::new();
    let src = piece(
        "units",
        "[c4 e4]:h g4:h",
        "check lead: monophonic, range(< 60)\n",
    );
    p.write("units.mz", &src);
    let run = p.mz(&["check", "units.mz"]);
    assert!(!run.ok);
    let out = run.all();
    assert!(!out.contains("Some("), "{out}");
    assert!(
        out.contains("error[check:monophonic]: target `lead` failed: value 0.92 s, limit 0 s"),
        "{out}"
    );
    assert!(
        out.contains(
            "error[check:range]: target `lead` failed: value G4 (MIDI 67), limit < C4 (MIDI 60)"
        ),
        "{out}"
    );
    // Each failing rule is located in the source.
    assert!(out.contains("  --> units.mz:14:13"), "{out}");
    assert!(out.contains("  --> units.mz:14:25"), "{out}");
}

#[test]
fn a_failed_assertion_prints_its_message_and_both_sides() {
    let p = Project::new();
    let src = piece(
        "assert",
        TONE,
        "let xs = [1, 2, 3]\ncheck len(xs) > 5, \"need more points\"\n",
    );
    p.write("assert.mz", &src);
    let run = p.mz(&["check", "assert.mz"]);
    assert!(!run.ok);
    assert!(
        run.stdout
            .contains("error[check:assert]: need more points: `3 > 5` is false"),
        "{}",
        run.all()
    );
    assert_eq!(count(&run.all(), "need more points: "), 1);
}

#[test]
fn the_summary_counts_rules_not_declarations() {
    let p = Project::new();
    let src = piece(
        "rules",
        TONE,
        "check lead: monophonic, range(40 .. 90)\ncheck master: lufs(< -6LUFS), true_peak(< -1dBTP), crest(< 30dB)\ncheck 1 < 2\n",
    );
    p.write("rules.mz", &src);
    let run = p.mz(&["check", "rules.mz"]);
    assert!(run.ok, "{}", run.all());
    assert!(run.stdout.contains("6 check rules)"), "{}", run.stdout);
}

#[test]
fn json_keeps_non_finite_measurements_and_baselines_read_them_back() {
    let p = Project::new();
    // Rests only: the render is silent, so its loudness is not a number.
    let src = piece("silent", "r:w", "");
    p.write("silent.mz", &src);
    let run = p.mz(&["check", "--audio", "--json", "silent.mz"]);
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
    let lufs = rows
        .iter()
        .find(|r| r["gate_id"] == "telemetry.lufs")
        .expect("lufs row");
    assert_eq!(lufs["value"], "-inf", "{lufs}");
    let mid_side = rows
        .iter()
        .find(|r| r["gate_id"] == "telemetry.mid_side_db")
        .expect("mid/side row");
    assert_eq!(mid_side["value"], "NaN", "{mid_side}");
    // Rows keep the metric's field order (not alphabetical).
    let order: Vec<usize> = [
        "\"gate_id\"",
        "\"target\"",
        "\"value\"",
        "\"baseline_delta\"",
    ]
    .iter()
    .map(|key| run.stdout.find(key).unwrap())
    .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{}", run.stdout);

    let text = p.mz(&["check", "--audio", "silent.mz"]);
    assert!(
        text.stdout.contains("| telemetry.lufs | -inf LUFS |")
            && text.stdout.contains("| telemetry.lra | NaN |"),
        "{}",
        text.stdout
    );

    let saved = p.mz(&["check", "--save-baseline", "base.json", "silent.mz"]);
    assert!(saved.ok, "{}", saved.all());
    let again = p.mz(&["check", "--baseline", "base.json", "silent.mz"]);
    assert!(again.ok, "{}", again.all());
    // A finite row compares; a non-finite one cannot and says so.
    assert!(
        again.stdout.contains("| -240.00 dBTP | +0.00 dBTP |"),
        "{}",
        again.stdout
    );
    assert!(again.stdout.contains("| NaN | - | - |"), "{}", again.stdout);
}

#[test]
fn lra_honours_a_floor_and_a_window() {
    let p = Project::new();
    // The limit column shows the bound as written, both ends of a window.
    for (name, rule, limit) in [
        ("floor", "lra(> 6LU)", "> 6.00 LU"),
        ("window", "lra(6LU .. 9LU)", "6.00 LU .. 9.00 LU"),
    ] {
        let src = piece(name, "c4:w", &format!("check master: {rule}\n"));
        p.write(&format!("{name}.mz"), &src);
        let run = p.mz(&["check", "--audio", &format!("{name}.mz")]);
        assert!(!run.ok, "`{rule}` passed:\n{}", run.all());
        let row = run
            .stdout
            .lines()
            .find(|l| l.contains("| lra |"))
            .unwrap_or_else(|| panic!("no lra row:\n{}", run.stdout));
        assert!(row.starts_with("| FAIL |"), "`{rule}`: {row}");
        assert!(row.ends_with(&format!("| {limit} |")), "`{rule}`: {row}");
    }
}

#[test]
fn a_window_limit_prints_both_ends() {
    let p = Project::new();
    let src = piece("window", TONE, "check lead: range(64 .. 66)\n");
    p.write("window.mz", &src);
    let run = p.mz(&["check", "window.mz"]);
    assert!(!run.ok);
    assert!(
        run.stdout.contains("limit E4 (MIDI 64) .. F#4 (MIDI 66)"),
        "{}",
        run.all()
    );
}

#[test]
fn baseline_tracks_measurements_across_edits_and_rejects_conflicts() {
    let p = Project::new();
    let score = r#"piece shared
tempo 120bpm
form first:5 second:2 last:1
let level = -12dB
part one : Poly { score { | c2:w | * 8 } }
part two : Poly { score { | g4:w | * 8 } }
track left = one -> synth.studio() -> master @ level, pan = -1
track right = two -> synth.studio() -> master @ level, pan = 1
"#;
    let rules = "check master: ltas(2kHz..4kHz, < 0dB), ltas(4kHz..8kHz, < 0dB), sub_mono_corr(35Hz, > -1), sub_mono_corr(150Hz, > -1)\n";
    let path = p.write("piece.mz", &format!("{score}{rules}"));
    let saved = p.mz(&[
        "check",
        "--no-daemon",
        "--save-baseline",
        "base.json",
        "piece.mz",
    ]);
    assert!(saved.ok, "{}", saved.all());
    let mut base: serde_json::Value =
        serde_json::from_slice(&std::fs::read(p.path("base.json")).unwrap()).unwrap();
    assert_eq!(base["piece"], "shared");
    for field in ["source_sha256", "engine_sha256"] {
        assert_eq!(base[field].as_str().unwrap().len(), 64);
    }
    let compare = || {
        let run = p.mz(&[
            "check",
            "--no-daemon",
            "--baseline",
            "base.json",
            "--json",
            "piece.mz",
        ]);
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(&run.stdout).unwrap_or_else(|_| panic!("{}", run.all()));
        (run, rows)
    };
    let (run, original) = compare();
    assert!(run.ok, "{}", run.all());
    assert!(
        original.iter().all(|row| row["baseline_delta"] == 0.0),
        "{}",
        run.all()
    );
    assert_ne!(original[2]["value"], original[3]["value"]);
    assert_eq!(
        original[2]["analysis"]["settings"]["SubMono"]["cutoff_hz"],
        35.0
    );
    assert_eq!(
        original[3]["analysis"]["settings"]["SubMono"]["cutoff_hz"],
        150.0
    );

    // Changing the duration invalidates every audio comparison, once per run.
    assert!(!run.stderr.contains("frames"), "{}", run.all());
    let longer = score.replace("last:1", "last:2");
    std::fs::write(&path, format!("{longer}{rules}")).unwrap();
    let (run, rows) = compare();
    assert!(run.ok, "{}", run.all());
    assert!(rows.iter().all(|row| row["baseline_delta"].is_null()));
    assert_eq!(run.stderr.matches("frames").count(), 1, "{}", run.all());
    for row in [&original[0], &rows[0]] {
        let frames = row["analysis"]["frames"].as_u64().unwrap();
        assert!(run.stderr.contains(&frames.to_string()), "{}", run.all());
    }

    let reordered = "check master: sub_mono_corr(150Hz, > -1), sub_mono_corr(35Hz, > 0.99), sub_mono_corr(35Hz, > -1), sub_mono_corr(80Hz, > -1), ltas(4kHz..8kHz, < 0dB), ltas(2kHz..4kHz, < 0dB)\n";
    std::fs::write(&path, format!("{score}// moved\n{reordered}")).unwrap();
    let (run, rows) = compare();
    assert!(!run.ok);
    assert_eq!(rows[1]["severity"], "Fail");
    assert_eq!(rows[2]["severity"], "Pass");
    for i in [0, 1, 2, 4, 5] {
        assert_eq!(rows[i]["baseline_delta"], 0.0, "{}", run.all());
    }
    assert!(rows[3]["baseline_delta"].is_null());
    let report = p.mz(&[
        "check",
        "--no-daemon",
        "--baseline",
        "base.json",
        "piece.mz",
    ]);
    assert!(
        report.stdout.contains("sub_mono_corr(35 Hz)")
            && report.stdout.contains("sub_mono_corr(150 Hz)")
    );

    std::fs::write(
        &path,
        format!("{score}{rules}").replace("piece shared", "piece another"),
    )
    .unwrap();
    let (run, rows) = compare();
    assert!(!run.ok && run.stderr.contains("another"), "{}", run.all());
    assert!(rows.iter().all(|row| row["baseline_delta"].is_null()));

    std::fs::write(&path, format!("{score}{rules}")).unwrap();
    let mut duplicate = base["metrics"][2].clone();
    duplicate["value"] = 0.75.into();
    base["metrics"].as_array_mut().unwrap().push(duplicate);
    p.write("base.json", &base.to_string());
    let (run, rows) = compare();
    assert!(
        !run.ok && run.stderr.contains("conflicting baseline values"),
        "{}",
        run.all()
    );
    assert!(rows.iter().all(|row| row["baseline_delta"].is_null()));
    assert_eq!(rows[2]["value"], original[2]["value"]);
    p.write("base.json", &base["metrics"].to_string());
    let (run, rows) = compare();
    assert!(
        !run.ok && run.stderr.contains("--save-baseline"),
        "{}",
        run.all()
    );
    assert_eq!(rows[2]["value"], original[2]["value"]);
}

#[test]
fn resources_join_cached_worker_choices_without_disclosing_inputs() {
    let p = Project::new();
    p.write("sung.mz", r#"piece sung
meter 4/4
tempo 120bpm
form a:1
part line in a : Vocal(voice = "alto", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}
track vox = line -> vocal.synth(prompt_wav = "private.wav", prompt_text = "confidential", control_mode = "melody") -> master
"#);
    p.write("private.wav", "fixture bytes");
    let backend = format!(
        "python3 -B {}/../../scripts/test_mz_vocal_worker.py --fixture-worker",
        env!("CARGO_MANIFEST_DIR")
    );
    let run = |args: &[&str], cmd: &str| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_mz"))
            .current_dir(p.dir.path())
            .args(args)
            .env("XDG_CONFIG_HOME", p.path("config"))
            .env("XDG_CACHE_HOME", p.path("cache"))
            .env("XDG_RUNTIME_DIR", p.path("run"))
            .env("MZ_VOCAL_CACHE_DIR", p.path("takes"))
            .env_remove("MZ_VOCAL_CONFIG")
            .env("MZ_VOCAL_BACKEND", cmd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let report = |cmd: &str| {
        run(
            &[
                "check",
                "--no-daemon",
                "--resources",
                "assets.json",
                "sung.mz",
            ],
            cmd,
        );
        let raw = std::fs::read_to_string(p.path("assets.json")).unwrap();
        for secret in [
            "python3",
            "fixture-worker",
            "hold",
            "private.wav",
            "confidential",
            "missing-worker",
            p.dir.path().to_str().unwrap(),
        ] {
            assert!(!raw.contains(secret), "{raw}");
        }
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        value["vocals"][0].clone()
    };
    assert_eq!(report("missing-worker")["executable_available"], false);
    assert_eq!(
        report("missing-worker")["groups"][0]["phrases"][0]["status"],
        "unavailable"
    );
    assert_eq!(
        report("")["groups"][0]["phrases"][0]["status"],
        "substituted"
    );
    assert_eq!(report("builtin")["backend"], "builtin");
    let before = report(&backend);
    assert_eq!(before["model_pin"], "unpinned");
    assert_eq!(
        before["groups"][0]["phrases"][0]["source"], "uncached",
        "{before}"
    );
    assert!(!p.path("vocals").exists());
    run(&["vocals", "sung.mz"], &backend);
    let after = report(&backend);
    let phrase = &after["groups"][0]["phrases"][0];
    assert_eq!(phrase["source"], "cached_aligned", "{after}");
    assert!(phrase["notes"][0]["tone_id"].is_number());
    assert_eq!(
        phrase["worker"]["notes"][0]["phones"],
        serde_json::json!(["HH", "OW1", "L", "D"])
    );
    assert_eq!(phrase["worker"]["notes"][1]["default_vowel"], true);
    p.write("private.wav", "different bytes");
    assert_eq!(
        report(&backend)["groups"][0]["phrases"][0]["source"],
        "uncached"
    );
    let score = std::fs::read_to_string(p.path("sung.mz")).unwrap();
    let score = score.replace("synth(", "synth(depends = [\"singer.yaml\"], ");
    p.write("sung.mz", &score);
    p.write("singer.yaml", "vibrato: 1");
    run(&["vocals", "sung.mz"], &backend);
    let declared = report(&backend);
    assert_eq!(declared["model_pin"], "declared_inputs");
    let source = |report: &serde_json::Value| report["groups"][0]["phrases"][0]["source"].clone();
    assert_eq!(source(&declared), "cached_aligned");
    p.write("singer.yaml", "vibrato: 2");
    assert_eq!(source(&report(&backend)), "uncached");
}
