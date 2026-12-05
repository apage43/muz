//! Modifier arguments are validated in every form they can be written in, and their
//! range errors read like the values a composer writes: units shown, no 300-digit bounds,
//! and a whole-number requirement stated as such.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{EvalErrorKind, Value};
use muz_score::perf_meta::PerformModifier;
use muz_score::{ArgUnit, readable_number};
use muz_types::StrumDirection;

fn modifier(src: &str) -> PerformModifier {
    match value(src) {
        Value::Modifier(m) => m,
        other => panic!("`{src}` should be a modifier, got {other:?}"),
    }
}

fn message(src: &str) -> String {
    failure(src).message
}

#[test]
fn X_perform_strum_validates_every_argument_form() {
    for (src, direction, step_s) in [
        ("let m = strum(up 4ms)", StrumDirection::Up, 0.004),
        ("let m = strum(down, 30ms)", StrumDirection::Down, 0.03),
        ("let m = strum(12ms)", StrumDirection::Down, 0.012),
        ("let m = strum(up)", StrumDirection::Up, 0.004),
        (
            "let m = strum(dir = up, step = 7ms)",
            StrumDirection::Up,
            0.007,
        ),
        (
            "let m = strum(down, time = 5ms)",
            StrumDirection::Down,
            0.005,
        ),
    ] {
        let PerformModifier::Strum {
            direction: d,
            step_s: s,
        } = modifier(src)
        else {
            panic!("{src}");
        };
        assert_eq!(d, direction, "{src}");
        assert!((s - step_s).abs() < 1e-12, "{src}: {s}");
    }
    // A number where the direction goes, or a second step time, is an error: `strum(3,
    // 30ms)` used to strum down, and `strum(30ms, 3)` staggered the notes by 3 seconds.
    for src in [
        "let m = strum(3, 30ms)",
        "let m = strum(30ms, 3)",
        "let m = strum(30ms, up)",
    ] {
        assert_eq!(code(src), "E0327", "{src}: {}", message(src));
    }
    // Each argument once, whichever way it is written.
    for src in [
        "let m = strum(down, dir = up)",
        "let m = strum(4ms, step = 5ms)",
        "let m = strum(up 4ms, time = 5ms)",
    ] {
        assert!(
            matches!(kind(src), EvalErrorKind::DuplicateArgument { .. }),
            "{src}: {}",
            message(src)
        );
    }
}

#[test]
fn X_perform_smooth_velocity_is_a_modifier_with_a_checked_weight() {
    let PerformModifier::SmoothVelocity { weight } = modifier("let m = smooth_velocity(25%)")
    else {
        panic!("smooth_velocity");
    };
    assert!((weight - 0.25).abs() < 1e-6);
    let PerformModifier::SmoothVelocity { weight } = modifier("let m = smooth_velocity()") else {
        panic!("smooth_velocity");
    };
    assert!((weight - 0.5).abs() < 1e-6);
    assert_eq!(code("let m = smooth_velocity(150%)"), "E0347");
    assert_eq!(code("let m = smooth_velocity(20ms)"), "E0346");
}

#[test]
fn X_perform_range_messages_show_readable_bounds_with_units() {
    // A non-finite time has no bounds to print.
    let text = message("let m = displace(1e999)");
    assert!(
        text.contains("must be a finite number, found inf"),
        "{text}"
    );
    assert!(!text.contains("00000000"), "{text}");
    // A negative time shows its unit, the bound too.
    let text = message("let m = humanize(timing = -5ms)");
    assert!(text.contains("at least 0 s, found -5 ms"), "{text}");
    let text = message("let m = slur(-2s)");
    assert!(text.contains("found -2 s"), "{text}");
    // A gate has one range, wherever it is written.
    let text = message("let m = gate(300%)");
    assert!(text.contains("between 0.01 and 2, found 3"), "{text}");
}

#[test]
fn X_perform_a_seed_must_be_a_whole_number_and_says_so() {
    let text = message("let m = humanize(seed = 1.9)");
    assert!(
        text.contains("must be a whole number between 0 and 4294967295, found 1.9"),
        "{text}"
    );
    let EvalErrorKind::ArgumentRange { unit, .. } = kind("let m = humanize(seed = 1.9)") else {
        panic!("a range error");
    };
    assert_eq!(unit, ArgUnit::Whole);
}

#[test]
fn X_perform_numbers_print_as_written() {
    assert_eq!(readable_number(f64::MAX), "1.7976931348623157e308");
    assert_eq!(readable_number(4_294_967_295.0), "4294967295");
    assert_eq!(readable_number(0.005), "0.005");
    assert_eq!(readable_number(1.5e-7), "1.5e-7");
    assert_eq!(readable_number(-0.25), "-0.25");
    assert_eq!(readable_number(f64::NEG_INFINITY), "-inf");
    assert_eq!(ArgUnit::Seconds.show(-0.005), "-5 ms");
    assert_eq!(ArgUnit::Seconds.show(2.5), "2.5 s");
    assert_eq!(ArgUnit::Beats.show(0.25), "0.25 beats");
    assert_eq!(
        ArgUnit::Seconds.range(f64::NEG_INFINITY, f64::INFINITY),
        "a finite number"
    );
    assert_eq!(
        ArgUnit::Whole.range(2.0, 64.0),
        "a whole number between 2 and 64"
    );
}
