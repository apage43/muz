//! Pitch arithmetic (a pitch used as a number is its MIDI note number), explicit
//! score time units, and spellings across the B/C boundary.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{DimHint, Value};

fn num(src: &str) -> (f64, DimHint) {
    match value(src) {
        Value::Num { value, dim, .. } => (value, dim),
        other => panic!("`{src}` should be a number, got {other:?}"),
    }
}

const BEAT: f64 = muz_types::CANONICAL_PPQ as f64;

#[test]
fn a_pitch_minus_a_number_is_a_plain_number() {
    assert_eq!(num("let d = A4 - 45"), (24.0, DimHint::None));
    assert_eq!(num("let d = A4 - C4"), (9.0, DimHint::None));
    assert_eq!(num("let d = A4 * 2"), (138.0, DimHint::None));
    assert_eq!(num("let d = A4 % 12"), (9.0, DimHint::None));
    // Functions of a plain number read a pitch as its note number.
    let (v, dim) = num("let d = pow(2, (A4 - 57) / 12)");
    assert!((v - 2.0).abs() < 1e-12 && dim == DimHint::None);
    assert_eq!(num("let d = sqrt(C4 - 24)"), (6.0, DimHint::None));
    assert_eq!(num("let d = sqrt(C4) * sqrt(C4)").0.round(), 60.0);
    // An interval still transposes a pitch.
    assert_eq!(num("let d = A4 + 2st"), (71.0, DimHint::Pitch));
    assert_eq!(num("let d = A4 - 1st"), (68.0, DimHint::Pitch));
}

#[test]
fn the_reported_duration_from_a_pitch_field_scales_like_a_plain_number() {
    // A record field holding a pitch literal, a duration derived from it, then
    // scaled to score time: it must come out in beats, not ~960000 times longer.
    let src = "let x = { p: A4, t: 0.5 }\n\
               let d = 4 - clamp((x.p - 45) * 0.012, 0.0, 0.32) - x.t\n\
               let e = d * 1beats";
    let (ticks, dim) = num(src);
    assert_eq!(dim, DimHint::Ticks);
    assert!((ticks / BEAT - 3.212).abs() < 1e-9, "{}", ticks / BEAT);
    // The same expression on a pitch read back from `notes(...)`.
    let src = "let x = notes(score { | a4:w | })[0]\n\
               let d = 4 - clamp((x.pitch - 45) * 0.012, 0.0, 0.32) - 0.5\n\
               let e = d * 1beats";
    let (ticks, dim) = num(src);
    assert_eq!(dim, DimHint::Ticks);
    assert!((ticks / BEAT - 3.212).abs() < 1e-9, "{}", ticks / BEAT);
}

#[test]
fn pitch_arithmetic_passes_the_static_checker() {
    let ws = compile_ok(&format!(
        "{PART}let a = A4 - 45\nlet b = (A4 - 45) * 1beats\nlet c = A4 - C4\nlet d = A4 + 2st\nlet e = 2st + A4\nlet f = A4 / 2\n"
    ));
    assert!(ws.warnings.is_empty(), "{}", messages(&ws.warnings));
    // A pitch plus a time is still an error.
    let errors = compile_errors(&format!("{PART}let a = A4 + 1s\n"));
    assert!(messages(&errors).contains("E0201"), "{}", messages(&errors));
}

#[test]
fn score_time_requires_explicit_units_except_for_scaling() {
    for expr in ["1beats + 2", "2 - 1beats", "3beats % 2", "2 / 1beats"] {
        assert_eq!(code(&format!("let d = {expr}")), "E0342");
    }
    assert_eq!(num("let d = 3beats % 2beats"), (BEAT, DimHint::Ticks));
    assert_eq!(num("let d = 2beats / 1beats"), (2.0, DimHint::None));
    assert_eq!(num("let d = 1beats * 2"), (2.0 * BEAT, DimHint::Ticks));
    // Comparisons and min/max never mix score time with a plain number
    // (DESIGN 37): write the unit.
    assert_eq!(
        num("let d = max(1beats, 2beats)"),
        (2.0 * BEAT, DimHint::Ticks)
    );
    assert_eq!(
        num("let d = clamp(5beats, 1beats, 4beats)"),
        (4.0 * BEAT, DimHint::Ticks)
    );
    assert!(matches!(
        value("let d = 2beats > 1beats"),
        Value::Bool(true)
    ));
    assert!(matches!(
        value("let d = span(score { | c4:w | }) == 4beats"),
        Value::Bool(true)
    ));
}

#[test]
fn sharp_and_flat_spellings_cross_the_octave_boundary_when_evaluated() {
    let Value::List(xs) =
        value("let d = [B#4, Cb4, cb4, note(\"b#4\", 1beats), note(\"cb4\", 1beats)]")
    else {
        panic!("list expected");
    };
    let midi = |v: &Value| match v {
        Value::Num { value, .. } => *value,
        Value::Pattern(p) => p.notes[0].midi_in_key(None),
        other => panic!("{other:?}"),
    };
    let got: Vec<f64> = xs.iter().map(midi).collect();
    assert_eq!(got, vec![72.0, 59.0, 59.0, 72.0, 59.0]);
}
