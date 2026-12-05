//! Verification probes for the lens: variations of the apply-path defects that the first
//! round of lens tests did not cover.

use crate::lens::*;
use crate::{CompiledWorkspace, ScoreEvent, compile_source_str, resolve_pitch};
use muz_proto::{
    ParamOverrideOp, ScoreOverrideMode, ScoreOverrideOp, SketchCoordinateSpace, SketchNoteAtom,
};
use muz_types::{BoundaryPolicy, CANONICAL_PPQ, OccurrencePath, ParamIdx, ScoreTick, TickSpan};

const Q: i64 = CANONICAL_PPQ;
const BAR: i64 = CANONICAL_PPQ * 4;

fn ws(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}\n{src}"))
}

fn param(node: &str, id: &str, from: f32, to: f32) -> ParamOverrideOp {
    ParamOverrideOp {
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

fn compiled_param(src: &str, path: &str, id: &str) -> f32 {
    let w = ws(src);
    let dev = w
        .topology
        .devices
        .iter()
        .find(|d| d.path == path)
        .unwrap_or_else(|| panic!("no device {path}"));
    let p = dev.spec.params.iter().find(|p| p.id == id).unwrap();
    dev.param_values
        .iter()
        .find(|(i, _)| *i == p.index)
        .map_or(p.default_value, |(_, v)| *v)
}

const HEAD: &str = "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:w | } }\n";

#[test]
fn bus_fader_is_inserted_after_a_bracketed_insert_list() {
    let src = format!(
        "{HEAD}track lead_trk = lead -> synth.studio() -> fx_bus @ -3dB\n\
bus fx_bus = [fx.comp(ratio = 2)]\n"
    );
    let out = put(&src, &param("fx_bus", "gain_db", 0.0, -2.0)).unwrap();
    assert!(
        out.contains("bus fx_bus = [fx.comp(ratio = 2)] @ -2dB\n"),
        "{out}"
    );
    ws(&out);
    let out = put(&src, &param("fx_bus", "pan", 0.0, 0.5)).unwrap();
    assert!(
        out.contains("bus fx_bus = [fx.comp(ratio = 2)], pan = 0.5\n"),
        "{out}"
    );
    ws(&out);
}

#[test]
fn positional_device_arguments_are_rewritten_not_duplicated() {
    let src =
        format!("{HEAD}track lead_trk = lead -> synth.studio() -> [hp(40Hz)] -> master @ -3dB\n");
    let path = ws(&src)
        .topology
        .devices
        .iter()
        .find(|d| {
            d.path.starts_with("lead_trk.")
                && d.spec.params.iter().any(|p| p.id == "cutoff_hz")
                && d.path != "lead_trk.instrument"
        })
        .map(|d| d.path.clone())
        .expect("hp device");
    let out = put(&src, &param(&path, "cutoff_hz", 40.0, 55.0)).unwrap();
    assert!(out.contains("[hp(55Hz)]"), "{out}");
    assert!((compiled_param(&out, &path, "cutoff_hz") - 55.0).abs() < 1e-3);
}

#[test]
fn record_form_device_parameters_are_rewritten_and_inserted() {
    let src = format!(
        "{HEAD}track lead_trk = lead -> synth.studio() -> [fx(\"fx.comp\", {{ ratio: 3 }})] -> master @ -3dB\n"
    );
    let w = ws(&src);
    let path = w
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == "fx.comp")
        .map(|d| d.path.clone())
        .unwrap();
    let out = put(&src, &param(&path, "ratio", 3.0, 4.0)).unwrap();
    assert!(out.contains("{ ratio: 4 }"), "{out}");
    let current = compiled_param(&src, &path, "attack_ms");
    let out = put(&src, &param(&path, "attack_ms", current, 12.0)).unwrap();
    assert!(out.contains("{ ratio: 3, attack_ms: 12ms }"), "{out}");
    assert!((compiled_param(&out, &path, "attack_ms") - 12.0).abs() < 1e-3);
}

fn note(at: i64, dur: i64, midi: i16, velocity: f32) -> SketchNoteAtom {
    SketchNoteAtom {
        at: ScoreTick(at),
        dur: ScoreTick(dur),
        coordinate: midi,
        accidental_semitones: 0,
        octave: 4,
        velocity,
        origin_hash: None,
    }
}

const SONG: &str = "piece song\nmeter 4/4\ntempo 120bpm\nkey C major\nform verse:4\n\
harmony verse = | C | F | G | C |\n\
part lead in verse#1 : Poly {\n  score {\n    | e4:q g4:q b4:h | c5:w | d5:w | e5:w |\n  }\n}\n\
track lead_trk = lead -> synth.studio() -> master @ -3dB\n";

fn op(bars: (i64, i64), notes: Vec<SketchNoteAtom>) -> ScoreOverrideOp {
    ScoreOverrideOp {
        part_id: "lead".into(),
        occurrence: OccurrencePath(vec!["verse#1".into()]),
        span: TickSpan {
            start: ScoreTick(bars.0 * BAR),
            end: ScoreTick(bars.1 * BAR),
        },
        space: SketchCoordinateSpace::Chromatic,
        mode: ScoreOverrideMode::QuantizedScore,
        boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
        notes,
        asset_rel_path: None,
    }
}

/// `(at, dur, midi, velocity%)` of what the part plays in the window after apply, with tied
/// continuations merged.
fn played(src: &str, o: &ScoreOverrideOp) -> (String, Vec<(i64, i64, i32, i64)>) {
    let w = ws(src);
    let out = put_score_checked(src, o, &w).unwrap_or_else(|e| panic!("{e}"));
    let w2 = ws(&out.updated_source);
    assert!(
        !w2.warnings.iter().any(|d| d.code == "W0301"),
        "{:#?}\n{}",
        w2.warnings,
        out.updated_source
    );
    let mut raw = Vec::new();
    for ev in &w2.parts["lead"].events {
        let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
        if *at < o.span.start || *at >= o.span.end {
            continue;
        }
        for t in tones {
            let midi = resolve_pitch(&t.pitch, "lead", *at, &w2.topology.spine).unwrap() as i32;
            let vel = (f64::from(t.velocity) * 100.0).round() as i64;
            raw.push((at.0, dur.0, midi, vel, t.tie_from.is_some()));
        }
    }
    raw.sort_by_key(|n| (n.0, n.2));
    let mut merged: Vec<(i64, i64, i32, i64)> = Vec::new();
    for (at, dur, midi, vel, tied) in raw {
        if tied && let Some(p) = merged.iter_mut().find(|p| p.2 == midi && p.0 + p.1 == at) {
            p.1 += dur;
            continue;
        }
        merged.push((at, dur, midi, vel));
    }
    merged.sort();
    (out.updated_source, merged)
}

#[test]
fn odd_lengths_triplets_and_velocities_round_trip() {
    let t = Q / 3;
    let notes = vec![
        note(BAR, Q / 2, 60, 0.8),
        // 2.5-beat gap, then a triplet quarter group.
        note(BAR + 3 * Q, t, 62, 0.55),
        note(BAR + 3 * Q + t, t, 64, 0.55),
        note(BAR + 3 * Q + 2 * t, t, 65, 0.9),
        // A loud note tied across the barline, then a soft one.
        note(2 * BAR, 5 * Q / 4, 67, 1.0),
        note(2 * BAR + 2 * Q, 2 * Q + Q / 2, 69, 0.3),
    ];
    let o = op((1, 4), notes.clone());
    let (text, got) = played(SONG, &o);
    let want: Vec<(i64, i64, i32, i64)> = notes
        .iter()
        .map(|n| {
            (
                n.at.0,
                n.dur.0,
                i32::from(n.coordinate),
                (f64::from(n.velocity) * 100.0).round() as i64,
            )
        })
        .collect();
    assert_eq!(got, want, "{text}");
}

#[test]
fn a_part_whose_running_velocity_changed_before_the_window_still_hears_written_velocities() {
    // The override's first note has the default velocity; it must not inherit a loud velocity
    // from the replaced bars or earlier material.
    let src = SONG.replace("| e4:q g4:q b4:h |", "| e4:q@vel(100%) g4:q b4:h |");
    let o = op((1, 2), vec![note(BAR, BAR, 60, 0.8)]);
    let (text, got) = played(&src, &o);
    assert_eq!(got, vec![(BAR, BAR, 60, 80)], "{text}");
}

#[test]
fn probe_hash_contexts() {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/polyrhythm_etude");
    let whole = crate::compile_target(&dir).unwrap();
    let alone = crate::compile_target(&dir.join("lead.mz")).unwrap();
    let a: Vec<u64> = whole.parts["melody"].events.iter().map(|e| e.semantic_hash().0).collect();
    let b: Vec<u64> = alone.parts["melody"].events.iter().map(|e| e.semantic_hash().0).collect();
    let same = a.iter().filter(|h| b.contains(h)).count();
    panic!("whole {} alone {} shared {}", a.len(), b.len(), same);
}
