//! Lens tests: fader/pan/device resolution, argument insertion, guards, and the override text
//! generator (multi-bar, chordal and degree-space overrides).

use crate::lens::*;
use crate::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str, resolve_pitch};
use muz_proto::{
    ChangeMutation, ChangeRecord, ParamOverrideOp, ScoreOverrideMode, ScoreOverrideOp,
    SketchCoordinateSpace, SketchNoteAtom,
};
use muz_types::{
    BoundaryPolicy, CANONICAL_PPQ, DiagnosticSeverity, LensError, LensKind, OccurrencePath,
    ParamIdx, ScoreTick, SemanticHash, TickSpan,
};

const Q: i64 = CANONICAL_PPQ;
const BAR: i64 = CANONICAL_PPQ * 4;

fn ws(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn param(node: &str, id: &str, from: f32, to: f32) -> ParamOverrideOp {
    ParamOverrideOp {
        scope: None,
        node_path: node.into(),
        param: ParamIdx(0),
        param_id: id.into(),
        from_value: from,
        to_value: to,
    }
}

fn put(src: &str, op: &ParamOverrideOp) -> Result<String, LensEditError> {
    let w = ws(src);
    put_param_checked(src, op, Some(&w.topology), &[]).map(|r| r.updated_source)
}

const MIX: &str = "piece mix\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:w | } }\n\
part pad in a : Poly { score { | e4:w | } }\n\
track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> [amp.crunch(gain = 42%), fx.comp(thresh = -14dB)] -> band_bus @ -3dB\n\
track pad_trk = pad -> synth.studio(gain_db = -12dB, cutoff = 900Hz) -> master @ -3dB\n\
bus band_bus = [fx.comp(ratio = 2)] -> master @ -1dB\n";

#[test]
fn fader_ids_edit_the_fader_never_a_device_argument() {
    for id in ["gain_db", "gain"] {
        let out = put(MIX, &param("pad_trk", id, -3.0, -4.5)).unwrap();
        assert_eq!(
            out,
            MIX.replace("master @ -3dB\n", "master @ -4.5dB\n"),
            "{id}"
        );
        assert!(
            out.contains("gain_db = -12dB"),
            "{id}: instrument argument must be untouched"
        );
    }
}

#[test]
fn pan_is_inserted_after_the_fader_and_replaced_when_written() {
    let out = put(MIX, &param("pad_trk", "pan", 0.0, 0.25)).unwrap();
    assert!(out.contains("-> master @ -3dB, pan = 0.25\n"), "{out}");
    let out2 = put(&out, &param("pad_trk", "pan", 0.25, -0.5)).unwrap();
    assert!(out2.contains("-> master @ -3dB, pan = -0.5\n"), "{out2}");
    assert!(put(&out, &param("pad_trk", "width", 0.0, 1.0)).is_err());
}

#[test]
fn device_params_resolve_by_spec_id_and_written_alias() {
    // DeviceSpec id on the instrument path rewrites the written `cutoff`.
    let out = put(
        MIX,
        &param("lead_trk.instrument", "cutoff_hz", 1800.0, 2500.0),
    )
    .unwrap();
    assert!(out.contains("synth.studio(cutoff = 2.5kHz)"), "{out}");
    // Spec id `threshold_db` on the comp rewrites the written `thresh` spelling.
    let out = put(MIX, &param("lead_trk.comp", "threshold_db", -14.0, -12.0)).unwrap();
    assert!(out.contains("fx.comp(thresh = -12dB)"), "{out}");
    // Legacy source spelling still works through the spec alias table.
    let out = put(MIX, &param("lead_trk.amp", "gain", 0.42, 0.65)).unwrap();
    assert!(out.contains("amp.crunch(gain = 65%)"), "{out}");
}

#[test]
fn unwritten_device_params_are_inserted_as_named_arguments() {
    let out = put(MIX, &param("lead_trk.comp", "attack_ms", -1.0, 15.0));
    let LensEditError::StaleFromValue { current, .. } = out.unwrap_err() else {
        panic!("stale from value must be refused");
    };
    let out = put(MIX, &param("lead_trk.comp", "attack_ms", current, 15.0)).unwrap();
    assert!(
        out.contains("fx.comp(thresh = -14dB, attack_ms = 15ms)"),
        "{out}"
    );
    let w = ws(&out);
    let comp = w
        .topology
        .devices
        .iter()
        .find(|d| d.path == "lead_trk.comp")
        .unwrap();
    let idx = comp
        .spec
        .params
        .iter()
        .find(|p| p.id == "attack_ms")
        .unwrap()
        .index;
    let v = comp.param_values.iter().find(|(i, _)| *i == idx).unwrap().1;
    assert!((v - 15.0).abs() < 1e-4, "attack_ms compiled to {v}");
}

#[test]
fn unknown_params_and_devices_are_typed_errors() {
    assert!(matches!(
        put(MIX, &param("lead_trk.comp", "nonsense", 0.0, 1.0)),
        Err(LensEditError::ParamNotFound { .. })
    ));
    assert!(matches!(
        put(MIX, &param("lead_trk.reverb", "mix", 0.0, 1.0)),
        Err(LensEditError::DeviceNotFound { .. })
    ));
    assert!(matches!(
        put(MIX, &param("nowhere", "gain_db", 0.0, 1.0)),
        Err(LensEditError::NodeNotFound { .. })
    ));
}

#[test]
fn stale_from_values_are_refused() {
    let err = put(MIX, &param("pad_trk", "gain_db", -12.0, -4.5)).unwrap_err();
    assert!(
        matches!(err, LensEditError::StaleFromValue { current, .. } if (current + 3.0).abs() < 1e-6),
        "{err:?}"
    );
}

#[test]
fn shared_bus_needs_acknowledgement() {
    let src = MIX.replace(
        "track pad_trk = pad -> synth.studio(gain_db = -12dB, cutoff = 900Hz) -> master",
        "track pad_trk = pad -> synth.studio(gain_db = -12dB, cutoff = 900Hz) -> band_bus",
    );
    let w = ws(&src);
    let op = param("band_bus", "gain_db", -1.0, -2.0);
    let err = put_param_checked(&src, &op, Some(&w.topology), &[]).unwrap_err();
    assert!(
        matches!(&err, LensEditError::Guard(LensError::SharedOwnerConflict { bus_id, affected_parts }) if bus_id == "band_bus" && affected_parts.len() == 2),
        "{err:?}"
    );
    let ok = put_param_checked(&src, &op, Some(&w.topology), &["band_bus".into()]).unwrap();
    assert!(ok.updated_source.contains("-> master @ -2dB\n"));
    // A bus fed by one track is not shared.
    assert!(put(MIX, &param("band_bus", "gain_db", -1.0, -2.0)).is_ok());
}

#[test]
fn let_and_expression_values_are_not_replaced_wholesale() {
    let src = "let levels = { lead: -6dB } // keep\nlet drive_amt = 20%\n";
    let err = put_param_checked(src, &param("levels", "levels", 0.0, -3.0), None, &[]).unwrap_err();
    assert!(
        matches!(err, LensEditError::ParamNotLiteral { .. }),
        "{err:?}"
    );
    let err =
        put_param_checked(src, &param("drive_amt", "cutoff", 0.2, 0.35), None, &[]).unwrap_err();
    assert!(
        matches!(err, LensEditError::ParamNotFound { .. }),
        "{err:?}"
    );
    let ok =
        put_param_checked(src, &param("drive_amt", "drive_amt", 0.2, 0.35), None, &[]).unwrap();
    assert!(ok.updated_source.ends_with("let drive_amt = 35%\n"));
    let computed = MIX.replace("cutoff = 900Hz", "cutoff = 450Hz * 2");
    let err = put(
        &computed,
        &param("pad_trk.instrument", "cutoff_hz", 900.0, 1200.0),
    )
    .unwrap_err();
    assert!(
        matches!(err, LensEditError::ParamNotLiteral { .. }),
        "{err:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Score overrides
// ---------------------------------------------------------------------------------------------

const SONG: &str = "piece song\nmeter 4/4\ntempo 120bpm\nkey C major\nform verse:4\n\
harmony verse = | C | F | G | C |\n\
part lead in verse#1 : Poly {\n  score {\n    | e4:q g4:q b4:h | c5:w | d5:w | e5:w |\n  }\n}\n\
track lead_trk = lead -> synth.studio() -> master @ -3dB\n";

fn note(at: i64, dur: i64, coordinate: i16, octave: i8) -> SketchNoteAtom {
    SketchNoteAtom {
        at: ScoreTick(at),
        dur: ScoreTick(dur),
        coordinate,
        accidental_semitones: 0,
        octave,
        velocity: 0.8,
        origin_hash: None,
    }
}

fn op(
    bars: (i64, i64),
    space: SketchCoordinateSpace,
    notes: Vec<SketchNoteAtom>,
) -> ScoreOverrideOp {
    ScoreOverrideOp {
        part_id: "lead".into(),
        occurrence: OccurrencePath(vec!["verse#1".into()]),
        span: TickSpan {
            start: ScoreTick(bars.0 * BAR),
            end: ScoreTick(bars.1 * BAR),
        },
        space,
        mode: ScoreOverrideMode::QuantizedScore,
        boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
        notes,
        asset_rel_path: None,
    }
}

/// Apply `op`, recompile, and return the `(at, dur, midi)` the part now plays in the window,
/// asserting the result compiles without bar-length warnings.
fn applied_notes(src: &str, op: &ScoreOverrideOp) -> (String, Vec<(i64, i64, i32)>) {
    let w = ws(src);
    let out = put_score_checked(src, op, &w).unwrap_or_else(|e| panic!("{e}"));
    let w2 = ws(&out.updated_source);
    let bar_warnings: Vec<_> = w2
        .warnings
        .iter()
        .filter(|d| d.code == "W0301" && d.severity == DiagnosticSeverity::Warning)
        .collect();
    assert!(
        bar_warnings.is_empty(),
        "{bar_warnings:#?}\n{}",
        out.updated_source
    );
    let part = &w2.parts["lead"].score;
    let mut notes = Vec::new();
    for ev in &part.events {
        let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
        if *at < op.span.start || *at >= op.span.end {
            continue;
        }
        for t in tones {
            let midi = resolve_pitch(&t.pitch, "lead", *at, &w2.topology.spine).unwrap();
            notes.push((at.0, dur.0, midi as i32, t.tie_from.is_some()));
        }
    }
    // Merge tied continuations back into one note so the result compares with the sketch.
    notes.sort_by_key(|n| (n.0, n.2));
    let mut merged: Vec<(i64, i64, i32)> = Vec::new();
    for (at, dur, midi, tied) in notes {
        if tied && let Some(prev) = merged.iter_mut().find(|p| p.2 == midi && p.0 + p.1 == at) {
            prev.1 += dur;
            continue;
        }
        merged.push((at, dur, midi));
    }
    merged.sort();
    (out.updated_source, merged)
}

#[test]
fn multi_bar_override_writes_one_bar_per_barline_and_ties_across() {
    let o = op(
        (1, 3),
        SketchCoordinateSpace::Chromatic,
        vec![note(BAR, Q, 60, 4), note(BAR + 3 * Q, 2 * Q, 62, 4)],
    );
    let text = render_score_override(&o, &ws(SONG).topology.spine).unwrap();
    assert_eq!(
        text,
        "override verse#1 / lead [bars 2..4, incoming = clip] {\n  score {\n    | c4:q r:h d4~:q |\n    | d4:q r:h. |\n  }\n}\n"
    );
    let (_, got) = applied_notes(SONG, &o);
    assert_eq!(got, vec![(BAR, Q, 60), (BAR + 3 * Q, 2 * Q, 62)]);
}

#[test]
fn simultaneous_notes_become_one_chord() {
    let o = op(
        (1, 2),
        SketchCoordinateSpace::Chromatic,
        vec![
            note(BAR, 2 * Q, 64, 4),
            note(BAR, 2 * Q, 60, 4),
            note(BAR, 2 * Q, 67, 4),
        ],
    );
    let text = render_score_override(&o, &ws(SONG).topology.spine).unwrap();
    assert!(text.contains("| [c4 e4 g4]:h r:h |"), "{text}");
    let (_, got) = applied_notes(SONG, &o);
    assert_eq!(
        got,
        vec![(BAR, 2 * Q, 60), (BAR, 2 * Q, 64), (BAR, 2 * Q, 67)]
    );
}

#[test]
fn chords_crossing_a_barline_tie_every_tone() {
    let o = op(
        (1, 3),
        SketchCoordinateSpace::Chromatic,
        vec![
            note(BAR + 2 * Q, 4 * Q, 60, 4),
            note(BAR + 2 * Q, 4 * Q, 64, 4),
        ],
    );
    let (text, got) = applied_notes(SONG, &o);
    assert!(
        text.contains("| r:h [c4~ e4~]:h |\n    | [c4 e4]:h r:h |"),
        "{text}"
    );
    assert_eq!(
        got,
        vec![(BAR + 2 * Q, 4 * Q, 60), (BAR + 2 * Q, 4 * Q, 64)]
    );
}

#[test]
fn velocities_are_written_where_they_change() {
    let mut loud = note(BAR, Q, 60, 4);
    loud.velocity = 1.0;
    let o = op(
        (1, 2),
        SketchCoordinateSpace::Chromatic,
        vec![
            loud,
            note(BAR + Q, Q, 62, 4),
            note(BAR + 2 * Q, 2 * Q, 64, 4),
        ],
    );
    let text = render_score_override(&o, &ws(SONG).topology.spine).unwrap();
    assert!(
        text.contains("| c4:q@vel(100%) d4:q@vel(80%) e4:h |"),
        "{text}"
    );
}

#[test]
fn scale_degree_overrides_keep_their_octave() {
    // Bar 3 sits on G: `^n` counts from the chord root, so scale degrees 2 (d) and 6 (a) of
    // the key are written as pitches, at the octave the sketch gave.
    let o = op(
        (2, 3),
        SketchCoordinateSpace::ScaleDegree,
        vec![
            note(2 * BAR, 2 * Q, 1, 3),
            note(2 * BAR + 2 * Q, 2 * Q, 5, 5),
        ],
    );
    let text = render_score_override(&o, &ws(SONG).topology.spine).unwrap();
    assert!(text.contains("| d3:h a5:h |"), "{text}");
    let (_, got) = applied_notes(SONG, &o);
    assert_eq!(
        got,
        vec![(2 * BAR, 2 * Q, 50), (2 * BAR + 2 * Q, 2 * Q, 81)]
    );
}

#[test]
fn scale_degrees_the_compiler_would_read_as_chord_tones_are_written_as_pitches() {
    // Scale degree 3 (e) over G: `^3` would mean the chord's third (b), so write e3 and eb6.
    let mut flat = note(2 * BAR + 2 * Q, 2 * Q, 2, 6);
    flat.accidental_semitones = -1;
    let o = op(
        (2, 3),
        SketchCoordinateSpace::ScaleDegree,
        vec![note(2 * BAR, 2 * Q, 2, 3), flat],
    );
    let (text, got) = applied_notes(SONG, &o);
    assert!(text.contains("| e3:h eb6:h |"), "{text}");
    assert_eq!(
        got,
        vec![(2 * BAR, 2 * Q, 52), (2 * BAR + 2 * Q, 2 * Q, 87)]
    );
}

#[test]
fn chord_degree_overrides_resolve_against_the_active_chord() {
    // Bar 2 sits on F: chord tones f a c, written as ^1 ^3 ^5 with explicit octaves (the
    // octave is the root's octave and higher steps stack above it, so c5 is ^5_4 over F).
    let o = op(
        (1, 2),
        SketchCoordinateSpace::ChordDegree,
        vec![
            note(BAR, Q, 0, 3),
            note(BAR + Q, Q, 1, 4),
            note(BAR + 2 * Q, 2 * Q, 2, 5),
        ],
    );
    let (text, got) = applied_notes(SONG, &o);
    assert!(text.contains("| ^1_3:q ^3_4:q ^5_4:h |"), "{text}");
    assert_eq!(
        got,
        vec![(BAR, Q, 53), (BAR + Q, Q, 69), (BAR + 2 * Q, 2 * Q, 72)]
    );
}

#[test]
fn unrepresentable_sketches_are_errors_not_plausible_text() {
    let spine = ws(SONG).topology.spine.clone();
    let overlap = op(
        (1, 2),
        SketchCoordinateSpace::Chromatic,
        vec![note(BAR, 2 * Q, 60, 4), note(BAR, Q, 64, 4)],
    );
    assert!(matches!(
        render_score_override(&overlap, &spine),
        Err(LensEditError::OverlappingNotes { .. })
    ));
    let mut unaligned = op((1, 2), SketchCoordinateSpace::Chromatic, vec![]);
    unaligned.span.start = ScoreTick(BAR + Q);
    assert!(matches!(
        render_score_override(&unaligned, &spine),
        Err(LensEditError::SpanNotBarAligned { .. })
    ));
    let outside = op(
        (1, 2),
        SketchCoordinateSpace::Chromatic,
        vec![note(2 * BAR, Q, 60, 4)],
    );
    assert!(matches!(
        render_score_override(&outside, &spine),
        Err(LensEditError::NoteOutsideSpan { .. })
    ));
    let mut take = op((1, 2), SketchCoordinateSpace::Chromatic, vec![]);
    take.mode = ScoreOverrideMode::AssetMidiTake;
    take.asset_rel_path = Some("takes/x.mid".into());
    assert!(matches!(
        render_score_override(&take, &spine),
        Err(LensEditError::AssetTakeUnsupported { .. })
    ));
    let w = ws(SONG);
    assert!(put_score_checked(SONG, &take, &w).is_err());
}

#[test]
fn empty_override_writes_a_full_bar_rest_in_the_meter() {
    let src = SONG.replace("meter 4/4", "meter 3/4").replace(
        "| e4:q g4:q b4:h | c5:w | d5:w | e5:w |",
        "| e4:q g4:q b4:q | c5:h. | d5:h. | e5:h. |",
    );
    let three = CANONICAL_PPQ * 3;
    let mut o = op((0, 1), SketchCoordinateSpace::Chromatic, vec![]);
    o.span = TickSpan {
        start: ScoreTick(three),
        end: ScoreTick(3 * three),
    };
    let (text, got) = applied_notes(&src, &o);
    assert!(text.contains("| r:h. |\n    | r:h. |"), "{text}");
    assert!(got.is_empty());
}

#[test]
fn crossing_sustain_policy_is_checked_against_the_compiled_part() {
    // b4:h in bar 1 ends on the barline; lengthen it so it sustains into bar 2.
    let src = SONG.replace(
        "| e4:q g4:q b4:h | c5:w |",
        "| e4:q g4:q b4:w | c5:q r:h. |",
    );
    let w = ws(&src);
    let mut o = op(
        (1, 2),
        SketchCoordinateSpace::Chromatic,
        vec![note(BAR + Q, Q, 60, 4)],
    );
    o.boundary_policy = BoundaryPolicy::ForbidCrossingSustains;
    assert_eq!(
        put_score_checked(&src, &o, &w).unwrap_err(),
        LensEditError::Guard(LensError::CrossingSustainAmbiguity { count: 1 })
    );
    o.boundary_policy = BoundaryPolicy::ClipIncomingSustainsAtStart;
    assert!(put_score_checked(&src, &o, &w).is_ok());
}

#[test]
fn opaque_precondition_compares_current_semantic_hashes() {
    let w = ws(SONG);
    let ev = w.parts["lead"]
        .score
        .events
        .iter()
        .find(|e| {
            let ScoreEvent::Voicing { at, .. } = e;
            at.0 == BAR
        })
        .unwrap();
    let mut n = note(BAR, BAR, 72, 5);
    n.origin_hash = Some(ev.semantic_hash());
    let mut o = op((1, 2), SketchCoordinateSpace::Chromatic, vec![n.clone()]);
    let res = put_score_checked(SONG, &o, &w).unwrap();
    assert_eq!(res.grade, LensKind::Opaque);
    assert!(res.needs_generalize);
    assert!(!res.updated_source.contains("@opaque-precondition"));
    n.origin_hash = Some(SemanticHash(0x1234_5678_9abc_def0));
    o.notes = vec![n];
    assert!(matches!(
        put_score_checked(SONG, &o, &w),
        Err(LensEditError::OpaquePreconditionFailed { .. })
    ));
}

#[test]
fn workspace_apply_rolls_back_when_the_result_does_not_compile() {
    let src = "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly { score { | c4:w | } }\n\
track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> [amp.crunch(gain = 42%)] -> master @ -3dB\n";
    let mut w = ws(src);
    let change = ChangeRecord::new(
        "01J00000000000000000000001",
        0,
        "x",
        "s",
        vec![
            ChangeMutation::Param(param("lead_trk.amp", "gain", 0.42, 0.65)),
            ChangeMutation::Score(ScoreOverrideOp {
                occurrence: OccurrencePath(vec!["a#1".into()]),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(BAR),
                },
                ..op(
                    (0, 1),
                    SketchCoordinateSpace::Chromatic,
                    vec![note(0, 2 * Q, 67, 4)],
                )
            }),
        ],
    );
    let results = apply_change_to_workspace_checked(&mut w, &change).unwrap();
    assert_eq!(results.len(), 2);
    let text = &w.source.files[&w.source.target_path];
    assert!(
        text.contains("gain = 65%")
            && text.contains("override a#1 / lead [bars 1..2, incoming = clip]")
    );
    let before = w.source.files.clone();
    let bad = ChangeRecord::new(
        "01J00000000000000000000002",
        0,
        "x",
        "s",
        vec![ChangeMutation::Param(param("nowhere", "gain_db", 0.0, 1.0))],
    );
    assert!(apply_change_to_workspace_checked(&mut w, &bad).is_err());
    assert_eq!(w.source.files, before);
    let _ = PitchSpec::Midi(0.0);
}
