//! Delay-line semantics shared by both patch backends.
#![allow(non_snake_case)]

use muz_kernels::{PatchJitKernel, VoicePatchKernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::*;

const RATE: u32 = 48_000;

// An effect that feeds its input through a damped feedback delay.
fn damped_delay(damping: f32) -> PatchProgram {
    use PatchOp::*;
    PatchProgram {
        is_fx: true,
        delay_line_slots: 1,
        ops: vec![
            AudioInL,
            Const(0.002),
            DelayRead {
                delay_slot: 0,
                delay_s: 1,
                max_s: 0.01,
                interp: 0,
            },
            Const(0.8),
            Const(damping),
            DelayWrite {
                delay_slot: 0,
                input: 0,
                feedback: 3,
                damping: 4,
            },
            Add(0, 2),
        ],
        out_left: 6,
        out_right: 6,
        ..PatchProgram::default()
    }
}

fn render(k: &mut dyn AudioKernel, frames: usize) -> Vec<f32> {
    let input: Vec<f32> = (0..frames)
        .map(|i| if i % 300 == 0 { 1. } else { 0. })
        .collect();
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
            inputs: &[&input, &input],
            sidechain: &[],
            outputs: &mut [&mut l, &mut r],
            frames,
            sample_rate: RATE,
        },
    );
    l
}

fn both(damping: f32) -> [Vec<f32>; 2] {
    let p = damped_delay(damping);
    let mut a = VoicePatchKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    let mut b = PatchJitKernel::new(NodeId(1), RATE, p).unwrap();
    [render(&mut a, 2400), render(&mut b, 2400)]
}

// `delay.write` damping is the fraction of the damping memory kept each
// sample, the same reading as `waveguide.string`. Values past the top of the
// range clamp there instead of switching to a cutoff frequency in Hz.
#[test]
fn delay_damping_is_a_ratio_at_every_value() {
    let top = both(0.9999);
    for over in [1.0001, 1.5, 3000., 20_000.] {
        assert_eq!(both(over), top, "damping {over}");
    }
    let [a, b] = both(0.3);
    assert_eq!(a, b);
    assert_ne!(a, top[0]);
    assert_ne!(a, both(0.)[0]);
}
