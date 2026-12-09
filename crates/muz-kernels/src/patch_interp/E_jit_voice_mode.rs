//! The compiled backend matches the interpreter in every voice mode, including
//! the mono and legato routes that reuse one voice across overlapping notes.

use super::*;
use muz_rt::AudioBlock;

fn program() -> PatchProgram {
    use PatchOp::*;
    PatchProgram {
        state_f32_slots: 12,
        delay_line_slots: 1,
        ops: vec![
            NoteFreq,     // 0
            Const(0.004), // 1
            Slew {
                state_slot: 0,
                input: 0,
                rise_s: 1,
                fall_s: 1,
            }, // 2
            Const(0.5),   // 3
            Osc {
                state_slot: 1,
                waveform: 1,
                freq: 2,
                duty: 3,
                fm: 3,
                phase: 3,
            }, // 4
            EnvAdsr {
                state_slot: 2,
                attack_s: 0.002,
                decay_s: 0.05,
                sustain: 0.6,
                release_s: 0.03,
                one_shot: false,
            }, // 5
            KeysHeld { gap_s: 0.01 }, // 6
            TargetFreq,   // 7
            Const(2.),    // 8
            Mul(7, 8),    // 9
            Const(0.7),   // 10
            FilterSvfLp {
                state_slot: 6,
                input: 4,
                cutoff_hz: 9,
                q: 10,
            }, // 11
            Mul(11, 5),   // 12
            Const(0.003), // 13
            DelayRead {
                delay_slot: 0,
                delay_s: 13,
                max_s: 0.01,
                interp: 2,
            }, // 14
            NoteAge,      // 15
            Add(12, 14),  // 16
            DelayWrite {
                delay_slot: 0,
                input: 12,
                feedback: 3,
                damping: 10,
            }, // 17
            Add(16, 6),   // 18
            Mul(18, 3),   // 19
            Add(19, 15),  // 20
        ],
        out_left: 19,
        out_right: 20,
        feedback_edges: vec![(17, 14)],
        ..PatchProgram::default()
    }
}

fn render(k: &mut dyn AudioKernel, frame: usize, n: usize, events: &[GestureEvent]) -> Vec<u32> {
    let rate = 48_000u32;
    let ticks = |f: usize| ScoreTick((2 * CANONICAL_PPQ * f as i64) / i64::from(rate));
    let zero = vec![0.; n];
    let [mut l, mut r] = [vec![0.; n], vec![0.; n]];
    let _ = k.process(
        TransportSlice {
            start_frame: frame as u64,
            start_tick: ticks(frame),
            end_tick: ticks(frame + n),
            frames: n as u32,
        },
        events,
        &mut AudioBlock {
            inputs: &[&zero, &zero],
            sidechain: &[],
            outputs: &mut [&mut l, &mut r],
            frames: n,
        },
    );
    l.into_iter().chain(r).map(f32::to_bits).collect()
}

fn snapshot(k: &dyn SnapshotBlob) -> Vec<u8> {
    let mut bytes = vec![0; k.snapshot_byte_len()];
    assert_eq!(k.write_snapshot(48_000, &mut bytes), Ok(bytes.len()));
    bytes
}

fn on(voice_slot: u16, tone: u64, pitch_midi: f64) -> GestureKind {
    GestureKind::NoteOn {
        voice_slot,
        voicing_id: DefId(1),
        tone_id: DefId(tone),
        pitch_midi,
        velocity: 0.7,
    }
}
fn off(voice_slot: u16, tone: u64) -> GestureKind {
    GestureKind::NoteOff {
        voice_slot,
        tone_id: DefId(tone),
        release_velocity: 0.,
    }
}

#[test]
fn every_voice_mode_matches_the_interpreter() {
    let script = [
        (2, on(0, 1, 57.)),
        (60, on(1, 2, 64.)),
        (61, on(2, 3, 52.)),
        (
            150,
            GestureKind::NoteGlide {
                voice_slot: 1,
                voicing_id: DefId(1),
                tone_id: DefId(2),
                predecessor_tone_id: DefId(2),
                target_pitch_midi: 69.,
                glide_frames: 90,
                velocity: 0.9,
            },
        ),
        (230, off(1, 2)),
        (260, off(2, 3)),
        (300, on(3, 4, 45.)),
        (340, off(0, 1)),
        (500, off(3, 4)),
        (700, on(0, 5, 60.)),
        (701, on(0, 6, 62.)),
        (760, GestureKind::ControlChange { cc: 64, value: 1. }),
        (780, off(0, 5)),
        (790, off(0, 6)),
        (900, GestureKind::ControlChange { cc: 64, value: 0. }),
    ];
    let sizes = [1, 2, 3, 7, 5, 16, 1, 64, 4];
    for mode in [
        VoiceMode::Poly,
        VoiceMode::Mono,
        VoiceMode::MonoLegato,
        VoiceMode::PolyLegato,
    ] {
        let mut interpreted = build(NodeId(1), 48_000, program(), mode.clone(), |_, _, _| {
            Ok(Interpreter)
        })
        .unwrap();
        let mut compiled =
            PatchJitKernel::with_voice_mode(NodeId(1), 48_000, program(), mode.clone()).unwrap();
        let (mut frame, mut turn) = (0, 0);
        while frame < 1400 {
            let n = sizes[turn % sizes.len()];
            turn += 1;
            let events: Vec<_> = script
                .iter()
                .filter(|(at, _)| (frame..frame + n).contains(at))
                .map(|&(at, kind)| GestureEvent {
                    sample_offset: (at - frame) as u32,
                    kind,
                })
                .collect();
            let a = render(&mut interpreted, frame, n, &events);
            let b = render(&mut compiled, frame, n, &events);
            assert_eq!(
                a, b,
                "{mode:?}: output differs in the block at frame {frame}"
            );
            assert_eq!(
                snapshot(&interpreted),
                snapshot(&compiled),
                "{mode:?}: state differs after frame {frame}"
            );
            frame += n;
        }
        assert!(
            interpreted.0.unit.memory.iter().any(|x| *x != 0.),
            "{mode:?}: the program ran"
        );
    }
}
