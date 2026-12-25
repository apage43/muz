//! The instruction table is the one description of each `PatchOp` that
//! validation, the plan, the voice tail, tile eligibility and the native code
//! generator read. These tests pin the facts they read from it.

use super::footprint::Tail;
use super::*;

fn program(ops: Vec<PatchOp>) -> PatchProgram {
    let out = (ops.len() - 1) as u16;
    PatchProgram {
        state_f32_slots: 16,
        delay_line_slots: 2,
        ops,
        out_left: out,
        out_right: out,
        ..PatchProgram::default()
    }
}

fn class(op: PatchOp) -> Class {
    footprint(&op, &program(vec![PatchOp::Const(0.)])).class
}

#[test]
fn X_patch_table_classes_decide_how_an_instruction_varies() {
    use PatchOp::*;
    assert_eq!(class(Const(0.25)), Class::Constant(0.25));
    // A detune is folded to the same ratio every backend computes.
    assert_eq!(
        class(DetuneRatio { cents: 700. }),
        Class::Constant(2f32.powf(700. / 1200.))
    );
    assert_eq!(class(Param(ParamIdx(3))), Class::Param(3));
    for op in [
        NoteFreq,
        NoteGate,
        Tempo,
        KeysHeld { gap_s: 0.1 },
        NoteExpr { slot: 2 },
    ] {
        assert_eq!(class(op.clone()), Class::Voice, "{op:?}");
    }
    for op in [NoteAge, SongBeats, SongSeconds] {
        assert_eq!(class(op.clone()), Class::Clock, "{op:?}");
    }
    for op in [
        Add(0, 0),
        Tanh(0),
        Clip {
            src: 0,
            min: -1.,
            max: 1.,
        },
        Clamp {
            src: 0,
            min: 0,
            max: 0,
        },
    ] {
        assert_eq!(class(op.clone()), Class::Pure, "{op:?}");
    }
    // These cannot run a tile at a time.
    for op in [
        AudioInL,
        DelayRead {
            delay_slot: 0,
            delay_s: 0,
            max_s: 0.01,
            interp: 0,
        },
        DelayWrite {
            delay_slot: 0,
            input: 0,
            feedback: 0,
            damping: 0,
        },
        WaveguideString {
            delay_slot: 0,
            excite: 0,
            freq_hz: 0,
            feedback: 0,
            damping: 0,
        },
        ZoneReader {
            state_slot: 0,
            first_zone: 0,
            zone_count: 0,
            channel: 0,
            speed: 0,
        },
    ] {
        assert_eq!(class(op.clone()), Class::PerSample, "{op:?}");
    }
    for op in [
        OscSine {
            state_slot: 0,
            freq: 0,
        },
        NoiseWhite { state_slot: 0 },
    ] {
        assert_eq!(class(op.clone()), Class::Stateful, "{op:?}");
    }
}

/// Arena sizes and the voice tail are read from the table, by the interpreter
/// and the native code generator alike.
#[test]
fn X_patch_program_needs_come_from_the_table() {
    use PatchOp::*;
    let p = program(vec![
        Const(0.),
        Param(ParamIdx(3)),
        NoteExpr { slot: 6 },
        EnvAdsr {
            state_slot: 0,
            attack_s: 0.01,
            decay_s: 0.1,
            sustain: 0.5,
            release_s: 0.4,
            one_shot: false,
        },
        // Release longer than the envelope's cap of 30 s.
        EnvAdsr {
            state_slot: 4,
            attack_s: 0.01,
            decay_s: 0.1,
            sustain: 0.5,
            release_s: 45.,
            one_shot: true,
        },
        Mseg {
            state_slot: 8,
            attack: vec![(0.5, 1., 0.), (1.5, 0., 0.)],
            release: vec![(0.25, 0., 0.)],
            sustain: 0.,
            one_shot: true,
        },
        DelayRead {
            delay_slot: 1,
            delay_s: 0,
            max_s: 0.01,
            interp: 0,
        },
    ]);
    let n = needs(&p);
    assert_eq!(n.params, 4);
    assert_eq!(n.expression, 7);
    assert_eq!(n.lines, 2);
    assert!(!n.strings);
    // The one-shot envelopes do not wait for a release.
    assert_eq!(n.release, 0.4);
    assert_eq!(n.one_shot, 2.0);
    assert_eq!(
        footprint(&p.ops[4], &p).tail,
        Some(Tail::OneShot(0.01 + 0.1))
    );

    let strings = program(vec![
        Const(0.),
        WaveguideString {
            delay_slot: 0,
            excite: 0,
            freq_hz: 0,
            feedback: 0,
            damping: 0,
        },
    ]);
    let n = needs(&strings);
    assert!(n.strings);
    assert_eq!(n.lines, 1);
    assert!(footprint(&strings.ops[1], &strings).string);
}

/// The plan gives band selections to wavetables only, and a waveguide string
/// keeps its line after the state slots.
#[test]
fn X_patch_plan_reads_bands_and_strings_from_the_table() {
    use PatchOp::*;
    let mut p = program(vec![
        Const(220.),
        Wavetable {
            state_slot: 0,
            table_idx: 0,
            freq: 0,
            position: 0,
            warp_mode: 0,
            warp: 0,
        },
        OscTriangle {
            state_slot: 1,
            freq: 0,
        },
        Wavetable {
            state_slot: 2,
            table_idx: 0,
            freq: 0,
            position: 0,
            warp_mode: 0,
            warp: 0,
        },
    ]);
    p.wavetables = vec![vec![vec![0., 1., 0., -1.]]];
    p.delay_line_slots = 0;
    let plan = Plan::new(&p, 48_000);
    assert_eq!(plan.wave_count, 2);
    assert_eq!((plan.slots[1], plan.slots[3]), (0, 1));
    assert_eq!((plan.nodes, plan.slots[2]), (1, 0));
    assert_eq!(plan.stride, 16);

    let strings = program(vec![
        Const(0.),
        WaveguideString {
            delay_slot: 1,
            excite: 0,
            freq_hz: 0,
            feedback: 0,
            damping: 0,
        },
    ]);
    let plan = Plan::new(&strings, 48_000);
    assert_eq!(plan.delay[0].offset, 16 + 2 * STRING_STRIDE);
}
