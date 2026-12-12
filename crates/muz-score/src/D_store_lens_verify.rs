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
    for ev in &w2.parts["lead"].score.events {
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
fn computed_faders_and_pans_are_checked_against_their_compiled_value() {
    // A level naming a literal is edited at that literal (DESIGN 40), but only when the record
    // was staged from the value it compiles to.
    let base = format!("{HEAD}let lvl = -3dB\nlet p = 0.25\n");
    let cases = [
        (
            "track lead_trk = lead -> synth.studio() -> master @ lvl\n",
            param("lead_trk", "gain_db", -3.0, -4.0),
            "let lvl = -4dB\n",
        ),
        (
            "track lead_trk = lead -> synth.studio() -> master @ -3dB, pan = p\n",
            param("lead_trk", "pan", 0.25, 0.5),
            "let p = 0.5\n",
        ),
        (
            "track lead_trk = lead -> synth.studio() -> fx_bus @ -3dB\nbus fx_bus = -> master @ lvl\n",
            param("fx_bus", "gain_db", -3.0, -4.0),
            "let lvl = -4dB\n",
        ),
    ];
    for (tail, op, want) in cases {
        let src = format!("{base}{tail}");
        let out = put(&src, &op).unwrap_or_else(|e| panic!("{tail}: {e}"));
        assert!(out.contains(want) && out.contains(tail), "{tail}: {out}");
        verify_param_written(&ws(&out), &out, &op).unwrap();
        let stale = ParamOverrideOp {
            from_value: op.from_value + 1.0,
            ..op.clone()
        };
        assert!(
            matches!(put(&src, &stale), Err(LensEditError::StaleFromValue { .. })),
            "{tail}"
        );
    }
    // Literal faders and pans keep their own unit.
    let src = format!("{base}track lead_trk = lead -> synth.studio() -> master @ -3\n");
    let out = put(&src, &param("lead_trk", "gain_db", -3.0, -4.5)).unwrap();
    assert!(out.contains("-> master @ -4.5\n"), "{out}");
    let src =
        format!("{base}track lead_trk = lead -> synth.studio() -> master @ -3dB, pan = 25%\n");
    let out = put(&src, &param("lead_trk", "pan", 0.25, -0.5)).unwrap();
    assert!(out.contains("pan = -50%\n"), "{out}");
}

#[test]
fn written_values_compile_to_exactly_the_requested_value() {
    let src = format!(
        "{HEAD}track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> [fx.comp(attack = 10ms)] -> master @ -3dB\n"
    );
    let comp_attack = compiled_param(&src, "lead_trk.comp", "attack_ms");
    for (path, id, from, to) in [
        ("lead_trk.instrument", "cutoff_hz", 1800.0, 2512.3456_f32),
        ("lead_trk.instrument", "cutoff_hz", 1800.0, 20.000_123),
        ("lead_trk.instrument", "cutoff_hz", 1800.0, 19_999.998),
        ("lead_trk.comp", "attack_ms", comp_attack, 0.37),
    ] {
        let out = put(&src, &param(path, id, from, to)).unwrap();
        let got = compiled_param(&out, path, id);
        assert!(
            (got - to).abs() <= to.abs() * 1e-6,
            "{path} {id}: wrote {out} -> {got}, wanted {to}"
        );
        let w = ws(&out);
        verify_param_written(&w, &out, &param(path, id, from, to)).unwrap();
    }
    for to in [-4.123456_f32, -0.000_5] {
        let out = put(&src, &param("lead_trk", "gain_db", -3.0, to)).unwrap();
        verify_param_written(&ws(&out), &out, &param("lead_trk", "gain_db", -3.0, to)).unwrap();
    }
}

#[test]
fn a_literal_that_does_not_read_as_the_compiled_value_is_not_rewritten() {
    // Stand-in for an evaluator conversion the lens does not mirror: the compiled value (from
    // `compiled`) is not what the written literal reads as.
    let compiled =
        format!("{HEAD}track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> master @ -3dB\n");
    let written = compiled.replace("1.8kHz", "900Hz");
    let topo = ws(&compiled).topology;
    let op = param("lead_trk.instrument", "cutoff_hz", 1800.0, 2000.0);
    let err = put_param_checked(&written, &op, Some(&topo), &[]).unwrap_err();
    let LensEditError::ParamNotInvertible { span, .. } = err else {
        panic!("{err:?}");
    };
    assert_eq!(&written[span.start as usize..span.end as usize], "900Hz");
    // Read back: text that compiles to something other than the requested value is reported
    // with the value it compiles to.
    let after = compiled.replace("1.8kHz", "2kHz");
    let err = verify_param_written(&ws(&compiled), &after, &op).unwrap_err();
    assert!(
        matches!(err, LensEditError::WrittenValueMismatch { expected, found, .. } if expected == 2000.0 && (found - 1800.0).abs() < 1e-3),
        "{err:?}"
    );
}

#[test]
fn a_device_path_from_the_topology_wins_over_a_matching_callee_spelling() {
    let src = format!(
        "{HEAD}track lead_trk = lead -> synth.studio() -> [fx.comp(ratio = 2), fx.comp(id = \"glue\", ratio = 3)] -> master @ -3dB\n"
    );
    let out = put(&src, &param("lead_trk.comp", "ratio", 2.0, 4.0)).unwrap();
    assert!(
        out.contains("[fx.comp(ratio = 4), fx.comp(id = \"glue\", ratio = 3)]"),
        "{out}"
    );
    let out = put(&src, &param("lead_trk.glue", "ratio", 3.0, 5.0)).unwrap();
    assert!(
        out.contains("[fx.comp(ratio = 2), fx.comp(id = \"glue\", ratio = 5)]"),
        "{out}"
    );
    // Two devices compiled under one path cannot be told apart.
    let twins = src.replace("fx.comp(id = \"glue\", ratio = 3)", "fx.comp(ratio = 3)");
    assert!(matches!(
        put(&twins, &param("lead_trk.comp", "ratio", 2.0, 4.0)),
        Err(LensEditError::DeviceAmbiguous { .. })
    ));
}

fn crossing(src: &str, bars: (i64, i64)) -> Result<LensPutResult, LensEditError> {
    let w = ws(src);
    let mut o = op(bars, vec![note(bars.0 * BAR, BAR, 60, 0.8)]);
    o.boundary_policy = BoundaryPolicy::ForbidCrossingSustains;
    put_score_checked(src, &o, &w)
}

#[test]
fn tied_and_outgoing_sustains_count_as_crossing_the_edited_bars() {
    let guard = |count| {
        Err::<LensPutResult, _>(LensEditError::Guard(
            muz_types::LensError::CrossingSustainAmbiguity { count },
        ))
    };
    // A note tied across the barline into the window (the compiler splits it into two events).
    let tied_in = SONG.replace("| e4:q g4:q b4:h | c5:w |", "| e4:q g4:q b4~:h | b4:w |");
    assert_eq!(crossing(&tied_in, (1, 2)), guard(1));
    // A two-chord tie into the window counts both tones.
    let chord_in = SONG.replace(
        "| e4:q g4:q b4:h | c5:w |",
        "| e4:q g4:q [b4~ d5~]:h | [b4 d5]:w |",
    );
    assert_eq!(crossing(&chord_in, (1, 2)), guard(2));
    // A note starting in the window that sustains, or is tied, past its end.
    let long_out = SONG.replace(
        "| e4:q g4:q b4:h | c5:w |",
        "| e4:q g4:q b4:w | c5:q r:h. |",
    );
    assert_eq!(crossing(&long_out, (0, 1)), guard(1));
    let tied_out = SONG.replace("| e4:q g4:q b4:h | c5:w |", "| e4:q g4:q b4~:h | b4:w |");
    assert_eq!(crossing(&tied_out, (0, 1)), guard(1));
    // Notes that end on the barlines do not cross.
    assert!(crossing(SONG, (1, 2)).is_ok());
    assert!(crossing(SONG, (0, 1)).is_ok());
}

#[test]
fn bound_parameter_origins_retain_wrappers_and_keep_no_op_source_bytes() {
    for (bindings, insert, from, to, before, after) in [
        (
            "let shift_opts = { cents: 20c }\n",
            "fx(\"fx.pitch_shift\", shift_opts).id(\"tune\")",
            20.0,
            30.0,
            "20c",
            "30c",
        ),
        (
            "",
            "fx.pitch_shift().id(\"tune\")",
            0.0,
            30.0,
            "pitch_shift()",
            "pitch_shift(cents = 30c)",
        ),
        (
            "",
            "fx.pitch_shift(cents = 20.00c).id(\"tune\")",
            20.0,
            30.0,
            "20.00c",
            "30c",
        ),
        (
            "",
            "fx.pitch_shift().with(cents = 20c).id(\"tune\")",
            20.0,
            30.0,
            "20c",
            "30c",
        ),
        (
            "let shift = fx.pitch_shift(cents = 20c)\n",
            "shift.id(\"tune\")",
            20.0,
            30.0,
            "20c",
            "30c",
        ),
        (
            "let tune_values = { interval: 0.2st }\n",
            "fx.pitch_shift(cents = tune_values.interval).id(\"tune\")",
            20.0,
            30.0,
            "0.2st",
            "0.3st",
        ),
    ] {
        let src = format!(
            "{HEAD}{bindings}track lead_trk = lead -> synth.studio() -> [{insert}] -> master\n"
        );
        let w = ws(&src);
        let device = w
            .topology
            .devices
            .iter()
            .find(|d| d.path == "lead_trk.tune")
            .unwrap();
        let origin = &w.device_origins[&device.node_id];
        assert_eq!(
            origin.controls[&ParamIdx(1)].domain.storage,
            muz_types::ParamUnit::Cents
        );
        assert!(!origin.adapters.is_empty());
        let apply = |target| {
            apply_mutation_checked(
                &w,
                &src,
                &ChangeMutation::Param(param("lead_trk.tune", "cents", from, target)),
                &[],
            )
            .unwrap()
            .updated_source
        };
        assert_eq!(apply(from), src);
        let out = apply(to);
        assert_eq!(out, src.replace(before, after));
        assert_eq!(compiled_param(&out, "lead_trk.tune", "cents"), to);
    }
}

#[test]
fn duration_ratio_and_level_inputs_preserve_their_chosen_units() {
    for (call, id, from, to, before, after) in [
        (
            "comp(attack = 0.02s)",
            "attack_ms",
            20.,
            30.,
            "0.02s",
            "0.03s",
        ),
        ("comp(attack = 20ms)", "attack_ms", 20., 30., "20ms", "30ms"),
        (
            "fx.delay(time = 0.5beats)",
            "time_s",
            0.25,
            0.375,
            "0.5beats",
            "0.75beats",
        ),
        ("fx.delay(mix = 50%)", "mix", 0.5, 0.25, "50%", "25%"),
    ] {
        let src = format!(
            "{HEAD}track lead_trk = lead -> synth.studio() -> [{call}.id(\"source\")] -> master\n"
        );
        let out = put(&src, &param("lead_trk.source", id, from, to)).unwrap();
        assert_eq!(out, src.replace(before, after));
        assert_eq!(compiled_param(&out, "lead_trk.source", id), to);
    }
}
