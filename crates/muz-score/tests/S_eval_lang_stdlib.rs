//! Integration tests for language, collection, and note-data ergonomics:
//! 1. List `.contains(x)` and `has_tag(n, x)` (builtin & `std/patterns.mz`).
//! 2. Free-form typed `meta` record on notes and deterministic `tags` + `tag` order.
//! 3. `from_notes` group safety with `merge(proto, ...)` and `clip = true`.
//! 4. `sort_by` string keys and key-preserving `group_entries`.
//! 5. Multi-line (`"""..."""`) and raw (`r#"..."#`) strings in evaluation.
//! 6. Velocity clamping (`clamp_vel`, `.vel_scale`, `.vel`, `note(..., clamp = true)`)
//!    and `ScoreTick` seeding (`ticks(t)`, `rand(n.at)`).
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::ScoreEvent;
use muz_score::eval::{DimHint, NoteMetaValue, Value};
use muz_types::{CANONICAL_PPQ, ScoreTick};

fn bool_val(src: &str) -> bool {
    match value(src) {
        Value::Bool(b) => b,
        other => panic!("expected bool for `{src}`, got {other:?}"),
    }
}

fn str_val(src: &str) -> String {
    match value(src) {
        Value::Str(s) => s,
        other => panic!("expected string for `{src}`, got {other:?}"),
    }
}

fn num_val(src: &str) -> (f64, DimHint) {
    match value(src) {
        Value::Num { value, dim, .. } => (value, dim),
        other => panic!("expected number for `{src}`, got {other:?}"),
    }
}

// =========================================================================
// 1. List `.contains(x)` and `has_tag(n, x)`
// =========================================================================

#[test]
fn list_contains_matches_values_and_string_contains_still_works() {
    assert!(bool_val("let x = [1, 2, 3].contains(2)"));
    assert!(!bool_val("let x = [1, 2, 3].contains(9)"));
    assert!(bool_val("let x = [\"a\", \"b\"].contains(\"b\")"));
    assert!(bool_val("let x = [[1, 2], [3, 4]].contains([3, 4])"));
    assert!(bool_val("let x = contains([10, 20], 20)"));
    assert!(bool_val("let x = contains(\"hello world\", \"world\")"));
    assert!(bool_val("let x = \"hello world\".contains(\"world\")"));
    assert_eq!(code("let x = contains(123, 1)"), "E0327");
    assert_eq!(code("let x = contains(\"abc\", 1)"), "E0327");
}

#[test]
fn has_tag_checks_note_tags_as_builtin_method_and_std_helper() {
    assert!(bool_val(
        "let n = notes(note(c4, 1beats, tag = \"accent\"))[0]\n\
         let ok = has_tag(n, \"accent\") && n.has_tag(\"accent\") && n.tags.contains(\"accent\")"
    ));
    assert!(!bool_val(
        "let n = notes(note(c4, 1beats))[0]\n\
         let ok = has_tag(n, \"accent\")"
    ));
    // A bare note record without `tags` returns false rather than erroring.
    assert!(!bool_val(
        "let ok = has_tag({ at: 0beats, pitch: c4 }, \"accent\")"
    ));
    assert_eq!(code("let ok = has_tag({ tags: 42 }, \"accent\")"), "E0327");
    assert_eq!(code("let ok = has_tag({ tags: [\"a\"] }, 1)"), "E0327");

    // Works through `std/patterns.mz` as well (via `compile_target` so `std/` resolves).
    let tmp = tempfile::tempdir().expect("temp dir");
    let piece = tmp.path().join("tags_test.mz");
    std::fs::write(
        &piece,
        "piece tags_test\n\
         use \"std/patterns.mz\" as pat\n\
         meter 4/4\ntempo 120bpm\nkey C major\nform a:2\n\
         let p = seq([note(c4, 1beats, tag = \"ghost\"), note(d4, 1beats)])\n\
         let filtered = p.filter_notes(fn(n) => pat.has_tag(n, \"ghost\"))\n\
         check len(notes(filtered)) == 1 && notes(filtered)[0].pitch == c4\n\
         part lead in a : Poly = seq([filtered, rest(7beats)])\n\
         track t = lead -> synth.studio() -> master\n",
    )
    .expect("write piece");
    let ws = muz_score::compile_target(&piece).expect("compile with std/patterns.mz");
    assert!(ws.check_assertions.iter().all(|c| c.passed));
}

// =========================================================================
// 2. Free-form typed `meta` record and deterministic `tags` + `tag` order
// =========================================================================

#[test]
fn note_meta_preserves_typed_values_through_note_pipeline_distinct_from_express() {
    let src = "\
        let base = note(c4, 1beats,\n\
            express = { brightness: 0.7 },\n\
            meta = { string: 2, fret: 5, chord: \"Em7\", ring: true, delay: 12ms, strokes: [\"down\", \"up\"], extra: { open: false } }\n\
        )\n\
        let mapped = base.map_notes(fn(n) => { ...n, meta: merge(n.meta, { fret: n.meta.fret + 2 }) })\n\
        let rebuilt = from_notes(notes(mapped), 1beats).meta({ picked: true })\n\
        let p = rebuilt\n";
    let Value::Pattern(p) = value(src) else {
        panic!("expected pattern");
    };
    assert_eq!(p.notes.len(), 1);
    let n = &p.notes[0];
    // `express` stays separate from `meta`.
    assert!(n.express.contains_key("brightness"));
    assert!(!n.express.contains_key("fret"));
    assert_eq!(
        n.meta.get("string"),
        Some(&NoteMetaValue::Num {
            value: 2.0,
            dim: DimHint::None
        })
    );
    assert_eq!(
        n.meta.get("fret"),
        Some(&NoteMetaValue::Num {
            value: 7.0,
            dim: DimHint::None
        })
    );
    assert_eq!(
        n.meta.get("chord"),
        Some(&NoteMetaValue::Str("Em7".to_owned()))
    );
    assert_eq!(n.meta.get("ring"), Some(&NoteMetaValue::Bool(true)));
    assert_eq!(
        n.meta.get("delay"),
        Some(&NoteMetaValue::Num {
            value: 0.012,
            dim: DimHint::Seconds
        })
    );
    assert_eq!(n.meta.get("picked"), Some(&NoteMetaValue::Bool(true)));
    assert_eq!(
        n.meta.get("strokes"),
        Some(&NoteMetaValue::List(vec![
            NoteMetaValue::Str("down".to_owned()),
            NoteMetaValue::Str("up".to_owned()),
        ]))
    );

    // `meta: null` clears user metadata cleanly.
    assert!(bool_val(
        "let p = note(c4, 1beats, meta = { a: 1 }).map_notes(fn(n) => { meta: null })\n\
         let ok = len(keys(notes(p)[0].meta)) == 0"
    ));
    // Non-record `meta` or non-data metadata values (closures) are rejected.
    assert_eq!(
        code("let p = note(c4, 1beats).map_notes(fn(n) => { meta: 42 })"),
        "E0327"
    );
    assert_eq!(
        code("let p = note(c4, 1beats).map_notes(fn(n) => { meta: { f: fn(x) => x } })"),
        "E0327"
    );
}

#[test]
fn tags_and_tag_combine_deterministically_with_tag_last() {
    assert!(bool_val(
        "let n = notes(note(c4, 1beats, tags = [\"a\", \"b\"], tag = \"c\"))[0]\n\
         let ok = n.tags == [\"a\", \"b\", \"c\"]"
    ));
    // Re-specifying an existing tag moves it deterministically to the end without duplicating.
    assert!(bool_val(
        "let n = notes(note(c4, 1beats, tags = [\"a\", \"b\"], tag = \"a\"))[0]\n\
         let ok = n.tags == [\"b\", \"a\"]"
    ));
    assert!(bool_val(
        "let p = from_notes([{ at: 0beats, pitch: c4, tags: [\"x\", \"y\"], tag: \"x\" }], 1beats)\n\
         let ok = notes(p)[0].tags == [\"y\", \"x\"]"
    ));
    assert!(bool_val(
        "let p = note(c4, 1beats, tags = [\"x\", \"y\"]).tag(\"x\")\n\
         let ok = notes(p)[0].tags == [\"y\", \"x\"]"
    ));
}

// =========================================================================
// 3. `from_notes` implicit `group` inheritance & span-end clipping
// =========================================================================

#[test]
fn from_notes_separates_inherited_template_groups_with_different_durations() {
    let ws = compile_ok(
        "let proto = notes(note(c4, 1beats))[0]\n\
         let short_n = merge(proto, { at: 0beats, pitch: c4, dur: 1beats })\n\
         let long_n = merge(proto, { at: 0beats, pitch: e4, dur: 4beats })\n\
         let rebuilt = from_notes([short_n, long_n], 4beats)\n\
         check notes(rebuilt)[0].group != notes(rebuilt)[1].group\n\
         part p in a : Poly = seq([rebuilt, rest(4beats)])\n\
         track t = p -> synth.studio() -> master\n",
    );
    assert!(ws.check_assertions.iter().all(|c| c.passed));
    let mut durs: Vec<i64> = ws.parts["p"]
        .score
        .events
        .iter()
        .map(|ev| match ev {
            ScoreEvent::Voicing { dur, .. } => dur.0,
        })
        .collect();
    durs.sort();
    // Longer sustain is preserved (4 beats), never truncated to 1 beat!
    assert_eq!(durs, vec![CANONICAL_PPQ, 4 * CANONICAL_PPQ]);
}

#[test]
fn from_notes_clip_option_trims_and_drops_notes_past_span_without_e0365() {
    let ws = compile_ok(
        "let base = seq([note(c4, 4beats), note(d4, 4beats)])\n\
         let tails = map(notes(base), fn(n) => {\n\
           at: n.at + n.dur,\n\
           dur: 0.25beats,\n\
           pitch: n.pitch,\n\
           velocity: 0.4\n\
         })\n\
         // Last tail starts right at 8beats (the section boundary); clip = true drops it cleanly.\n\
         let rel = from_notes(tails, span(base), clip = true)\n\
         check span(rel) == 8beats && len(notes(rel)) == 1 && notes(rel)[0].at == 4beats\n\
         // A note crossing the boundary gets its duration clipped to the span end.\n\
         let crossing = from_notes([{ at: 7.5beats, pitch: g4, dur: 2beats }], 8beats, clip = true)\n\
         check len(notes(crossing)) == 1 && notes(crossing)[0].dur == 0.5beats && span(crossing) == 8beats\n\
         part p in a : Poly = stack([rel, crossing])\n\
         track t = p -> synth.studio() -> master\n",
    );
    assert!(ws.check_assertions.iter().all(|c| c.passed));
    let ends: Vec<ScoreTick> = ws.parts["p"]
        .score
        .events
        .iter()
        .map(|ev| match ev {
            ScoreEvent::Voicing { at, dur, .. } => ScoreTick(at.0 + dur.0),
        })
        .collect();
    assert!(ends.iter().all(|e| e.0 <= 8 * CANONICAL_PPQ), "{ends:?}");
}

// =========================================================================
// 4. `sort_by` string keys & key-preserving `group_entries`
// =========================================================================

#[test]
fn sort_by_supports_string_keys_and_rejects_mixed_key_types() {
    assert!(bool_val(
        "let xs = [{ name: \"chorus\", n: 1 }, { name: \"bridge\", n: 2 }, { name: \"chorus\", n: 3 }, { name: \"a\", n: 4 }]\n\
         let sorted = sort_by(xs, fn(x) => x.name)\n\
         let ok = map(sorted, fn(x) => x.n) == [4, 2, 1, 3]"
    ));
    // Numeric and tick keys continue to work.
    assert!(bool_val(
        "let ok = sort_by([3beats, 1beats, 2beats], fn(t) => t) == [1beats, 2beats, 3beats]"
    ));
    // Mixing string and numeric keys is a type error.
    assert_eq!(code("let bad = sort_by([\"a\", 1], fn(x) => x)"), "E0327");
    assert_eq!(code("let bad = sort_by([1, \"a\"], fn(x) => x)"), "E0327");
}

#[test]
fn group_entries_preserves_typed_keys_in_first_seen_order() {
    assert!(bool_val(
        "let xs = [\n\
           { at: 2beats, p: c4 },\n\
           { at: 0beats, p: d4 },\n\
           { at: 2beats, p: e4 }\n\
         ]\n\
         let gs = group_entries(xs, fn(x) => x.at)\n\
         let sorted = sort_by(gs, fn(g) => g.key)\n\
         let ok = len(gs) == 2 &&\n\
           gs[0].key == 2beats && len(gs[0].items) == 2 &&\n\
           gs[1].key == 0beats && len(gs[1].items) == 1 &&\n\
           sorted[0].key == 0beats && sorted[1].key == 2beats"
    ));
    // Also works as a list method and with string keys sorted by key.
    assert!(bool_val(
        "let gs = [\"pear\", \"apple\", \"plum\", \"apricot\"].group_entries(fn(w) => if w.starts_with(\"p\") { \"p\" } else { \"a\" })\n\
         let ordered = sort_by(gs, fn(g) => g.key)\n\
         let ok = ordered[0].key == \"a\" && ordered[0].items == [\"apple\", \"apricot\"] &&\n\
           ordered[1].key == \"p\" && ordered[1].items == [\"pear\", \"plum\"]"
    ));
}

// =========================================================================
// 5. Multi-line (`"""..."""`) and raw (`r#"..."#`) string literals
// =========================================================================

#[test]
fn multiline_and_raw_strings_evaluate_cleanly_in_expressions() {
    assert_eq!(
        str_val(
            "let s = \"\"\"\n\
               <group>\n\
               ampeg_release=0.35\n\
             \"\"\"\n"
        ),
        "<group>\nampeg_release=0.35"
    );
    assert_eq!(
        str_val("let s = r#\"<region> sample=\"hit\\01.wav\"\"#\n"),
        "<region> sample=\"hit\\01.wav\""
    );
}

// =========================================================================
// 6. Velocity clamping & `ScoreTick`-to-seed ergonomics
// =========================================================================

#[test]
fn velocity_clamping_helpers_avoid_e0347() {
    assert!((num_val("let v = clamp_vel(1.45)").0 - 1.0).abs() < 1e-9);
    assert!((num_val("let v = clamp_vel(-0.3)").0 - 0.0).abs() < 1e-9);
    assert!((num_val("let v = clamp_vel(130%)").0 - 1.0).abs() < 1e-9);
    assert_eq!(num_val("let v = clamp_vel(130%)").1, DimHint::Ratio);
    assert!((num_val("let v = clamp_vel(0.01, 0.05, 0.95)").0 - 0.05).abs() < 1e-9);
    assert_eq!(code("let v = clamp_vel(440Hz)"), "E0346");

    // Pattern `.vel_scale` and `.scale_vel` clamp cleanly by default, and reject overflow when `clamp = false`.
    assert!(bool_val(
        "let p = note(c4, 1beats, vel = 0.85).vel_scale(1.5)\n\
         let q = vel_scale(note(c4, 1beats, vel = 0.85), 1.5, clamp = true)\n\
         let ok = abs(notes(p)[0].velocity - 1.0) < 0.0001 && abs(notes(q)[0].velocity - 1.0) < 0.0001"
    ));
    assert_eq!(
        code("let p = note(c4, 1beats, vel = 0.85).vel_scale(1.5, clamp = false)"),
        "E0347"
    );

    // `.vel(..., clamp = true)` and `note(..., clamp = true)` clamp without E0347; default still errors.
    assert!(bool_val(
        "let p = note(c4, 1beats).vel(1.4, clamp = true)\n\
         let q = note(c4, 1beats, vel = 1.4, clamp = true)\n\
         let ok = notes(p)[0].velocity == 1.0 && notes(q)[0].velocity == 1.0"
    ));
    assert_eq!(code("let p = note(c4, 1beats).vel(1.4)"), "E0347");
    assert_eq!(code("let p = note(c4, 1beats, vel = 1.4)"), "E0347");
}

#[test]
fn ticks_and_rand_support_score_tick_seeding_directly() {
    assert_eq!(num_val("let t = ticks(0beats)"), (0.0, DimHint::None));
    assert_eq!(
        num_val("let t = ticks(1beats)"),
        (CANONICAL_PPQ as f64, DimHint::None)
    );
    assert_eq!(
        num_val("let t = ticks(0.25beats)"),
        ((CANONICAL_PPQ / 4) as f64, DimHint::None)
    );
    assert_eq!(num_val("let t = ticks(42ticks)"), (42.0, DimHint::None));
    assert_eq!(code("let t = ticks(1s)"), "E0346");

    // Passing `ScoreTick` directly to `rand` is deterministic, distinct per sub-beat onset,
    // and matches `rand(ticks(t))` identically (including fractional beat divisions).
    assert!(bool_val(
        "let r1 = rand(0.25beats)\n\
         let r2 = rand(0.5beats)\n\
         let r3 = rand(1/3beats)\n\
         let ok = r1 >= 0.0 && r1 < 1.0 &&\n\
           r1 != r2 &&\n\
           r1 == rand(ticks(0.25beats)) &&\n\
           r3 == rand(ticks(1/3beats)) &&\n\
           r3 == rand(320000ticks)"
    ));
}

#[test]
fn std_selftest_passes_all_assertions() {
    let selftest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../std/selftest.mz");
    let ws = muz_score::compile_target(&selftest).unwrap_or_else(|errs| {
        panic!("std/selftest.mz failed to compile: {errs:#?}");
    });
    assert!(
        !ws.check_assertions.is_empty(),
        "std/selftest.mz must run check assertions"
    );
    for chk in &ws.check_assertions {
        assert!(chk.passed, "std/selftest.mz assertion failed: {chk:?}");
    }
}

/// `ostinato`, `polyrhythm` and `canon` count in beats, so a motif written in 4/4 keeps its
/// spacing in a 5/4 section instead of taking that section's bars.
#[test]
fn pattern_helpers_count_beats_in_another_meter() {
    let onsets = |pattern: &str| {
        let dir = tempfile::tempdir().unwrap();
        let piece = dir.path().join("piece.mz");
        let src = format!(
            "piece helpers\nuse \"std/patterns.mz\" as pat\ntempo 120bpm\n\
             meter 4/4, d#1: 5/4\nform a:3 d:4 e:4 g:2\n\
             let four = score {{ | c5:q d5 e5 f5 | }}\n\
             part p in d : Poly = {pattern}\n\
             track t = p -> synth.studio() -> master\n"
        );
        std::fs::write(&piece, src).unwrap();
        let ws = muz_score::compile_target(&piece).unwrap_or_else(|e| panic!("{pattern}: {e:#?}"));
        assert!(ws.warnings.is_empty(), "{pattern}: {:#?}", ws.warnings);
        let events = ws.parts["p"].score.events.iter();
        let mut at: Vec<i64> = events
            .flat_map(|muz_score::ScoreEvent::Voicing { at, tones, .. }| {
                vec![at.0 / 960_000 - 12; tones.len()]
            })
            .collect();
        at.sort_unstable();
        at
    };
    let quarters: Vec<i64> = (0..20).collect();
    let mut two = quarters.repeat(2);
    two.sort_unstable();
    assert_eq!(onsets("pat.ostinato(four, 20beats)"), quarters);
    // The span may also be all of the motif.
    let whole = "pat.ostinato(seq([four, four, four, four, four]), 20beats)";
    assert_eq!(onsets(whole), quarters);
    assert_eq!(
        onsets("pat.polyrhythm([four, four.transpose(7)], 20beats)"),
        two
    );
    let five = "seq([four, four, four, four, four])";
    assert_eq!(
        onsets(&format!(
            "pat.canon({five}, delay = 0beats, interval_st = 7)"
        )),
        two
    );
}
