//! The performance VM's instruction set: static radius inference, verification, the
//! snapshot rule for neighbour reads, scans, expansion, gestures and runtime limits.
#![allow(non_snake_case)]

use muz_perform::{
    BinaryOp, Column, ConstRange, Gesture, IdColumn, Insn, Kernel, Layout, MAX_RADIUS, PartClock,
    PerformError, PerformOp, PerformProgram, PerformanceOutcome, PerformedTone, REGISTERS, UnaryOp,
    apply_part_performance, builtin,
};
use muz_score::{PartPerformanceData, PerformModifier};
use muz_types::{
    CANONICAL_PPQ, DefId, FormSpine, GestureKind, Meter, ScoreTick, Seconds, SectionSpine,
    TempoCurve, TickSpan,
};

fn tone(id: u64, onset: f64, velocity: f32) -> PerformedTone {
    PerformedTone {
        tone_id: DefId(id),
        voicing_id: DefId(100 + id),
        tick_span: TickSpan::default(),
        onset: Seconds(onset),
        release: Seconds(onset + 0.4),
        pitch_midi: 60.0,
        velocity,
        tie_from: None,
        phones: Vec::new(),
        lyric: String::new(),
    }
}

fn kernel(row: Vec<Insn>) -> PerformOp {
    PerformOp::Kernel(Kernel {
        label: "test",
        row,
        ..Default::default()
    })
}

fn run(
    program: &PerformProgram,
    tones: &mut Vec<PerformedTone>,
) -> Result<PerformanceOutcome, PerformError> {
    let spine = FormSpine::default();
    let mut outcome = PerformanceOutcome::default();
    program
        .execute(tones, &PartClock::new(&spine, "p"), &mut outcome)
        .map(|()| outcome)
}

fn velocities(tones: &[PerformedTone]) -> Vec<f32> {
    tones.iter().map(|t| t.velocity).collect()
}

#[test]
fn W_vm_the_radius_is_inferred_from_every_neighbour_access() {
    let load = |offset| Insn::Load {
        dst: 0,
        col: Column::Onset,
        offset,
    };
    let program = PerformProgram::new(
        vec![
            kernel(vec![load(0), load(2)]),
            kernel(vec![Insn::Exists { dst: 0, offset: -3 }]),
            kernel(vec![
                Insn::SameId {
                    dst: 0,
                    id: IdColumn::Tone,
                    offset: 1,
                },
                Insn::Const { dst: 1, value: 0.0 },
                Insn::If { cond: 0, len: 1 },
                Insn::Tie {
                    offset: -1,
                    glide: 1,
                },
            ]),
        ],
        Vec::new(),
    );
    assert_eq!(program.radius, 3);
    assert_eq!(program.verify(), Ok(()));
    // Offset 0 is the row itself.
    assert_eq!(
        PerformProgram::new(vec![kernel(vec![load(0)])], Vec::new()).radius,
        0
    );
    // An access past MAX_RADIUS makes the whole program invalid.
    let far = PerformProgram::new(
        vec![kernel(vec![load(-(i16::from(MAX_RADIUS) + 1))])],
        Vec::new(),
    );
    assert_eq!(
        far.verify(),
        Err(PerformError::RadiusTooLarge {
            radius: MAX_RADIUS + 1
        })
    );
    assert_eq!(far.verify().unwrap_err().code(), "E0516");
}

#[test]
fn W_vm_neighbour_reads_see_the_table_as_the_kernel_found_it() {
    let mut tones: Vec<_> = (0..4).map(|i| tone(i, i as f64, 0.0)).collect();
    tones[0].velocity = 1.0;
    // Within one kernel, a row reads the velocity its neighbour had when the kernel began,
    // not the one the kernel just wrote: nothing cascades along the table.
    let copy_previous = mix_neighbor(-1, 1.0);
    let once = PerformProgram::new(vec![copy_previous.clone()], Vec::new());
    let mut performed = tones.clone();
    run(&once, &mut performed).unwrap();
    assert_eq!(velocities(&performed), [1.0, 1.0, 0.0, 0.0]);
    // The next kernel sees what the first one wrote.
    let twice = PerformProgram::new(vec![copy_previous.clone(), copy_previous], Vec::new());
    let mut performed = tones.clone();
    run(&twice, &mut performed).unwrap();
    assert_eq!(velocities(&performed), [1.0, 1.0, 1.0, 0.0]);
}

#[test]
fn W_vm_verification_rejects_malformed_code() {
    let verify = |ops: Vec<PerformOp>| PerformProgram::new(ops, Vec::new()).verify();
    let c = |dst, value| Insn::Const { dst, value };
    // A register that does not exist.
    assert_eq!(
        verify(vec![kernel(vec![c(REGISTERS as u8, 1.0)])]),
        Err(PerformError::InvalidRegister(REGISTERS as u8))
    );
    // Only onset, release, pitch and velocity can be written.
    assert_eq!(
        verify(vec![kernel(vec![
            c(0, 1.0),
            Insn::Store {
                col: Column::TickStart,
                src: 0
            }
        ])]),
        Err(PerformError::InvalidOperand { op: "store" })
    );
    // Row instructions need a row.
    let in_init = PerformOp::Kernel(Kernel {
        label: "test",
        init: vec![Insn::Load {
            dst: 0,
            col: Column::Onset,
            offset: 0,
        }],
        ..Default::default()
    });
    assert_eq!(
        verify(vec![in_init]),
        Err(PerformError::InvalidOperand { op: "load" })
    );
    // A block may not run past the end of its section or of the block around it.
    assert_eq!(
        verify(vec![kernel(vec![
            c(0, 1.0),
            Insn::If { cond: 0, len: 2 },
            c(1, 0.0)
        ])]),
        Err(PerformError::InvalidOperand { op: "if" })
    );
    assert_eq!(
        verify(vec![kernel(vec![
            c(0, 1.0),
            Insn::If { cond: 0, len: 1 },
            Insn::While { cond: 0, len: 1 },
            c(1, 0.0),
        ])]),
        Err(PerformError::InvalidOperand { op: "while" })
    );
    // What a block writes may not have been written after it.
    assert_eq!(
        verify(vec![kernel(vec![
            c(0, 0.0),
            Insn::If { cond: 0, len: 1 },
            c(1, 2.0),
            Insn::Store {
                col: Column::Pitch,
                src: 1
            },
        ])]),
        Err(PerformError::UninitializedRegister(1))
    );
    // What the row section writes is not known to `finish`, which runs on an empty table
    // too; what `init` writes is.
    let scan = |init: Vec<Insn>| {
        PerformOp::Kernel(Kernel {
            label: "test",
            init,
            row: vec![c(1, 1.0)],
            finish: vec![Insn::SetGlobal { slot: 0, src: 1 }],
        })
    };
    assert_eq!(
        verify(vec![scan(Vec::new())]),
        Err(PerformError::UninitializedRegister(1))
    );
    assert_eq!(verify(vec![scan(vec![c(1, 0.0)])]), Ok(()));
    // A global is set for later kernels only by code that always runs.
    let read = PerformOp::Kernel(Kernel {
        label: "test",
        init: vec![Insn::GetGlobal { dst: 0, slot: 3 }],
        ..Default::default()
    });
    let set_in_rows = kernel(vec![c(0, 1.0), Insn::SetGlobal { slot: 3, src: 0 }]);
    assert_eq!(
        verify(vec![set_in_rows, read.clone()]),
        Err(PerformError::UnsetGlobal(3))
    );
    let set_in_finish = PerformOp::Kernel(Kernel {
        label: "test",
        finish: vec![c(0, 1.0), Insn::SetGlobal { slot: 3, src: 0 }],
        ..Default::default()
    });
    assert_eq!(verify(vec![set_in_finish, read]), Ok(()));
    // NaN is not a constant; a sort needs a stored key; an expansion makes 1..=256 copies.
    assert_eq!(
        verify(vec![kernel(vec![c(0, f64::NAN)])]),
        Err(PerformError::InvalidOperand { op: "const" })
    );
    assert_eq!(
        verify(vec![PerformOp::Sort { key: Column::InBar }]),
        Err(PerformError::InvalidOperand { op: "sort" })
    );
    assert_eq!(
        verify(vec![PerformOp::Expand {
            copies: 257,
            layout: Layout::Append
        }]),
        Err(PerformError::InvalidOperand { op: "expand" })
    );
}

#[test]
fn W_vm_every_builtin_verifies() {
    let mut consts = Vec::new();
    let ops = vec![
        builtin::humanize_timing(0.01, 1),
        builtin::humanize_velocity(0.1, 2),
        builtin::swing(0.6, CANONICAL_PPQ / 2),
        builtin::displace(0.01),
        builtin::rubato(0.02, 4.0),
        builtin::gate(0.8),
        builtin::accent_bar_start(0.1),
        builtin::groove_timing(&[0.01, 0.0], CANONICAL_PPQ / 4, &mut consts),
        builtin::groove_velocity(&[1.0, 0.9], CANONICAL_PPQ / 4, &mut consts),
        builtin::vibrato(5.0, 20.0, 0.1),
        builtin::smooth_velocity(0.5),
        mix_neighbor(-2, 0.5),
        builtin::tie_to_previous(0.03, CANONICAL_PPQ / 8),
        builtin::sort_by_onset(),
        builtin::pedal(64, 0.04, 1.0),
        builtin::voicing(&[0.9], &mut consts),
    ];
    let mut groups: Vec<Vec<PerformOp>> = ops.into_iter().map(|op| vec![op]).collect();
    groups.push(builtin::dynamics(0.5, 1.0).into());
    groups.push(builtin::flam(0.02, 0.5, 0).into());
    groups.push(builtin::roll(4, 0.5, 1.0, 1).into());
    groups.push(builtin::releases(12.0, 0.4, 0.1, 2).into());
    groups.push(builtin::strum(muz_types::StrumDirection::Up, 0.01).into());
    for ops in groups {
        let name = ops.last().unwrap().name();
        let program = PerformProgram::new(ops, consts.clone());
        assert!(program.radius <= MAX_RADIUS, "{name}");
        assert_eq!(program.verify(), Ok(()), "{name}");
    }
}

#[test]
fn W_vm_a_runaway_loop_is_stopped() {
    let forever = kernel(vec![
        Insn::Const { dst: 0, value: 1.0 },
        Insn::While { cond: 0, len: 1 },
        Insn::Const { dst: 1, value: 0.0 },
    ]);
    let program = PerformProgram::new(vec![forever], Vec::new());
    assert_eq!(program.verify(), Ok(()));
    let mut tones = vec![tone(1, 0.0, 0.5)];
    let err = run(&program, &mut tones).unwrap_err();
    assert_eq!(err, PerformError::StepLimit { kernel: "test" });
    assert_eq!(err.code(), "E0550");
}

#[test]
fn W_vm_a_tie_needs_a_row_to_tie_to() {
    let program = PerformProgram::new(
        vec![kernel(vec![
            Insn::Const { dst: 0, value: 0.0 },
            Insn::Tie {
                offset: -1,
                glide: 0,
            },
        ])],
        Vec::new(),
    );
    let mut tones = vec![tone(1, 0.0, 0.5), tone(2, 1.0, 0.5)];
    let err = run(&program, &mut tones).unwrap_err();
    assert_eq!(
        err,
        PerformError::NoNeighbor {
            kernel: "test",
            offset: -1
        }
    );
    assert_eq!(err.code(), "E0551");
}

#[test]
fn W_vm_a_pool_lookup_out_of_range_is_an_error() {
    let program = PerformProgram::new(
        vec![kernel(vec![
            Insn::Load {
                dst: 0,
                col: Column::Row,
                offset: 0,
            },
            Insn::ConstAt {
                dst: 1,
                pool: ConstRange { start: 0, len: 2 },
                index: 0,
            },
        ])],
        vec![0.1, 0.2],
    );
    let mut two = vec![tone(1, 0.0, 0.5), tone(2, 1.0, 0.5)];
    assert!(run(&program, &mut two).is_ok());
    let mut three = vec![tone(1, 0.0, 0.5), tone(2, 1.0, 0.5), tone(3, 2.0, 0.5)];
    assert_eq!(
        run(&program, &mut three),
        Err(PerformError::InvalidOperand { op: "const_at" })
    );
}

#[test]
fn W_vm_expansion_numbers_copies_and_a_sort_keeps_them() {
    // Mark each row's pitch with its copy number, after a sort that reverses the rows.
    let mark = kernel(vec![
        Insn::Load {
            dst: 0,
            col: Column::Copy,
            offset: 0,
        },
        Insn::Load {
            dst: 1,
            col: Column::Pitch,
            offset: 0,
        },
        Insn::Binary {
            op: BinaryOp::Add,
            dst: 2,
            a: 1,
            b: 0,
        },
        Insn::Store {
            col: Column::Pitch,
            src: 2,
        },
    ]);
    let shift_onset_by_copy = kernel(vec![
        Insn::Load {
            dst: 0,
            col: Column::Copy,
            offset: 0,
        },
        Insn::Const {
            dst: 1,
            value: -10.0,
        },
        Insn::Binary {
            op: BinaryOp::Mul,
            dst: 2,
            a: 0,
            b: 1,
        },
        Insn::Load {
            dst: 3,
            col: Column::Onset,
            offset: 0,
        },
        Insn::Binary {
            op: BinaryOp::Add,
            dst: 4,
            a: 3,
            b: 2,
        },
        Insn::Store {
            col: Column::Onset,
            src: 4,
        },
    ]);
    let tones = vec![tone(1, 100.0, 0.5), tone(2, 101.0, 0.5)];
    for (layout, onsets, pitches) in [
        (
            Layout::Interleave,
            [80.0, 81.0, 90.0, 91.0, 100.0, 101.0],
            [62.0, 62.0, 61.0, 61.0, 60.0, 60.0],
        ),
        (
            Layout::Append,
            [80.0, 81.0, 90.0, 91.0, 100.0, 101.0],
            [62.0, 62.0, 61.0, 61.0, 60.0, 60.0],
        ),
    ] {
        let program = PerformProgram::new(
            vec![
                PerformOp::Expand { copies: 3, layout },
                shift_onset_by_copy.clone(),
                builtin::sort_by_onset(),
                mark.clone(),
            ],
            Vec::new(),
        );
        let mut performed = tones.clone();
        run(&program, &mut performed).unwrap();
        let got: Vec<f64> = performed.iter().map(|t| t.onset.0).collect();
        assert_eq!(got, onsets, "{layout:?}");
        let got: Vec<f64> = performed.iter().map(|t| t.pitch_midi).collect();
        assert_eq!(got, pitches, "{layout:?}");
    }
    // Before the sort the layouts differ.
    for (layout, ids) in [
        (Layout::Interleave, [1, 1, 2, 2]),
        (Layout::Append, [1, 2, 1, 2]),
    ] {
        let program =
            PerformProgram::new(vec![PerformOp::Expand { copies: 2, layout }], Vec::new());
        let mut performed = tones.clone();
        run(&program, &mut performed).unwrap();
        let got: Vec<u64> = performed.iter().map(|t| t.tone_id.0).collect();
        assert_eq!(got, ids, "{layout:?}");
    }
}

#[test]
fn W_vm_a_scan_carries_state_and_finish_emits_once() {
    // Running maximum of the velocity, written to every row, and the count of rows emitted
    // once at the end.
    let program = PerformProgram::new(
        vec![PerformOp::Kernel(Kernel {
            label: "running_max",
            init: vec![Insn::Const { dst: 0, value: 0.0 }],
            row: vec![
                Insn::Load {
                    dst: 1,
                    col: Column::Velocity,
                    offset: 0,
                },
                Insn::Binary {
                    op: BinaryOp::Max,
                    dst: 0,
                    a: 0,
                    b: 1,
                },
                Insn::Store {
                    col: Column::Velocity,
                    src: 0,
                },
            ],
            finish: vec![
                Insn::RowCount { dst: 2 },
                Insn::Unary {
                    op: UnaryOp::Neg,
                    dst: 3,
                    src: 2,
                },
                Insn::Emit {
                    gesture: Gesture::ControlChange { cc: 11 },
                    at: 2,
                    value: 3,
                },
            ],
        })],
        Vec::new(),
    );
    let mut tones = vec![
        tone(1, 0.0, 0.2),
        tone(2, 1.0, 0.6),
        tone(3, 2.0, 0.4),
        tone(4, 3.0, 0.9),
    ];
    let outcome = run(&program, &mut tones).unwrap();
    assert_eq!(velocities(&tones), [0.2, 0.6, 0.6, 0.9]);
    assert_eq!(
        outcome.extra_gestures,
        [(
            Seconds(4.0),
            GestureKind::ControlChange {
                cc: 11,
                value: -4.0
            }
        )]
    );
}

#[test]
fn W_vm_single_rounds_like_f32_arithmetic() {
    // (a * b) * b in f32 differs from the same product in f64 rounded once at the store.
    let (a, b) = (0.123f32, 0.987f32);
    let expected = (a * b) * b;
    let program = |round: bool| {
        let mut row = vec![
            Insn::Const {
                dst: 0,
                value: a.into(),
            },
            Insn::Const {
                dst: 1,
                value: b.into(),
            },
            Insn::Binary {
                op: BinaryOp::Mul,
                dst: 2,
                a: 0,
                b: 1,
            },
        ];
        if round {
            row.push(Insn::Unary {
                op: UnaryOp::Single,
                dst: 2,
                src: 2,
            });
        }
        row.extend([
            Insn::Binary {
                op: BinaryOp::Mul,
                dst: 3,
                a: 2,
                b: 1,
            },
            Insn::Store {
                col: Column::Velocity,
                src: 3,
            },
        ]);
        PerformProgram::new(vec![kernel(row)], Vec::new())
    };
    let mut tones = vec![tone(1, 0.0, 0.0)];
    run(&program(true), &mut tones).unwrap();
    assert_eq!(tones[0].velocity.to_bits(), expected.to_bits());
    let mut tones = vec![tone(1, 0.0, 0.0)];
    run(&program(false), &mut tones).unwrap();
    assert_ne!(tones[0].velocity.to_bits(), expected.to_bits());
}

#[test]
fn W_vm_position_columns_follow_the_form() {
    let beat = CANONICAL_PPQ;
    let section = |id: &str, start: i64, end: i64| SectionSpine {
        id: id.into(),
        span: TickSpan {
            start: ScoreTick(start),
            end: ScoreTick(end),
        },
        meter: Meter { beats: 3, unit: 4 },
        tempo: TempoCurve::ConstantBpm(120.0),
        harmony: Vec::new(),
        meter_changes: Vec::new(),
    };
    let spine = FormSpine {
        sections: vec![section("a", 0, 6 * beat), section("b", 6 * beat, 12 * beat)],
        ..Default::default()
    };
    // Pitch := occurrence * 1000 + bar in run * 100 + beat in bar.
    let program = PerformProgram::new(
        vec![kernel(vec![
            Insn::Load {
                dst: 0,
                col: Column::Occurrence,
                offset: 0,
            },
            Insn::Load {
                dst: 1,
                col: Column::BarInRun,
                offset: 0,
            },
            Insn::Load {
                dst: 2,
                col: Column::InBar,
                offset: 0,
            },
            Insn::Const {
                dst: 3,
                value: 1000.0,
            },
            Insn::Const {
                dst: 4,
                value: 100.0,
            },
            Insn::Const {
                dst: 5,
                value: beat as f64,
            },
            Insn::Binary {
                op: BinaryOp::Mul,
                dst: 6,
                a: 0,
                b: 3,
            },
            Insn::Binary {
                op: BinaryOp::Mul,
                dst: 7,
                a: 1,
                b: 4,
            },
            Insn::Binary {
                op: BinaryOp::IDiv,
                dst: 8,
                a: 2,
                b: 5,
            },
            Insn::Binary {
                op: BinaryOp::Add,
                dst: 9,
                a: 6,
                b: 7,
            },
            Insn::Binary {
                op: BinaryOp::Add,
                dst: 9,
                a: 9,
                b: 8,
            },
            Insn::Store {
                col: Column::Pitch,
                src: 9,
            },
        ])],
        Vec::new(),
    );
    let mut tones: Vec<_> = [0, 2, 4, 6, 10]
        .into_iter()
        .enumerate()
        .map(|(i, b)| {
            let mut t = tone(i as u64, 0.0, 0.5);
            t.tick_span.start = ScoreTick(b * beat);
            t
        })
        .collect();
    let mut outcome = PerformanceOutcome::default();
    program
        .execute(&mut tones, &PartClock::new(&spine, "p"), &mut outcome)
        .unwrap();
    let pitches: Vec<f64> = tones.iter().map(|t| t.pitch_midi).collect();
    assert_eq!(pitches, [0.0, 2.0, 101.0, 1000.0, 1101.0]);
}

#[test]
fn W_vm_slur_ties_adjacent_notes_but_never_across_rests() {
    let mk_tone = |id: u64, start_beats: f64, end_beats: f64, pitch: f64| PerformedTone {
        tone_id: DefId(id),
        voicing_id: DefId(id),
        tick_span: TickSpan {
            start: ScoreTick((start_beats * CANONICAL_PPQ as f64).round() as i64),
            end: ScoreTick((end_beats * CANONICAL_PPQ as f64).round() as i64),
        },
        onset: Seconds(start_beats * 0.5),
        release: Seconds(end_beats * 0.5),
        pitch_midi: pitch,
        velocity: 0.8,
        tie_from: None,
        phones: vec![],
        lyric: String::new(),
    };
    // Gaps of 0.08 beats (a 92% gate): slurred. 0.5 beats (a rest): not. 0.125 beats (the
    // limit): slurred.
    let mut tones = vec![
        mk_tone(1, 0.0, 0.92, 60.0),
        mk_tone(2, 1.0, 1.92, 62.0),
        mk_tone(3, 2.5, 3.0, 64.0),
        mk_tone(4, 3.125, 4.0, 65.0),
    ];
    let perf = PartPerformanceData {
        modifiers: vec![PerformModifier::Slur { glide_s: 0.03 }],
        ..Default::default()
    };
    apply_part_performance(&mut tones, &perf, "p", &FormSpine::default()).unwrap();
    assert!(tones[0].tie_from.is_none());
    assert_eq!(tones[1].tie_from.map(|t| t.prev_tone), Some(DefId(1)));
    assert!(
        tones[2].tie_from.is_none(),
        "slur must not tie across a rest (> 0.125 beats)"
    );
    assert_eq!(tones[3].tie_from.map(|t| t.prev_tone), Some(DefId(3)));
}

/// A kernel that moves each velocity towards the velocity of the row `offset` away (its
/// own, at an edge) by `weight`: a plain neighbour read.
fn mix_neighbor(offset: i16, weight: f64) -> PerformOp {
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
