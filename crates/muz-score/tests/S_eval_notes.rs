//! Note records returned to `map_notes`, `flat_map_notes` and `from_notes`
//! are closed: an unknown field or a value of the wrong kind is an error.
//! `notes` and `from_notes` round-trip chord grouping, so `strum` still
//! staggers a rebuilt chord.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{EvalErrorKind, Value};

fn pattern_notes(src: &str) -> Vec<muz_score::eval::PatternNote> {
    match value(src) {
        Value::Pattern(p) => p.notes.clone(),
        other => panic!("`{src}` should be a pattern, got {other:?}"),
    }
}

#[test]
fn an_unknown_note_field_is_an_error_with_candidates() {
    let EvalErrorKind::UnknownNoteField {
        callee,
        field,
        candidates,
    } = kind("let p = note(c4, 1beats).map_notes(fn(n) => { ...n, velocty: 0.1 })")
    else {
        panic!("expected an unknown note field");
    };
    assert_eq!(
        (callee.as_str(), field.as_str()),
        ("pattern.map_notes", "velocty")
    );
    assert_eq!(candidates, vec!["velocity".to_owned()]);
    for src in [
        "let p = note(c4, 1beats).map_notes(fn(n) => { keyswitch: 24 })",
        "let p = note(c4, 1beats).map_notes(fn(n) => { pich: 99 })",
        "let p = note(c4, 1beats).flat_map_notes(fn(n) => [{ ...n, bogus: 1 }])",
        "let p = note(c4, 1beats).flat_map_notes(fn(n) => { ...n, bogus: 1 })",
        "let p = from_notes([{ at: 0, pitch: 60, lenght: 1beats }])",
    ] {
        assert_eq!(code(src), "E0349", "{src}");
    }
}

#[test]
fn note_field_values_of_the_wrong_kind_or_dimension_are_errors() {
    for (src, wanted) in [
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { dur: \"long\" })",
            "E0327",
        ),
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { at: 2s })",
            "E0346",
        ),
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { velocity: 3dB })",
            "E0346",
        ),
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { glide_s: 1beats })",
            "E0346",
        ),
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { slur: 1 })",
            "E0327",
        ),
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { tags: [1] })",
            "E0327",
        ),
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { pitch: \"zz\" })",
            "E0327",
        ),
        (
            "let p = note(c4, 1beats).map_notes(fn(n) => { cc: [[1, 2, 3]] })",
            "E0327",
        ),
    ] {
        assert_eq!(code(src), wanted, "{src}");
    }
}

#[test]
fn every_field_notes_produce_is_accepted_back() {
    let notes = pattern_notes(
        "let p = chord([c4, e4], 1beats).map_notes(fn(n) => { ...n, ks: 24, velocity: 50%, glide: 20ms, at: n.at + 1beats })",
    );
    assert_eq!(notes.len(), 2);
    for n in &notes {
        assert_eq!(n.ks, Some(24));
        assert!((n.velocity - 0.5).abs() < 1e-6);
        assert!((n.glide_s - 0.02).abs() < 1e-9);
        assert_eq!(n.at_ticks, 960_000);
    }
    let rebuilt =
        pattern_notes("let p = from_notes(notes(seq([note(c4, 1beats), note(d4, 1beats)])))");
    assert_eq!(rebuilt.len(), 2);
}

#[test]
fn from_notes_keeps_chords_grouped() {
    let src = "let ch = seq([chord([c4, e4, g4], 2beats), chord([d4, f4, a4], 2beats)])\n\
               let p = from_notes(notes(ch), 4beats)";
    let notes = pattern_notes(src);
    assert_eq!(notes.len(), 6);
    let group_of = |at: i64| -> Vec<u64> {
        notes
            .iter()
            .filter(|n| n.at_ticks == at)
            .map(|n| n.voicing_group)
            .collect()
    };
    let first = group_of(0);
    let second = group_of(2 * 960_000);
    assert!(first.iter().all(|g| *g == first[0] && *g != 0), "{first:?}");
    assert!(
        second.iter().all(|g| *g == second[0] && *g != 0),
        "{second:?}"
    );
    assert_ne!(first[0], second[0]);
    // Separate notes still get separate groups.
    let singles = pattern_notes("let p = from_notes([{ at: 0, pitch: 60 }, { at: 0, pitch: 64 }])");
    assert_ne!(singles[0].voicing_group, singles[1].voicing_group);
}

#[test]
fn a_rebuilt_chord_still_strums() {
    let ws = compile_ok(
        "let ch = chord([c4, e4, g4], 4beats)\n\
         let rebuilt = from_notes(notes(ch), 4beats).with(strum(down 30ms))\n\
         part p in a : Poly = seq([rebuilt, rest(4beats)])\n\
         track t = p -> synth.studio() -> master\n",
    );
    let voicings: Vec<usize> = ws.parts["p"]
        .score
        .events
        .iter()
        .map(|ev| match ev {
            muz_score::ScoreEvent::Voicing { tones, .. } => tones.len(),
        })
        .collect();
    // One three-note voicing, not three single notes, reached by the strum.
    assert_eq!(voicings, vec![3]);
    let perf = &ws.parts["p"].performance;
    assert!(
        perf.scopes
            .iter()
            .flat_map(|s| &s.modifiers)
            .any(|m| matches!(m, muz_score::PerformModifier::Strum { .. })),
        "{perf:?}"
    );
}

#[test]
fn a_velocity_read_suggests_the_readable_spelling_without_changing_input_aliases() {
    let bad = "let p = note(c4, 1beats).map_notes(fn(n) => { velocity: n.vel })";
    assert_eq!(code(bad), "E0331");
    assert!(kind(bad).message().contains("n.velocity"));
    let notes =
        pattern_notes("let p = note(c4, 1beats).map_notes(fn(n) => { vel: n.velocity * 0.5 })");
    assert!(notes[0].velocity > 0.0 && notes[0].velocity <= 0.5);
    assert!(
        !kind("let x = { count: 1 }.vel")
            .message()
            .contains("n.velocity")
    );
}
