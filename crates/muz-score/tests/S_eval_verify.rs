//! Regressions found while verifying the strict evaluator: arithmetic on two
//! numbers of unrelated dimensions, and `automate ... = curve(...)` values and
//! positions, which used to skip the unit checks ramp endpoints get.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{DimHint, Value};
use muz_types::CANONICAL_PPQ;

fn num(src: &str) -> (f64, DimHint) {
    match value(src) {
        Value::Num { value, dim } => (value, dim),
        other => panic!("`{src}` should be a number, got {other:?}"),
    }
}

#[test]
fn arithmetic_on_unrelated_dimensions_is_an_error() {
    for src in [
        "let x = 1s + 1Hz",
        "let x = 1s - 1Hz",
        "let x = c4 + 3s",
        "let x = 2s * 3dB",
        "let x = 1beats * 1beats",
        "let x = 1 / 2dB",
        "let x = 2s / 1beats",
        "let x = 5s % 2Hz",
        "let x = 5 % 2s",
        // Through a function, where the static checker cannot see the units.
        "fn add(a, b) = a + b\nlet x = add(1s, 1Hz)",
    ] {
        let error = failure(src);
        assert_eq!(error.code(), Some("E0342"), "{src}: {}", error.message);
        assert!(error.span.is_some(), "{src}: no span");
    }
}

#[test]
fn arithmetic_that_means_something_keeps_or_derives_its_dimension() {
    assert_eq!(num("let x = 1s + 250ms"), (1.25, DimHint::Seconds));
    assert_eq!(num("let x = 2s + 1"), (3.0, DimHint::Seconds));
    assert_eq!(num("let x = c4 + 3st"), (63.0, DimHint::Pitch));
    assert_eq!(num("let x = 3st + c4"), (63.0, DimHint::Pitch));
    assert_eq!(num("let x = 5Hz * 2s"), (10.0, DimHint::None));
    assert_eq!(num("let x = 50% * 2s"), (1.0, DimHint::Seconds));
    assert_eq!(num("let x = 2s * 50%"), (1.0, DimHint::Seconds));
    assert_eq!(num("let x = 1 / 2s"), (0.5, DimHint::Hz));
    assert_eq!(num("let x = 1 / 4Hz"), (0.25, DimHint::Seconds));
    assert_eq!(num("let x = 4s / 2s"), (2.0, DimHint::None));
    assert_eq!(num("let x = 4s / 2"), (2.0, DimHint::Seconds));
    let (v, d) = num("let x = 5beats % 2beats");
    assert_eq!((v, d), (CANONICAL_PPQ as f64, DimHint::Ticks));
    // `float` strips the dimension for code that wants the raw magnitude.
    assert_eq!(num("let x = float(1s) + 1Hz"), (2.0, DimHint::Hz));
}

fn gain_piece(automate: &str) -> String {
    format!(
        "{PART}track t = p -> synth.studio() -> [comp(id = \"c\"), fx(\"fx.gain\", {{ id: \"g\" }})] -> master\n{automate}\n"
    )
}

fn waypoint_values(automate: &str) -> Vec<(i64, f32)> {
    let ws = compile_ok(&gain_piece(automate));
    ws.topology.automations[0]
        .waypoints
        .iter()
        .map(|w| (w.0.0, w.1))
        .collect()
}

#[test]
fn automation_curve_values_are_read_in_the_parameter_unit() {
    // `5ms` on an `_ms` parameter is 5, as it is for a ramp, not 0.005.
    assert_eq!(
        waypoint_values("automate t.c.attack_ms = curve([[0beats, 5ms], [4beats, 20ms]])"),
        vec![(0, 5.0), (4 * CANONICAL_PPQ, 20.0)]
    );
    // A level in Hz on a dB parameter is an error, not -3 dB.
    let errors = compile_errors(&gain_piece(
        "automate t.g.gain_db = curve([[0beats, -3Hz], [4beats, 0Hz]])",
    ));
    assert_eq!(errors[0].code, "E0346", "{}", messages(&errors));
    // Plain numbers stay in the parameter's own unit.
    assert_eq!(
        waypoint_values("automate t.g.gain_db = curve([[0, -12], [4, 0]])"),
        vec![(0, -12.0), (4 * CANONICAL_PPQ, 0.0)]
    );
}

#[test]
fn automation_curve_positions_are_score_time() {
    // Seconds used to be read as beats.
    let errors = compile_errors(&gain_piece(
        "automate t.g.gain_db = curve([[0s, -12dB], [2s, 0dB]])",
    ));
    assert_eq!(errors[0].code, "E0346", "{}", messages(&errors));
    // A plain position beside beats is beats, not ticks.
    assert_eq!(
        waypoint_values(
            "automate t.g.gain_db = curve([[0beats, -12dB], [2, -6dB], [4beats, 0dB]])"
        ),
        vec![
            (0, -12.0),
            (2 * CANONICAL_PPQ, -6.0),
            (4 * CANONICAL_PPQ, 0.0)
        ]
    );
}

#[test]
fn a_curve_mixes_no_dimensions() {
    for src in [
        "let c = curve([[0s, 1], [4beats, 2]])",
        "let c = curve([[0, 1dB], [4, 2Hz]])",
        // A plain value beside times: seconds or milliseconds?
        "let c = curve([[0, 5ms], [4, 10]])",
        "let c = curve_add(curve([[0, 1dB]]), curve([[0, 1Hz]]))",
        "let c = curve_add(curve([[0s, 1]]), curve([[0beats, 1]]))",
        "let c = curve([[0, 1dB], [4, 2dB]]).map(fn(y, x) => if x > 1 { y } else { 1Hz })",
    ] {
        assert_eq!(code(src), "E0342", "{src}");
    }
    // A plain zero is the same in any unit.
    value("let c = curve([[0, 0], [4, 10ms]])");
    // A curve keeps its value dimension through `points`, `map` and `curve_add`.
    assert!(matches!(
        value("let c = curve([[0, -3dB], [4, 0dB]]).points[0][1]"),
        Value::Num {
            dim: DimHint::Db,
            ..
        }
    ));
    assert!(matches!(
        value("let c = curve_add(curve([[0, -3dB], [4, 0dB]]), 1dB).points[1][1]"),
        Value::Num { value, dim: DimHint::Db } if value == 1.0
    ));
    assert!(matches!(
        value("let c = curve([[0, 1Hz]]).map(fn(y, x) => y * 2).points[0][1]"),
        Value::Num { value, dim: DimHint::Hz } if value == 2.0
    ));
}

#[test]
fn slices_and_fractional_positions_are_checked_like_indices() {
    for (src, index) in [
        ("let x = [1, 2, 3][1..9]", 9),
        ("let x = [1, 2, 3][4..4]", 4),
        ("let x = [1, 2, 3][2..1]", 1),
        ("let x = [1, 2, 3][-1..2]", -1),
    ] {
        assert_eq!(
            kind(src),
            muz_score::eval::EvalErrorKind::IndexOutOfRange { index, len: 3 },
            "{src}"
        );
    }
    for src in [
        "let x = [1, 2, 3][1.6]",
        "let x = [1, 2, 3][0.5..2]",
        "let x = [1, 2, 3][0..1.5]",
        "let x = \"abc\"[0.4]",
    ] {
        assert_eq!(code(src), "E0330", "{src}");
    }
    assert!(matches!(value("let x = [1, 2, 3][3..3]"), Value::List(xs) if xs.is_empty()));
    assert!(matches!(value("let x = [1, 2, 3][0..3]"), Value::List(xs) if xs.len() == 3));
    assert_eq!(num("let x = [1, 2, 3][2.0]").0, 3.0);
}
