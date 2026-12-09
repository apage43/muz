//! The performance program: every modifier lowers to ops in written order, the neighbour
//! radius is inferred per program and enforced, and the program runs over a columnar table.
#![allow(non_snake_case)]

use muz_perform::{
    Column, ConstRange, Insn, Kernel, MAX_RADIUS, PartClock, PerformError, PerformOp,
    PerformProgram, PerformedTone, ToneTable, apply_part_performance, builtin, lower_modifiers,
};
use muz_score::{PartPerformanceData, PerformModifier};
use muz_types::{
    CANONICAL_PPQ, DefId, FormSpine, Meter, ScoreTick, Seconds, SectionSpine, StrumDirection,
    TempoCurve, TickSpan,
};

const BEAT: i64 = CANONICAL_PPQ;

fn spine() -> FormSpine {
    FormSpine {
        sections: vec![SectionSpine {
            id: "s".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(8 * BEAT),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..Default::default()
    }
}

fn tone(id: u64, beat: i64) -> PerformedTone {
    let start = ScoreTick(beat * BEAT);
    PerformedTone {
        tone_id: DefId(id),
        voicing_id: DefId(100 + id),
        tick_span: TickSpan {
            start,
            end: ScoreTick(start.0 + BEAT),
        },
        onset: Seconds(beat as f64 * 0.5),
        release: Seconds(beat as f64 * 0.5 + 0.45),
        pitch_midi: 60.0 + id as f64,
        velocity: 0.8,
        tie_from: None,
        phones: vec![format!("ph{id}")],
        lyric: format!("syl{id}"),
    }
}

/// One of every modifier the language has.
fn every_modifier() -> Vec<PerformModifier> {
    vec![
        PerformModifier::Strum {
            direction: StrumDirection::Up,
            step_s: 0.004,
        },
        PerformModifier::Gate { ratio: 0.9 },
        PerformModifier::Humanize {
            timing_s: 0.01,
            velocity: 0.05,
            seed: 1,
        },
        PerformModifier::Swing {
            ratio: 0.6,
            grid_beats: 0.5,
            anchor: muz_score::SwingAnchor::Bar,
            phase_beats: 0.0,
        },
        PerformModifier::Groove {
            timing_offsets_s: vec![0.0, 0.01],
            velocity_scales: vec![1.0, 0.9],
            grid_beats: 0.25,
        },
        PerformModifier::Displace { offset_s: 0.002 },
        PerformModifier::Rubato {
            amount_s: 0.01,
            period_beats: 4.0,
        },
        PerformModifier::Flam {
            grace_offset_s: 0.02,
            velocity_scale: 0.5,
        },
        PerformModifier::Roll {
            subdivisions: 2,
            start_vel_scale: 0.5,
            end_vel_scale: 1.0,
        },
        PerformModifier::Dynamics {
            start_scale: 0.5,
            end_scale: 1.0,
        },
        PerformModifier::Pedal {
            cc: 64,
            re_pedal_gap_s: 0.04,
            half_pedal: 1.0,
        },
        PerformModifier::Releases {
            release_pitch_offset: 0.0,
            velocity_scale: 0.4,
            duration_s: 0.08,
        },
        PerformModifier::Vibrato {
            rate_hz: 5.0,
            depth_cents: 20.0,
            delay_s: 0.1,
        },
        PerformModifier::Slur { glide_s: 0.03 },
        PerformModifier::AccentBarStart { boost: 0.1 },
        PerformModifier::SmoothVelocity { weight: 0.5 },
    ]
}

#[test]
fn every_modifier_lowers_to_ops() {
    for m in every_modifier() {
        let program = lower_modifiers(std::slice::from_ref(&m), 0).unwrap();
        assert!(!program.ops.is_empty(), "{m:?} lowers to no ops");
    }
}

#[test]
fn ops_follow_the_written_order_of_the_modifiers() {
    let groove = PerformModifier::Groove {
        timing_offsets_s: vec![0.03, 0.0],
        velocity_scales: Vec::new(),
        grid_beats: 0.5,
    };
    let displace = PerformModifier::Displace { offset_s: -0.04 };
    let flam = PerformModifier::Flam {
        grace_offset_s: 0.02,
        velocity_scale: 0.5,
    };
    let names = |modifiers: &[PerformModifier]| -> Vec<&str> {
        lower_modifiers(modifiers, 0)
            .unwrap()
            .ops
            .iter()
            .map(|op| op.name())
            .collect()
    };
    assert_eq!(
        names(&[groove.clone(), flam.clone(), displace.clone()]),
        ["groove_timing", "expand", "flam", "displace"]
    );
    assert_eq!(
        names(&[displace.clone(), flam, groove.clone()]),
        ["displace", "expand", "flam", "groove_timing"]
    );

    // And the order is observable: a push that the groove makes room for is not clamped.
    let spine = spine();
    let run = |modifiers: Vec<PerformModifier>| {
        let mut tones = vec![tone(1, 0)];
        let perf = PartPerformanceData {
            modifiers,
            ..Default::default()
        };
        let outcome = apply_part_performance(&mut tones, &perf, "p", &spine).unwrap();
        (tones[0].onset.0, outcome.warnings.len())
    };
    let (onset, warned) = run(vec![groove.clone(), displace.clone()]);
    assert!(onset.abs() < 1e-12 && warned == 1, "{onset} {warned}");
    let (onset, warned) = run(vec![displace, groove]);
    assert!(
        (onset - 0.03).abs() < 1e-12 && warned == 1,
        "{onset} {warned}"
    );
}

#[test]
fn the_radius_is_computed_per_program_and_enforced() {
    let pointwise = lower_modifiers(
        &[
            PerformModifier::Humanize {
                timing_s: 0.01,
                velocity: 0.1,
                seed: 1,
            },
            PerformModifier::Releases {
                release_pitch_offset: 0.0,
                velocity_scale: 0.5,
                duration_s: 0.1,
            },
        ],
        0,
    )
    .unwrap();
    assert_eq!(pointwise.radius, 0);
    let slurred = lower_modifiers(&[PerformModifier::Slur { glide_s: 0.03 }], 0).unwrap();
    assert_eq!(slurred.radius, 1);

    // A program that claims a smaller radius than its code reads is refused before it runs.
    let narrowed = PerformProgram {
        radius: 0,
        ..slurred.clone()
    };
    assert_eq!(
        narrowed.verify(),
        Err(PerformError::NeighborOutOfRadius {
            neighbor_offset: -1,
            radius: 0
        })
    );
    let spine = spine();
    let mut tones = vec![tone(1, 0), tone(2, 1)];
    let before = tones.clone();
    assert!(
        narrowed
            .execute(
                &mut tones,
                &PartClock::new(&spine, "p"),
                &mut Default::default()
            )
            .is_err()
    );
    assert_eq!(tones, before, "nothing runs when verification fails");

    // The radius itself is bounded.
    let far = PerformProgram::new(
        vec![mix_neighbor(-(i16::from(MAX_RADIUS) + 1), 0.5)],
        Vec::new(),
    );
    assert_eq!(far.radius, MAX_RADIUS + 1);
    assert_eq!(
        far.verify(),
        Err(PerformError::RadiusTooLarge {
            radius: MAX_RADIUS + 1
        })
    );
    let within = PerformProgram::new(vec![mix_neighbor(2, 1.0)], Vec::new());
    assert_eq!(within.radius, 2);
    let mut tones: Vec<_> = (0..4).map(|i| tone(i, i as i64)).collect();
    tones[3].velocity = 0.2;
    within
        .execute(
            &mut tones,
            &PartClock::new(&spine, "p"),
            &mut Default::default(),
        )
        .unwrap();
    let velocities: Vec<f32> = tones.iter().map(|t| t.velocity).collect();
    for (got, want) in velocities.iter().zip([0.8, 0.2, 0.8, 0.2]) {
        assert!((got - want).abs() < 1e-6, "{velocities:?}");
    }
}

fn kernel(row: Vec<Insn>) -> PerformOp {
    PerformOp::Kernel(Kernel {
        label: "test",
        row,
        ..Default::default()
    })
}

#[test]
fn a_program_is_verified_as_a_whole() {
    // A ramp needs the span measured by an earlier kernel.
    let [measure, ramp] = builtin::dynamics(0.5, 1.0);
    assert_eq!(
        PerformProgram::new(vec![ramp.clone()], Vec::new()).verify(),
        Err(PerformError::UnsetGlobal(2))
    );
    assert_eq!(
        PerformProgram::new(vec![measure, ramp], Vec::new()).verify(),
        Ok(())
    );
    // Registers belong to one kernel, and are read only after they are written.
    let store = Insn::Store {
        col: Column::Velocity,
        src: 1,
    };
    let load = Insn::Load {
        dst: 1,
        col: Column::Velocity,
        offset: 0,
    };
    assert_eq!(
        PerformProgram::new(
            vec![
                kernel(vec![load]),
                builtin::sort_by_onset(),
                kernel(vec![store])
            ],
            Vec::new()
        )
        .verify(),
        Err(PerformError::UninitializedRegister(1))
    );
    assert_eq!(
        PerformProgram::new(vec![kernel(vec![load, store])], Vec::new()).verify(),
        Ok(())
    );
    // A pool lookup must point into the constant pool, which holds usable values.
    let lookup = |pool: ConstRange, consts: Vec<f64>| {
        let index = Insn::Const { dst: 0, value: 0.0 };
        let at = Insn::ConstAt {
            dst: 1,
            pool,
            index: 0,
        };
        PerformProgram::new(vec![kernel(vec![index, at])], consts).verify()
    };
    let invalid = Err(PerformError::InvalidOperand { op: "const_at" });
    assert_eq!(lookup(ConstRange { start: 0, len: 2 }, vec![0.01]), invalid);
    assert_eq!(lookup(ConstRange { start: 0, len: 0 }, vec![0.01]), invalid);
    assert_eq!(
        lookup(ConstRange { start: 0, len: 1 }, vec![f64::NAN]),
        invalid
    );
    assert_eq!(lookup(ConstRange { start: 0, len: 1 }, vec![0.01]), Ok(()));
    // A roll of one hit is no roll.
    assert_eq!(
        PerformProgram::new(builtin::roll(1, 1.0, 1.0, 0).into(), Vec::new()).verify(),
        Err(PerformError::InvalidOperand { op: "expand" })
    );
}

#[test]
fn the_tone_table_keeps_phones_and_lyrics_with_their_tones() {
    let tones = vec![tone(1, 0), tone(2, 1)];
    let table = ToneTable::from_tones(&tones);
    assert_eq!(table.len(), 2);
    assert_eq!(table.onset, [0.0, 0.5]);
    assert_eq!(table.clone().into_tones(&tones), tones);

    // A tone a modifier adds carries the phones and lyric of the tone it came from, and
    // reordering keeps every row's own.
    let program = lower_modifiers(
        &[
            PerformModifier::Releases {
                release_pitch_offset: 12.0,
                velocity_scale: 0.5,
                duration_s: 0.1,
            },
            PerformModifier::Displace { offset_s: 0.001 },
        ],
        0,
    )
    .unwrap();
    let mut performed = tones.clone();
    let spine = spine();
    program
        .execute(
            &mut performed,
            &PartClock::new(&spine, "p"),
            &mut Default::default(),
        )
        .unwrap();
    let rows: Vec<(f64, &str)> = performed
        .iter()
        .map(|t| (t.pitch_midi, t.lyric.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            (61.0, "syl1"),
            (73.0, "syl1"),
            (62.0, "syl2"),
            (74.0, "syl2")
        ]
    );
    assert!(
        performed
            .iter()
            .all(|t| t.phones == [format!("ph{}", t.lyric.trim_start_matches("syl"))])
    );
}

/// A kernel that moves each velocity towards the velocity of the row `offset` away (its
/// own, at an edge) by `weight`: a plain neighbour read.
fn mix_neighbor(offset: i16, weight: f64) -> PerformOp {
    use muz_perform::{BinaryOp, Column, Insn, Kernel};
    PerformOp::Kernel(Kernel {
        label: "mix_neighbor",
        init: Vec::new(),
        row: vec![
            Insn::Load {
                dst: 0,
                col: Column::Velocity,
                offset,
            },
            Insn::Load {
                dst: 1,
                col: Column::Velocity,
                offset: 0,
            },
            Insn::Binary {
                op: BinaryOp::Sub,
                dst: 2,
                a: 0,
                b: 1,
            },
            Insn::Const {
                dst: 3,
                value: weight,
            },
            Insn::Binary {
                op: BinaryOp::Mul,
                dst: 4,
                a: 2,
                b: 3,
            },
            Insn::Binary {
                op: BinaryOp::Add,
                dst: 5,
                a: 1,
                b: 4,
            },
            Insn::Store {
                col: Column::Velocity,
                src: 5,
            },
        ],
        finish: Vec::new(),
    })
}
