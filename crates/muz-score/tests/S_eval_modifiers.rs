//! Modifier constructor arguments are checked for unit and range: beats are
//! not seconds, and a percentage written as a bare 72 is not a ratio of 72.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{EvalErrorKind, Value};
use muz_score::perf_meta::PerformModifier;

fn modifier(src: &str) -> PerformModifier {
    match value(src) {
        Value::Modifier(m) => m,
        other => panic!("`{src}` should be a modifier, got {other:?}"),
    }
}

#[test]
fn time_arguments_reject_beats_and_other_dimensions() {
    for src in [
        "let m = humanize(time = 0.02beats)",
        "let m = humanize(timing = 20Hz)",
        "let m = strum(up 2beats)",
        "let m = strum(step = 1beats)",
        "let m = flam(1beats)",
        "let m = displace(-6dB)",
        "let m = rubato(0.1beats)",
        "let m = slur(30Hz)",
        "let m = pedal(gap = 1beats)",
        "let m = releases(dur = 1beats)",
        "let m = vibrato(delay = 1beats)",
        "let m = groove([10ms, 1beats], [1.0, 0.9])",
    ] {
        assert_eq!(code(src), "E0346", "{src}");
    }
    let EvalErrorKind::ArgumentUnit {
        callee,
        name,
        found,
        ..
    } = kind("let m = humanize(time = 0.02beats)")
    else {
        panic!("expected a unit error");
    };
    assert_eq!(
        (callee.as_str(), name.as_str(), found),
        ("humanize", "timing", "score time")
    );
}

#[test]
fn grid_arguments_take_beats_not_seconds() {
    assert_eq!(code("let m = swing(60%, 0.2s)"), "E0346");
    assert_eq!(code("let m = rubato(20ms, period = 2s)"), "E0346");
    let PerformModifier::Swing { grid_beats, .. } = modifier("let m = swing(60%, 0.25beats)")
    else {
        panic!("swing");
    };
    assert_eq!(grid_beats, 0.25);
    let PerformModifier::Swing { grid_beats, .. } = modifier("let m = swing(60%, 0.5)") else {
        panic!("swing");
    };
    assert_eq!(grid_beats, 0.5);
}

#[test]
fn ratio_and_count_arguments_are_range_checked() {
    for src in [
        "let m = gate(72)",
        "let m = gate(0)",
        "let m = swing(66)",
        "let m = humanize(vel = 5)",
        "let m = pedal(level = 1.5)",
        "let m = pedal(cc = 200)",
        "let m = roll(1)",
        "let m = roll(2.5)",
        "let m = dynamics(0.3 .. 5.0)",
        "let m = accent_bar_start(3)",
        "let m = humanize(seed = -1)",
    ] {
        assert_eq!(code(src), "E0347", "{src}");
    }
    assert_eq!(code("let m = gate(72Hz)"), "E0346");
    let EvalErrorKind::ArgumentRange {
        value, min, max, ..
    } = kind("let m = gate(72)")
    else {
        panic!("expected a range error");
    };
    assert_eq!((value, min, max), (72.0, 0.01, 2.0));
}

#[test]
fn well_formed_modifier_arguments_keep_their_meaning() {
    let PerformModifier::Humanize {
        timing_s,
        velocity,
        seed,
    } = modifier("let m = humanize(time = 20ms, vel = 5%, seed = 3)")
    else {
        panic!("humanize");
    };
    assert!((timing_s - 0.02).abs() < 1e-12);
    assert!((velocity - 0.05).abs() < 1e-6);
    assert_eq!(seed, 3);
    let PerformModifier::Gate { ratio } = modifier("let m = gate(72%)") else {
        panic!("gate");
    };
    assert!((ratio - 0.72).abs() < 1e-12);
    let PerformModifier::Vibrato {
        rate_hz,
        depth_cents,
        delay_s,
    } = modifier("let m = vibrato(5Hz, 0.3st, 120ms)")
    else {
        panic!("vibrato");
    };
    assert_eq!(rate_hz, 5.0);
    assert!((depth_cents - 30.0).abs() < 1e-9);
    assert!((delay_s - 0.12).abs() < 1e-12);
    let PerformModifier::Vibrato { depth_cents, .. } = modifier("let m = vibrato(depth = 20c)")
    else {
        panic!("vibrato");
    };
    assert!((depth_cents - 20.0).abs() < 1e-9);
    let PerformModifier::Dynamics {
        start_scale,
        end_scale,
    } = modifier("let m = dynamics(30% .. 100%)")
    else {
        panic!("dynamics");
    };
    assert!((start_scale - 0.3).abs() < 1e-6 && (end_scale - 1.0).abs() < 1e-6);
    let PerformModifier::Releases {
        release_pitch_offset,
        ..
    } = modifier("let m = releases(offset = -2st)")
    else {
        panic!("releases");
    };
    assert_eq!(release_pitch_offset, -2.0);
    let PerformModifier::Groove {
        timing_offsets_s,
        velocity_scales,
        ..
    } = modifier("let m = groove([0ms, 12ms], [1.0, 85%])")
    else {
        panic!("groove");
    };
    assert_eq!(timing_offsets_s, vec![0.0, 0.012]);
    assert!((velocity_scales[1] - 0.85).abs() < 1e-6);
}

#[test]
fn pattern_with_reports_modifier_argument_errors() {
    let errors = compile_errors(&format!(
        "let m = note(c4, 1beats).with(humanize(time = 0.02beats))\n{PART}track t = p -> synth.studio() -> master\n"
    ));
    assert!(
        messages(&errors).contains("`humanize` expects a time"),
        "{}",
        messages(&errors)
    );
}
