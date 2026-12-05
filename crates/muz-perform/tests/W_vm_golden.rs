//! Freezes the exact output of every built-in performance instruction, every built-in
//! modifier and the voicing shaping (strum and gate) of `lower_part`, on several kinds of
//! input: a line across mixed meters, a scrambled table with near-zero onsets, duplicate
//! onsets and extreme velocities, a table without written tick spans, an empty table and a
//! single row. The performance VM can be rebuilt freely as long as this stays
//! byte-identical.
//!
//! To accept a deliberate change, run with `MZ_BLESS_GOLDEN=1` and review the diff of
//! `tests/W_vm_golden.txt`.
#![allow(non_snake_case)]

use muz_perform::{
    PartClock, PerformOp, PerformProgram, PerformanceOutcome, PerformedTone,
    apply_part_performance, lower_part,
};
use muz_score::{PartPerformanceData, PartScore, PerformModifier, PitchSpec, ScoreEvent, ToneAtom};
use muz_types::{
    CANONICAL_PPQ, DefId, FormSpine, Meter, ScoreTick, Seconds, SectionSpine, StrumDirection,
    TempoCurve, TickSpan, TieFrom,
};
use std::fmt::Write as _;

const BEAT: i64 = CANONICAL_PPQ;

/// Two sections: two bars of 4/4 at 120 bpm with one 7/8 bar between them, then two bars
/// of 3/4 at 90 bpm.
fn mixed_spine() -> FormSpine {
    let seven_eight = 7 * BEAT / 2;
    let a_end = 8 * BEAT + seven_eight;
    FormSpine {
        sections: vec![
            SectionSpine {
                id: "a".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(a_end),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.0),
                harmony: Vec::new(),
                meter_changes: vec![
                    (ScoreTick(4 * BEAT), Meter { beats: 7, unit: 8 }),
                    (
                        ScoreTick(4 * BEAT + seven_eight),
                        Meter { beats: 4, unit: 4 },
                    ),
                ],
            },
            SectionSpine {
                id: "b".into(),
                span: TickSpan {
                    start: ScoreTick(a_end),
                    end: ScoreTick(a_end + 6 * BEAT),
                },
                meter: Meter { beats: 3, unit: 4 },
                tempo: TempoCurve::LinearRamp {
                    start_bpm: 90.0,
                    end_bpm: 70.0,
                },
                harmony: Vec::new(),
                meter_changes: Vec::new(),
            },
        ],
        ..Default::default()
    }
}

/// A line with a chord, a tie, rests, off-beat eighths and notes in both sections.
fn line(spine: &FormSpine) -> Vec<PerformedTone> {
    // (id, voicing, start in eighths, length in eighths, gate, pitch, velocity, tied from)
    let notes: &[(u64, u64, i64, i64, f64, f64, f32, Option<u64>)] = &[
        (1, 101, 0, 2, 0.9, 60.0, 0.8, None),
        (2, 101, 0, 2, 0.9, 64.0, 0.7, None),
        (3, 101, 0, 2, 0.9, 67.0, 0.75, None),
        (4, 102, 2, 1, 0.95, 62.0, 0.6, None),
        (5, 103, 3, 1, 0.95, 64.0, 0.9, None),
        (6, 104, 4, 2, 1.0, 65.0, 0.5, None),
        (7, 105, 6, 2, 1.0, 66.0, 0.55, Some(6)),
        (8, 106, 9, 1, 0.8, 67.0, 0.85, None),
        (9, 107, 10, 3, 0.8, 69.0, 0.65, None),
        (10, 108, 13, 2, 0.92, 71.0, 0.7, None),
        (11, 109, 15, 4, 0.92, 72.0, 1.0, None),
        (12, 110, 19, 1, 0.5, 74.0, 0.4, None),
        (13, 111, 20, 1, 0.5, 76.0, 0.45, None),
        (14, 112, 22, 3, 0.9, 77.0, 0.6, None),
        (15, 113, 23, 2, 0.9, 60.0, 0.8, None),
        (16, 113, 23, 2, 0.9, 55.0, 0.8, None),
        (17, 114, 25, 1, 0.9, 62.0, 0.7, None),
        (18, 115, 26, 1, 0.9, 64.0, 0.75, None),
        (19, 116, 28, 4, 0.9, 65.0, 0.9, None),
        (20, 117, 33, 2, 1.0, 67.0, 0.95, None),
    ];
    let eighth = BEAT / 2;
    notes
        .iter()
        .map(|&(id, voicing, start, len, gate, pitch, velocity, tie)| {
            let start = ScoreTick(start * eighth);
            let end = ScoreTick(start.0 + len * eighth);
            let gated = ScoreTick(start.0 + (len as f64 * eighth as f64 * gate).round() as i64);
            PerformedTone {
                tone_id: DefId(id),
                voicing_id: DefId(voicing),
                tick_span: TickSpan { start, end },
                onset: spine.ticks_to_seconds(start),
                release: spine.ticks_to_seconds(gated),
                pitch_midi: pitch,
                velocity,
                tie_from: tie.map(|prev| TieFrom {
                    prev_tone: DefId(prev),
                    glide: Seconds(0.02),
                }),
                phones: Vec::new(),
                lyric: String::new(),
            }
        })
        .collect()
}

/// Rows out of onset order: near-zero onsets, two rows on the same onset, onsets a few
/// milliseconds apart, a zero-length tone, a tone whose release is before its onset,
/// velocities at 0 and 1, sixteenth and triplet positions.
fn scrambled() -> Vec<PerformedTone> {
    // (id, voicing, start tick, end tick, onset, release, pitch, velocity, tied from)
    let rows: &[(u64, u64, i64, i64, f64, f64, f64, f32, Option<u64>)] = &[
        (31, 201, BEAT, 2 * BEAT, 0.5, 0.95, 62.0, 1.0, None),
        (32, 202, 0, BEAT / 4, 0.0, 0.1, 60.0, 0.0, None),
        (33, 203, BEAT / 4, BEAT / 2, 0.004, 0.2, 61.0, 0.3, None),
        (34, 203, BEAT / 4, BEAT / 2, 0.004, 0.2, 65.0, 0.31, None),
        (35, 204, BEAT / 3, BEAT, 0.02, 0.02, 63.0, 0.5, None),
        (
            36,
            205,
            3 * BEAT / 2,
            2 * BEAT,
            0.75,
            0.7,
            64.0,
            0.99,
            Some(31),
        ),
        (37, 206, 2 * BEAT / 3, BEAT, 0.012, 0.4, 66.0, 0.05, None),
        (38, 207, 4 * BEAT, 5 * BEAT, 2.0, 2.45, 67.0, 0.6, None),
        (
            39,
            208,
            4 * BEAT + BEAT / 8,
            5 * BEAT,
            2.0625,
            2.5,
            69.0,
            0.61,
            None,
        ),
        (
            40,
            209,
            5 * BEAT + BEAT / 2,
            6 * BEAT,
            2.75,
            3.0,
            71.0,
            0.62,
            None,
        ),
        (41, 210, 6 * BEAT, 8 * BEAT, 3.0, 3.9, 72.0, 0.63, None),
    ];
    rows.iter()
        .map(
            |&(id, voicing, start, end, onset, release, pitch, velocity, tie)| PerformedTone {
                tone_id: DefId(id),
                voicing_id: DefId(voicing),
                tick_span: TickSpan {
                    start: ScoreTick(start),
                    end: ScoreTick(end),
                },
                onset: Seconds(onset),
                release: Seconds(release),
                pitch_midi: pitch,
                velocity,
                tie_from: tie.map(|prev| TieFrom {
                    prev_tone: DefId(prev),
                    glide: Seconds(0.05),
                }),
                phones: Vec::new(),
                lyric: String::new(),
            },
        )
        .collect()
}

/// Tones without written tick spans (all at tick zero), as a caller that builds tones by
/// time alone produces them.
fn untimed() -> Vec<PerformedTone> {
    let rows: &[(u64, f64, f64, f32)] = &[
        (51, 0.1, 0.5, 0.7),
        (52, 0.55, 0.9, 0.4),
        (53, 1.2, 1.3, 0.9),
        (54, 1.31, 2.0, 0.2),
        (55, 1.31, 2.0, 0.8),
    ];
    rows.iter()
        .map(|&(id, onset, release, velocity)| PerformedTone {
            tone_id: DefId(id),
            voicing_id: DefId(id + 1000),
            tick_span: TickSpan::default(),
            onset: Seconds(onset),
            release: Seconds(release),
            pitch_midi: 50.0 + id as f64 / 2.0,
            velocity,
            tie_from: None,
            phones: Vec::new(),
            lyric: String::new(),
        })
        .collect()
}

struct Input {
    name: &'static str,
    spine: FormSpine,
    tones: Vec<PerformedTone>,
}

fn inputs() -> Vec<Input> {
    let mixed = mixed_spine();
    let single = vec![scrambled()[0].clone()];
    vec![
        Input {
            name: "line",
            tones: line(&mixed),
            spine: mixed.clone(),
        },
        Input {
            name: "scrambled",
            spine: mixed.clone(),
            tones: scrambled(),
        },
        Input {
            name: "untimed",
            spine: FormSpine::default(),
            tones: untimed(),
        },
        Input {
            name: "empty",
            spine: mixed.clone(),
            tones: Vec::new(),
        },
        Input {
            name: "single",
            spine: mixed,
            tones: single,
        },
    ]
}

/// One built-in performance instruction with its operands, as the golden file names it.
#[derive(Clone, Debug)]
enum Op {
    HumanizeTiming(f64, u64),
    HumanizeVelocity(f32, u64),
    SwingEighths(f64),
    SwingGrid(f64, i64),
    Displace(f64),
    Rubato(f64, f64),
    GateScale(f64),
    AccentBarStart(f32),
    GrooveTiming(Vec<f64>, i64),
    GrooveVelocity(Vec<f64>, i64),
    /// Measures the onset span and ramps the velocity across it.
    Ramp(f32, f32),
    Vibrato(f64, f64, f64),
    NeighborVelocitySmooth(f32),
    /// Copies the velocity `offset` rows away and mixes it in by `weight`.
    MixNeighbor(i16, f32),
    TieToPrevious(f64, i64),
    SortByOnset,
    Flam(f64, f32, u64),
    Roll(u32, f32, f32, u64),
    Releases(f64, f32, f64, u64),
    Pedal(u8, f64, f32),
}

/// The program that runs `op` alone.
fn program(op: &Op) -> PerformProgram {
    let mut consts = Vec::new();
    let mut pool = |values: &[f64]| {
        let start = consts.len() as u32;
        consts.extend_from_slice(values);
        muz_perform::ConstRange {
            start,
            len: values.len() as u32,
        }
    };
    let ops = match op.clone() {
        Op::HumanizeTiming(max_seconds, seed) => {
            vec![PerformOp::HumanizeTiming { max_seconds, seed }]
        }
        Op::HumanizeVelocity(max_delta, seed) => {
            vec![PerformOp::HumanizeVelocity { max_delta, seed }]
        }
        Op::SwingEighths(ratio) => vec![PerformOp::SwingEighths { ratio }],
        Op::SwingGrid(ratio, grid_ticks) => vec![PerformOp::SwingGrid { ratio, grid_ticks }],
        Op::Displace(offset_seconds) => vec![PerformOp::Displace { offset_seconds }],
        Op::Rubato(amount_seconds, period_beats) => vec![PerformOp::Rubato {
            amount_seconds,
            period_beats,
        }],
        Op::GateScale(factor) => vec![PerformOp::GateScale { factor }],
        Op::AccentBarStart(boost) => vec![PerformOp::AccentBarStart { boost }],
        Op::GrooveTiming(offsets, grid_ticks) => vec![PerformOp::GrooveTiming {
            offsets: pool(&offsets),
            grid_ticks,
        }],
        Op::GrooveVelocity(scales, grid_ticks) => vec![PerformOp::GrooveVelocity {
            scales: pool(&scales),
            grid_ticks,
        }],
        Op::Ramp(start_scale, end_scale) => vec![
            PerformOp::OnsetSpan,
            PerformOp::RampVelocity {
                start_scale,
                end_scale,
            },
        ],
        Op::Vibrato(rate_hz, depth_cents, delay_s) => vec![PerformOp::Vibrato {
            rate_hz,
            depth_cents,
            delay_s,
        }],
        Op::NeighborVelocitySmooth(weight) => vec![PerformOp::NeighborVelocitySmooth { weight }],
        Op::MixNeighbor(neighbor_offset, weight) => vec![
            PerformOp::LoadVelocity {
                register: 0,
                neighbor_offset,
            },
            PerformOp::MixVelocity {
                register: 0,
                weight,
            },
        ],
        Op::TieToPrevious(glide_s, max_gap_ticks) => vec![PerformOp::TieToPrevious {
            glide_s,
            max_gap_ticks,
        }],
        Op::SortByOnset => vec![PerformOp::SortByOnset],
        Op::Flam(grace_offset_s, velocity_scale, ordinal) => vec![PerformOp::Flam {
            grace_offset_s,
            velocity_scale,
            ordinal,
        }],
        Op::Roll(subdivisions, start_vel_scale, end_vel_scale, ordinal) => vec![PerformOp::Roll {
            subdivisions,
            start_vel_scale,
            end_vel_scale,
            ordinal,
        }],
        Op::Releases(pitch_offset, velocity_scale, duration_s, ordinal) => {
            vec![PerformOp::Releases {
                pitch_offset,
                velocity_scale,
                duration_s,
                ordinal,
            }]
        }
        Op::Pedal(cc, re_pedal_gap_s, half_pedal) => vec![PerformOp::Pedal {
            cc,
            re_pedal_gap_s,
            half_pedal,
        }],
    };
    PerformProgram::new(ops, consts)
}

fn ops() -> Vec<Op> {
    let eighth = BEAT / 2;
    vec![
        Op::HumanizeTiming(0.012, 3),
        Op::HumanizeTiming(0.05, 99),
        Op::HumanizeVelocity(0.1, 20),
        Op::HumanizeVelocity(0.6, 7),
        Op::SwingEighths(0.66),
        Op::SwingEighths(0.5),
        Op::SwingEighths(1.0),
        Op::SwingGrid(0.6, BEAT / 4),
        Op::SwingGrid(0.75, eighth),
        Op::SwingGrid(0.0, BEAT),
        Op::SwingGrid(0.58, BEAT / 3),
        Op::Displace(0.007),
        Op::Displace(-0.03),
        Op::Displace(-0.2),
        Op::Rubato(0.03, 4.0),
        Op::Rubato(0.1, 1.5),
        Op::GateScale(0.5),
        Op::GateScale(1.3),
        Op::GateScale(0.0),
        Op::AccentBarStart(0.15),
        Op::AccentBarStart(-0.3),
        Op::GrooveTiming(vec![0.01, -0.005, 0.02], eighth),
        Op::GrooveTiming(
            (0..11).map(|i| f64::from(i) * 0.002 - 0.004).collect(),
            eighth,
        ),
        Op::GrooveTiming(vec![-0.04], BEAT / 4),
        Op::GrooveVelocity(vec![1.0, 0.8, 1.1], eighth),
        Op::GrooveVelocity(vec![0.5, 1.5], BEAT / 3),
        Op::GrooveVelocity(
            (0..9).map(|i| 0.7 + f64::from(i) * 0.05).collect(),
            BEAT / 4,
        ),
        Op::Ramp(0.4, 1.1),
        Op::Ramp(1.0, 0.0),
        Op::Vibrato(5.5, 30.0, 0.1),
        Op::Vibrato(0.5, 100.0, 0.0),
        Op::Vibrato(40.0, 10.0, 0.3),
        Op::NeighborVelocitySmooth(0.5),
        Op::NeighborVelocitySmooth(1.0),
        Op::MixNeighbor(-1, 0.5),
        Op::MixNeighbor(3, 1.0),
        Op::MixNeighbor(-8, 0.25),
        Op::TieToPrevious(0.04, BEAT / 8),
        Op::TieToPrevious(0.0, 0),
        Op::TieToPrevious(0.02, 4 * BEAT),
        Op::SortByOnset,
        Op::Flam(0.03, 0.5, 0),
        Op::Flam(0.0, 2.0, 7),
        Op::Flam(0.045, 0.01, 1 << 32),
        Op::Flam(0.2, 0.5, 2),
        Op::Roll(3, 0.6, 1.0, 0),
        Op::Roll(2, 1.0, 0.2, 5),
        Op::Roll(7, 0.0, 1.5, 9),
        Op::Releases(12.0, 0.4, 0.1, 0),
        Op::Releases(-5.0, 2.0, 0.0, 3),
        Op::Pedal(64, 0.05, 0.8),
        Op::Pedal(66, 0.0, 1.0),
        Op::Pedal(64, 0.5, 0.0),
    ]
}

/// Every modifier the language has, with varied operands, alone and in some orders.
fn modifier_cases() -> Vec<(String, Vec<PerformModifier>)> {
    let singles = vec![
        PerformModifier::Humanize {
            timing_s: 0.012,
            velocity: 0.1,
            seed: 3,
        },
        PerformModifier::Humanize {
            timing_s: 0.0,
            velocity: 0.3,
            seed: 11,
        },
        PerformModifier::Humanize {
            timing_s: 0.03,
            velocity: 0.0,
            seed: 12,
        },
        PerformModifier::Swing {
            ratio: 0.66,
            grid_beats: 0.5,
        },
        PerformModifier::Swing {
            ratio: 0.55,
            grid_beats: 0.25,
        },
        PerformModifier::Swing {
            ratio: 0.62,
            grid_beats: 1.0 / 3.0,
        },
        PerformModifier::Groove {
            timing_offsets_s: vec![0.01, -0.005, 0.02],
            velocity_scales: vec![1.0, 0.8, 1.1],
            grid_beats: 0.5,
        },
        PerformModifier::Groove {
            timing_offsets_s: Vec::new(),
            velocity_scales: vec![0.9, 1.05, 0.7, 1.2, 1.0],
            grid_beats: 0.25,
        },
        PerformModifier::Groove {
            timing_offsets_s: vec![0.004, -0.002],
            velocity_scales: Vec::new(),
            grid_beats: 1.0,
        },
        PerformModifier::Displace { offset_s: 0.007 },
        PerformModifier::Displace { offset_s: -0.01 },
        PerformModifier::Rubato {
            amount_s: 0.03,
            period_beats: 4.0,
        },
        PerformModifier::Rubato {
            amount_s: -0.02,
            period_beats: 2.5,
        },
        PerformModifier::AccentBarStart { boost: 0.15 },
        PerformModifier::Dynamics {
            start_scale: 0.4,
            end_scale: 1.1,
        },
        PerformModifier::Dynamics {
            start_scale: 1.2,
            end_scale: 0.3,
        },
        PerformModifier::Flam {
            grace_offset_s: 0.03,
            velocity_scale: 0.5,
        },
        PerformModifier::Roll {
            subdivisions: 4,
            start_vel_scale: 0.6,
            end_vel_scale: 1.0,
        },
        PerformModifier::Releases {
            release_pitch_offset: 12.0,
            velocity_scale: 0.4,
            duration_s: 0.1,
        },
        PerformModifier::Slur { glide_s: 0.04 },
        PerformModifier::Pedal {
            cc: 64,
            re_pedal_gap_s: 0.05,
            half_pedal: 0.8,
        },
        PerformModifier::Vibrato {
            rate_hz: 5.5,
            depth_cents: 30.0,
            delay_s: 0.1,
        },
        PerformModifier::Strum {
            direction: StrumDirection::Up,
            step_s: 0.01,
        },
        PerformModifier::Gate { ratio: 0.5 },
    ];
    let mut cases: Vec<(String, Vec<PerformModifier>)> = singles
        .iter()
        .enumerate()
        .map(|(i, m)| (format!("{}#{i}", m.name()), vec![m.clone()]))
        .collect();
    let pick = |i: usize| singles[i].clone();
    for (name, order) in [
        ("slur_releases", vec![19, 18]),
        ("releases_slur_pedal", vec![18, 19, 20]),
        ("flam_roll_dynamics", vec![16, 17, 14]),
        ("roll_flam_humanize", vec![17, 16, 0]),
        ("swing_groove_accent_rubato", vec![3, 6, 13, 11]),
        ("displace_slur_vibrato", vec![10, 19, 21]),
        ("everything", (0..singles.len()).collect()),
    ] {
        cases.push((name.to_owned(), order.into_iter().map(pick).collect()));
    }
    cases
}

fn write_tones(out: &mut String, tones: &[PerformedTone]) {
    let lines: Vec<String> = tones
        .iter()
        .map(|t| {
            format!(
                "  tone {} v{} [{}..{}] on={:?} off={:?} p={:?} vel={:?} tie={:?}",
                t.tone_id.0,
                t.voicing_id.0,
                t.tick_span.start.0,
                t.tick_span.end.0,
                t.onset.0,
                t.release.0,
                t.pitch_midi,
                t.velocity,
                t.tie_from.map(|tie| (tie.prev_tone.0, tie.glide.0)),
            )
        })
        .collect();
    write_run(out, "tones", &lines);
}

/// Writes `lines`, a long run as its first and last few with a hash of every one, which
/// keeps the file small while still pinning each bit.
fn write_run(out: &mut String, what: &str, lines: &[String]) {
    const HEAD: usize = 4;
    const TAIL: usize = 2;
    if lines.len() <= HEAD + TAIL + 2 {
        for line in lines {
            writeln!(out, "{line}").unwrap();
        }
        return;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for line in lines {
        for &b in line.as_bytes().iter().chain(b"\n") {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    }
    for line in &lines[..HEAD] {
        writeln!(out, "{line}").unwrap();
    }
    writeln!(out, "  ... {} {what}, hash {hash:016x}", lines.len()).unwrap();
    for line in &lines[lines.len() - TAIL..] {
        writeln!(out, "{line}").unwrap();
    }
}

fn write_gestures(out: &mut String, gestures: &[(Seconds, muz_types::GestureKind)]) {
    let lines: Vec<String> = gestures
        .iter()
        .map(|(at, kind)| format!("  gesture {:?} {kind:?}", at.0))
        .collect();
    write_run(out, "gestures", &lines);
}

fn write_outcome<E: std::fmt::Debug>(
    out: &mut String,
    tones: &[PerformedTone],
    result: Result<PerformanceOutcome, E>,
) {
    match result {
        Ok(outcome) => {
            write_tones(out, tones);
            write_gestures(out, &outcome.extra_gestures);
            for w in &outcome.warnings {
                writeln!(out, "  warning {w:?}").unwrap();
            }
        }
        Err(e) => writeln!(out, "  error {e:?}").unwrap(),
    }
}

/// A part of chords with every strum and gate the score lowering applies.
fn voicings() -> PartScore {
    let chord = |voicing: u64,
                 at: i64,
                 dur: i64,
                 pitches: &[f64],
                 strum: Option<(StrumDirection, f64)>,
                 gate: f32| {
        ScoreEvent::Voicing {
            voicing_id: DefId(voicing),
            at: ScoreTick(at),
            dur: ScoreTick(dur),
            tones: pitches
                .iter()
                .enumerate()
                .map(|(i, &p)| ToneAtom {
                    id: DefId(voicing * 10 + i as u64),
                    pitch: PitchSpec::Midi(p),
                    velocity: 0.5 + i as f32 * 0.1,
                    tie_from: (voicing == 6 && i == 0).then_some(TieFrom {
                        prev_tone: DefId(50),
                        glide: Seconds(0.03),
                    }),
                })
                .collect(),
            strum: strum.map(|(d, s)| (d, Seconds(s))),
            gate,
        }
    };
    PartScore {
        part_id: "gtr".into(),
        events: vec![
            chord(1, 0, BEAT, &[64.0, 60.0, 67.0], None, 0.9),
            chord(
                2,
                BEAT,
                BEAT / 2,
                &[52.0, 59.0, 64.0, 55.0],
                Some((StrumDirection::Down, 0.004)),
                0.92,
            ),
            chord(
                3,
                3 * BEAT / 2,
                BEAT / 3,
                &[71.0, 62.0, 67.0],
                Some((StrumDirection::Up, 0.03)),
                1.0,
            ),
            chord(
                4,
                2 * BEAT,
                BEAT,
                &[60.0],
                Some((StrumDirection::Up, 0.01)),
                0.5,
            ),
            chord(
                5,
                3 * BEAT,
                5 * BEAT,
                &[48.0, 55.0, 52.0, 60.0, 64.0, 67.0],
                Some((StrumDirection::Down, 0.0125)),
                0.333,
            ),
            chord(6, 8 * BEAT, 3 * BEAT, &[60.0, 64.0], None, 1.3),
            chord(
                7,
                11 * BEAT + BEAT / 2,
                BEAT / 7,
                &[62.0, 62.0, 50.0],
                Some((StrumDirection::Down, 0.002)),
                0.0,
            ),
        ],
        syllables: Vec::new(),
    }
}

fn render() -> String {
    let mut out = String::new();
    let inputs = inputs();

    out.push_str("# instructions\n");
    for op in ops() {
        let program = program(&op);
        for input in &inputs {
            writeln!(out, "case {op:?} on {}", input.name).unwrap();
            let mut tones = input.tones.clone();
            let mut outcome = PerformanceOutcome::default();
            let result = program
                .execute(
                    &mut tones,
                    &PartClock::new(&input.spine, "lead"),
                    &mut outcome,
                )
                .map(|()| outcome);
            write_outcome(&mut out, &tones, result);
        }
    }

    out.push_str("# lowered modifiers\n");
    for (name, modifiers) in modifier_cases() {
        for input in &inputs {
            writeln!(out, "case {name} on {}", input.name).unwrap();
            let mut tones = input.tones.clone();
            let perf = PartPerformanceData {
                modifiers: modifiers.clone(),
                ..Default::default()
            };
            let result = apply_part_performance(&mut tones, &perf, "lead", &input.spine);
            write_outcome(&mut out, &tones, result);
        }
    }

    out.push_str("# voicings\n");
    let part = voicings();
    for (name, spine) in [("mixed", mixed_spine()), ("default", FormSpine::default())] {
        writeln!(out, "case voicings on {name}").unwrap();
        match lower_part(&part, &spine) {
            Ok(tones) => write_tones(&mut out, &tones),
            Err(e) => writeln!(out, "  error {e:?}").unwrap(),
        }
    }
    out
}

#[test]
fn W_vm_every_builtin_performs_exactly_as_frozen() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/W_vm_golden.txt");
    let actual = render();
    if std::env::var_os("MZ_BLESS_GOLDEN").is_some() {
        std::fs::write(path, &actual).unwrap();
        return;
    }
    let expected =
        std::fs::read_to_string(path).expect("golden file; bless with MZ_BLESS_GOLDEN=1");
    if actual != expected {
        let first = actual
            .lines()
            .zip(expected.lines())
            .position(|(a, e)| a != e)
            .unwrap_or(actual.lines().count().min(expected.lines().count()));
        panic!(
            "performed output changed at line {}:\n  expected: {}\n  actual:   {}",
            first + 1,
            expected.lines().nth(first).unwrap_or("<end>"),
            actual.lines().nth(first).unwrap_or("<end>"),
        );
    }
}
