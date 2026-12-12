#![allow(non_snake_case)]
//! DESIGN 24: an override's boundary policy is written on the override.
//! `incoming = ring` (the default) lets notes held into its window sound on;
//! `incoming = clip` stops them at its start. The lens writes the policy it
//! was asked for.

use muz_proto::{ScoreOverrideMode, ScoreOverrideOp, SketchCoordinateSpace, SketchNoteAtom};
use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str, put_score_checked};
use muz_types::{BoundaryPolicy, CANONICAL_PPQ, OccurrencePath, ScoreTick, TickSpan};

const BEAT: i64 = CANONICAL_PPQ;

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile_source_str("probe.mz", src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

/// (onset, duration) in beats and gate of every voicing of a part.
fn notes(ws: &CompiledWorkspace, part: &str) -> Vec<(i64, i64, f32)> {
    ws.parts[part]
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, dur, gate, .. }| (at.0 / BEAT, dur.0 / BEAT, *gate))
        .collect()
}

const HEAD: &str = "piece p\nmeter 4/4\nform a:3\npart p in a { score { | c4:8 | r:w | } }\n";

#[test]
fn incoming_notes_ring_on_by_default() {
    for attr in ["", ", incoming = ring"] {
        let src =
            format!("{HEAD}override a / p [bars 2..3{attr}] {{ score {{ | r:h g4:h | }} }}\n");
        let ws = ok(&src);
        // c4 is struck in bar 1 and held through bar 2, as in the full piece.
        assert_eq!(notes(&ws, "p"), vec![(0, 8, 0.92), (6, 2, 0.92)], "{attr}");
    }
}

#[test]
fn incoming_equals_clip_stops_them_at_the_start_of_the_window() {
    let src = format!(
        "{HEAD}override a / p [bars 2..3, incoming = clip] {{ score {{ | r:h g4:h | }} }}\n\
         check p.notes[0].dur == 4beats\n"
    );
    let ws = ok(&src);
    let p = notes(&ws, "p");
    assert_eq!((p[0].0, p[0].1), (0, 4));
    // The held note's sounding part does not grow: it ends at the barline.
    assert!(p[0].2 <= 1.0);
    assert_eq!(p[1], (6, 2, 0.92));
    assert!(ws.check_assertions.iter().all(|c| c.passed));
}

#[test]
fn a_clip_also_stops_a_let_ring_tie_and_works_without_bars() {
    let src = "piece p\nmeter 4/4\nform a:2 b:1\n\
               part p in a { score { | c4:w | e4~:w | } }\n\
               part p in b { score { | r:w | } }\n";
    let ring = ok(&format!(
        "{src}override b / p {{ score {{ | r:h g4:h | }} }}\n"
    ));
    // Rung on over the rest until the override's first note.
    assert_eq!(notes(&ring, "p")[1], (4, 6, 1.0));
    let clip = ok(&format!(
        "{src}override b / p [incoming = clip] {{ score {{ | r:h g4:h | }} }}\n"
    ));
    assert_eq!(notes(&clip, "p")[1], (4, 4, 1.0));
}

#[test]
fn the_lens_writes_the_policy_it_was_asked_for() {
    let src = format!("{HEAD}track t = p -> synth.studio() -> master\n");
    let ws = ok(&src);
    let op = |policy| ScoreOverrideOp {
        part_id: "p".into(),
        occurrence: OccurrencePath(vec!["a#1".into()]),
        span: TickSpan {
            start: ScoreTick(4 * BEAT),
            end: ScoreTick(8 * BEAT),
        },
        space: SketchCoordinateSpace::Chromatic,
        mode: ScoreOverrideMode::QuantizedScore,
        boundary_policy: policy,
        notes: vec![SketchNoteAtom {
            at: ScoreTick(6 * BEAT),
            dur: ScoreTick(2 * BEAT),
            coordinate: 67,
            accidental_semitones: 0,
            octave: 4,
            velocity: 0.8,
            origin_hash: None,
        }],
        asset_rel_path: None,
    };
    let put = put_score_checked(&src, &op(BoundaryPolicy::ClipIncomingSustainsAtStart), &ws)
        .expect("the clip policy accepts a held note");
    assert!(
        put.updated_source
            .contains("override a#1 / p [bars 2..3, incoming = clip] {"),
        "{}",
        put.updated_source
    );
    // What the lens wrote compiles to what it was asked for: the held note stops.
    let ws2 = ok(&put.updated_source);
    assert_eq!(notes(&ws2, "p")[0].1, 4);
    // Forbid refuses the edit while a note crosses into the window.
    assert!(put_score_checked(&src, &op(BoundaryPolicy::ForbidCrossingSustains), &ws).is_err());
}
