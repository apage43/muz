//! Every shipped `.mz` file passes its own checks: static `mz check` over each
//! `std/` and `packs/` module, each example and each part file of a
//! multi-file example, and `mz check --audio` over each example.

#![allow(non_snake_case)]

mod W_cli_common;
mod X_cli_shipped;

use W_cli_common::Project;
use X_cli_shipped::{check_problems, mz_files, repo_root, subdirs};
use std::path::PathBuf;

/// Every entry of `examples/` that is a piece, each with its own acoustic test below.
const EXAMPLES: [&str; 11] = [
    "centrifuge_band.mz",
    "chamber_miniature.mz",
    "midnight_arpeggio.mz",
    "polyrhythm_etude",
    "string_etude_01_cello_one_pitch_four_ways.mz",
    "string_etude_02_violin_cantabile_and_shifts.mz",
    "string_etude_03_violin_agility_strokes.mz",
    "string_etude_04_cello_polyphony_and_pluck.mz",
    "string_etude_05_viola_elegy_and_mute.mz",
    "string_etude_06_contrabass_scherzo.mz",
    "string_etude_07_quartet_and_section_divisi.mz",
];

#[test]
fn X_cli_every_example_has_an_acoustic_test() {
    let examples = repo_root().join("examples");
    let mut found: Vec<String> = mz_files(&examples)
        .into_iter()
        .chain(subdirs(&examples))
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    found.sort();
    assert_eq!(
        found, EXAMPLES,
        "examples/ changed: give each example an acoustic test in this file"
    );
}

/// The static targets: every std and pack module, every example, and each part
/// file of a multi-file example on its own beside its spine.
fn static_targets() -> Vec<PathBuf> {
    let root = repo_root();
    let mut targets = mz_files(&root.join("std"));
    targets.extend(mz_files(&root.join("packs")));
    let examples = root.join("examples");
    targets.extend(mz_files(&examples));
    for dir in subdirs(&examples) {
        targets.extend(mz_files(&dir));
        targets.push(dir);
    }
    targets
}

#[test]
fn X_cli_every_shipped_module_passes_static_check() {
    let targets = static_targets();
    assert!(
        targets.len() >= 30,
        "expected every shipped module, found {targets:?}"
    );
    eprintln!("checking {} shipped targets", targets.len());
    let p = Project::new();
    let failures: Vec<String> = targets
        .iter()
        .filter_map(|target| {
            check_problems(&p, target, &[], &[])
                .map(|why| format!("{}:\n    {why}", target.display()))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "shipped modules fail `mz check`:\n{}",
        failures.join("\n")
    );
}

#[test]
fn X_cli_the_judge_flags_warnings_and_failing_rules() {
    // A short bar (W0301), a rule that cannot run on a synth (Warn) and a
    // failing range rule: each one alone makes a target unclean.
    let p = Project::new();
    let short = p.write("short.mz", &W_cli_common::piece("short", "c4:q e4:q", ""));
    let why = check_problems(&p, &short, &[], &[]).expect("a W0301 piece is not clean");
    assert!(why.contains("W0301"), "{why}");
    let range = p.write(
        "range.mz",
        &W_cli_common::piece("range", "c4:q e4:q g4:q c5:q", "check lead: range(< 60)\n"),
    );
    let why = check_problems(&p, &range, &[], &[]).expect("a failing rule is not clean");
    assert!(why.contains("Fail range"), "{why}");
    let clean = p.write(
        "clean.mz",
        &W_cli_common::piece(
            "clean",
            "c4:q e4:q g4:q c5:q",
            "check lead: range(C4..C5)\n",
        ),
    );
    assert_eq!(check_problems(&p, &clean, &[], &[]), None);
}

#[test]
fn X_cli_judge_requires_a_successful_process_and_a_clean_report() {
    use X_cli_shipped::report_problems;
    use muz_types::{GateMetric, GateSeverity};

    let judge = |ok, stdout: &str, stderr: &str, expected: &[&str]| {
        let run = W_cli_common::Run {
            ok,
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        report_problems(&run, expected)
    };
    let row = |severity| GateMetric::new("check", "lead", 1.0, severity);
    let report = |severity| serde_json::to_string(&[row(severity)]).unwrap();
    let clean = report(GateSeverity::Pass);
    let warn = report(GateSeverity::Warn);
    let fail = report(GateSeverity::Fail);

    for stdout in ["[]", &clean, &report(GateSeverity::Info)] {
        assert_eq!(judge(true, stdout, "", &[]), None);
    }
    for bad in ["", "garbage", "{}", "[null]", r#"[{"severity":"Pass"}]"#] {
        assert!(judge(true, bad, "", &[]).is_some(), "{bad}");
    }
    // Silence has a valid non-finite representation in the CLI report.
    let mut telemetry = serde_json::to_value(row(GateSeverity::Info)).unwrap();
    telemetry["value"] = "-inf".into();
    assert_eq!(judge(true, &format!("[{telemetry}]"), "", &[]), None);
    telemetry["value"] = "loud".into();
    assert!(judge(true, &format!("[{telemetry}]"), "", &[]).is_some());
    assert!(judge(false, &clean, "", &[]).is_some());
    assert!(judge(true, &warn, "", &[]).is_some());
    assert!(judge(true, &clean, " warning[W0301]: short bar", &[]).is_some());
    assert!(judge(true, &clean, "error[E0558]: impossible", &[]).is_some());
    let allowed = ["W0363", "check"];
    assert_eq!(
        judge(true, &warn, "warning[W0363]: fallback", &allowed),
        None
    );
    assert!(judge(true, &fail, "", &allowed).is_some());
    assert!(judge(true, &warn, "warning[W03630]: unrelated", &allowed).is_some());
}

/// Runs `mz check --audio` on one example and requires every rule to pass.
/// `expected` names stderr diagnostics the example is known to raise.
fn acoustic(example: &str, expected: &[&str]) {
    acoustic_with(example, &[], expected);
}

/// [`acoustic`] with `extra` flags after `--audio`.
fn acoustic_with(example: &str, extra: &[&str], expected: &[&str]) {
    let target = repo_root().join("examples").join(example);
    let p = Project::new();
    let mut args = vec!["--audio"];
    args.extend_from_slice(extra);
    if let Some(why) = check_problems(&p, &target, &args, expected) {
        panic!("`mz check --audio examples/{example}` fails:\n    {why}");
    }
}

#[test]
fn X_cli_acoustic_chamber_miniature() {
    acoustic("chamber_miniature.mz", &[]);
}

#[test]
fn X_cli_acoustic_midnight_arpeggio() {
    acoustic("midnight_arpeggio.mz", &[]);
}

#[test]
fn X_cli_acoustic_polyrhythm_etude() {
    acoustic("polyrhythm_etude", &[]);
}

/// The test's XDG config has no vocal backend, so `--allow-vocal-fallback` has
/// the built-in voice sing the vocal part (W0363 on stderr and the
/// `render.vocal_fallback` row are expected, the other report rows must pass).
#[test]
fn X_cli_acoustic_centrifuge_band() {
    acoustic_with(
        "centrifuge_band.mz",
        &["--allow-vocal-fallback"],
        &["W0363", "render.vocal_fallback"],
    );
}

#[test]
fn X_cli_acoustic_string_etude_01_cello_one_pitch_four_ways() {
    acoustic("string_etude_01_cello_one_pitch_four_ways.mz", &[]);
}

#[test]
fn X_cli_acoustic_string_etude_02_violin_cantabile_and_shifts() {
    acoustic("string_etude_02_violin_cantabile_and_shifts.mz", &[]);
}

#[test]
fn X_cli_acoustic_string_etude_03_violin_agility_strokes() {
    acoustic("string_etude_03_violin_agility_strokes.mz", &[]);
}

#[test]
fn X_cli_acoustic_string_etude_04_cello_polyphony_and_pluck() {
    acoustic("string_etude_04_cello_polyphony_and_pluck.mz", &[]);
}

#[test]
fn X_cli_acoustic_string_etude_05_viola_elegy_and_mute() {
    acoustic("string_etude_05_viola_elegy_and_mute.mz", &[]);
}

#[test]
fn X_cli_acoustic_string_etude_06_contrabass_scherzo() {
    acoustic("string_etude_06_contrabass_scherzo.mz", &[]);
}

#[test]
fn X_cli_acoustic_string_etude_07_quartet_and_section_divisi() {
    acoustic("string_etude_07_quartet_and_section_divisi.mz", &[]);
}
