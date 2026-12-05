//! Delay-line and string write cursors are integers outside the sample arena.

use super::*;
use muz_rt::AudioBlock;

fn silence(k: &mut dyn AudioKernel, frames: usize) {
    let zero = vec![0.; frames];
    let [mut l, mut r] = [vec![0.; frames], vec![0.; frames]];
    k.process(
        TransportSlice {
            start_frame: 0,
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            frames: frames as u32,
        },
        &[],
        &mut AudioBlock {
            inputs: &[&zero, &zero],
            sidechain: &[],
            outputs: &mut [&mut l, &mut r],
            frames,
            sample_rate: 48_000,
        },
    );
}

fn program() -> PatchProgram {
    use PatchOp::*;
    PatchProgram {
        is_fx: true,
        delay_line_slots: 2,
        ops: vec![
            AudioInL,
            Const(0.001),
            DelayRead {
                delay_slot: 0,
                delay_s: 1,
                max_s: 0.002,
                interp: 1,
            },
            Const(0.5),
            DelayWrite {
                delay_slot: 0,
                input: 0,
                feedback: 3,
                damping: 3,
            },
            Const(440.),
            WaveguideString {
                delay_slot: 1,
                excite: 0,
                freq_hz: 5,
                feedback: 3,
                damping: 3,
            },
            Add(2, 6),
        ],
        out_left: 7,
        out_right: 7,
        ..PatchProgram::default()
    }
}

// Silence through the lines leaves every sample-arena value at zero: the
// cursors no longer occupy arena slots as float bit patterns.
#[test]
fn cursors_advance_as_integers_outside_the_sample_arena() {
    let frames = 1000;
    let mut interpreted = VoicePatchKernel::new(NodeId(1), 48_000, program()).unwrap();
    let mut compiled = PatchJitKernel::new(NodeId(1), 48_000, program()).unwrap();
    silence(&mut interpreted, frames);
    silence(&mut compiled, frames);
    let line = interpreted.0.unit.plan.delay[0].len;
    let expected = [(frames % line) as u32, (frames % LINE) as u32];
    assert_eq!(interpreted.0.unit.cursors, expected);
    assert_eq!(compiled.0.unit.cursors, expected);
    assert!(interpreted.0.unit.memory.iter().all(|x| x.to_bits() == 0));
    assert!(compiled.0.unit.memory.iter().all(|x| x.to_bits() == 0));
}

// Compiled code addresses a line through the plan whether it reads or only
// writes it, so the arena check before each step covers written lines too.
#[test]
fn the_arena_check_covers_lines_that_are_only_written() {
    use PatchOp::*;
    let p = PatchProgram {
        is_fx: true,
        delay_line_slots: 2,
        ops: vec![
            AudioInL,
            Const(0.5),
            DelayWrite {
                delay_slot: 1,
                input: 0,
                feedback: 1,
                damping: 1,
            },
        ],
        out_left: 0,
        out_right: 0,
        ..PatchProgram::default()
    };
    let mut compiled = PatchJitKernel::new(NodeId(1), 48_000, p).unwrap();
    assert_eq!(compiled.0.unit.backend.arenas().delays, 2);
    // The unread line has the shortest length, four samples.
    silence(&mut compiled, 3);
    assert_eq!(compiled.0.unit.cursors, [0, 3]);
}
