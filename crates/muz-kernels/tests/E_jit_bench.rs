//! Interpreter against compiled code on three representative patches.
//!
//! Run with optimisations, or the interpreter's timing means nothing:
//!
//! ```text
//! cargo test --release -p muz-kernels --test E_jit_bench -- --ignored --nocapture
//! ```
//!
//! Every patch here takes the per-sample backend path: effects, and
//! instruments with delay lines, are never rendered by the tiled interpreter.
#![allow(non_snake_case)]

use muz_kernels::{PatchJitKernel, VoicePatchKernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::*;
use std::time::{Duration, Instant};

const RATE: u32 = 48_000;
const BLOCK: usize = 256;
const SECONDS: usize = 20;

struct Build(PatchProgram);
impl Build {
    fn op(&mut self, op: PatchOp) -> u16 {
        self.0.ops.push(op);
        (self.0.ops.len() - 1) as u16
    }
    fn k(&mut self, x: f32) -> u16 {
        self.op(PatchOp::Const(x))
    }
    fn slot(&mut self, n: u16) -> u16 {
        let slot = self.0.state_f32_slots;
        self.0.state_f32_slots += n;
        slot
    }
    fn line(&mut self) -> u16 {
        let line = self.0.delay_line_slots;
        self.0.delay_line_slots += 1;
        line
    }
    fn mul(&mut self, a: u16, b: u16) -> u16 {
        self.op(PatchOp::Mul(a, b))
    }
    fn add(&mut self, a: u16, b: u16) -> u16 {
        self.op(PatchOp::Add(a, b))
    }
    fn scaled(&mut self, a: u16, k: f32) -> u16 {
        let k = self.k(k);
        self.mul(a, k)
    }
    fn affine(&mut self, a: u16, k: f32, c: f32) -> u16 {
        let x = self.scaled(a, k);
        let c = self.k(c);
        self.add(x, c)
    }
    fn done(mut self, left: u16, right: u16) -> PatchProgram {
        self.0.out_left = left;
        self.0.out_right = right;
        self.0
    }
}

/// A stereo filter-and-drive effect: high-pass, an LFO-swept state-variable
/// low-pass, an antialiased shaper and an allpass on the right channel.
fn drive_effect() -> PatchProgram {
    use PatchOp::*;
    let mut b = Build(PatchProgram {
        is_fx: true,
        shape_tables: vec![vec![
            [-2., -1.],
            [-0.6, -0.55],
            [0., 0.],
            [0.6, 0.55],
            [2., 1.],
        ]],
        ..PatchProgram::default()
    });
    let rate = b.k(0.3);
    let state_slot = b.slot(1);
    let lfo = b.op(OscSine {
        state_slot,
        freq: rate,
    });
    let cutoff_hz = b.affine(lfo, 2500., 3500.);
    let q = b.k(2.);
    let hp = b.k(40.);
    let channel = |b: &mut Build, input: PatchOp| {
        let x = b.op(input);
        let state_slot = b.slot(1);
        let x = b.op(OnePoleHp {
            state_slot,
            input: x,
            cutoff_hz: hp,
        });
        let state_slot = b.slot(2);
        let x = b.op(FilterSvfLp {
            state_slot,
            input: x,
            cutoff_hz,
            q,
        });
        let x = b.scaled(x, 2.5);
        let state_slot = b.slot(1);
        b.op(Shape {
            state_slot,
            table_idx: 0,
            src: x,
            adaa: true,
        })
    };
    let left = channel(&mut b, AudioInL);
    let right = channel(&mut b, AudioInR);
    let freq_hz = b.k(900.);
    let state_slot = b.slot(1);
    let right = b.op(Allpass1 {
        state_slot,
        input: right,
        freq_hz,
    });
    b.done(left, right)
}

/// A plucked-string instrument: a noise burst into a feedback delay with a
/// one-pole loop filter, under an envelope.
fn plucked_string() -> PatchProgram {
    use PatchOp::*;
    let mut b = Build(PatchProgram::default());
    let state_slot = b.slot(1);
    let noise = b.op(NoiseWhite { state_slot });
    let state_slot = b.slot(4);
    let burst = b.op(EnvAdsr {
        state_slot,
        attack_s: 0.0005,
        decay_s: 0.004,
        sustain: 0.,
        release_s: 0.01,
        one_shot: false,
    });
    let excite = b.mul(noise, burst);
    let freq = b.op(NoteFreq);
    let one = b.k(1.);
    let period = b.op(Div(one, freq));
    let delay_slot = b.line();
    let back = b.op(DelayRead {
        delay_slot,
        delay_s: period,
        max_s: 0.05,
        interp: 1,
    });
    let cutoff_hz = b.k(5000.);
    let state_slot = b.slot(1);
    let loop_lp = b.op(OnePoleLp {
        state_slot,
        input: back,
        cutoff_hz,
    });
    let gain = b.scaled(loop_lp, 0.995);
    let input = b.add(excite, gain);
    let feedback = b.k(0.);
    let damping = b.k(0.);
    b.op(DelayWrite {
        delay_slot,
        input,
        feedback,
        damping,
    });
    let state_slot = b.slot(4);
    let env = b.op(EnvAdsr {
        state_slot,
        attack_s: 0.001,
        decay_s: 2.,
        sustain: 0.,
        release_s: 0.3,
        one_shot: false,
    });
    let out = b.mul(back, env);
    b.done(out, out)
}

/// A wavetable pad: two detuned table oscillators through a low-pass under
/// an envelope, into a modulated chorus delay.
fn wavetable_pad() -> PatchProgram {
    use PatchOp::*;
    let frame = |f: fn(f32) -> f32| (0..2048).map(|i| f(i as f32 / 2048.)).collect::<Vec<_>>();
    let mut b = Build(PatchProgram {
        wavetables: vec![vec![
            frame(|t| (t * std::f32::consts::TAU).sin()),
            frame(|t| 2. * t - 1.),
            frame(|t| if t < 0.4 { 0.8 } else { -0.8 }),
        ]],
        ..PatchProgram::default()
    });
    let freq = b.op(NoteFreq);
    let age = b.op(NoteAge);
    let position = b.scaled(age, 0.2);
    let warp = b.k(0.3);
    let up = b.op(DetuneRatio { cents: 7. });
    let oscillator = |b: &mut Build, freq: u16| {
        let state_slot = b.slot(1);
        b.op(Wavetable {
            state_slot,
            table_idx: 0,
            freq,
            position,
            warp_mode: 1,
            warp,
        })
    };
    let a = oscillator(&mut b, freq);
    let detuned = b.mul(freq, up);
    let c = oscillator(&mut b, detuned);
    let mixed = b.add(a, c);
    let cutoff_hz = b.k(2400.);
    let q = b.k(0.9);
    let state_slot = b.slot(2);
    let low = b.op(FilterSvfLp {
        state_slot,
        input: mixed,
        cutoff_hz,
        q,
    });
    let state_slot = b.slot(4);
    let env = b.op(EnvAdsr {
        state_slot,
        attack_s: 0.3,
        decay_s: 1.,
        sustain: 0.7,
        release_s: 1.,
        one_shot: false,
    });
    let dry = b.mul(low, env);
    let rate = b.k(0.7);
    let state_slot = b.slot(1);
    let lfo = b.op(OscTriangle {
        state_slot,
        freq: rate,
    });
    let delay_s = b.affine(lfo, 0.002, 0.008);
    let delay_slot = b.line();
    let wet = b.op(DelayRead {
        delay_slot,
        delay_s,
        max_s: 0.02,
        interp: 0,
    });
    let feedback = b.k(0.2);
    let damping = b.k(0.3);
    b.op(DelayWrite {
        delay_slot,
        input: dry,
        feedback,
        damping,
    });
    let right = b.add(dry, wet);
    b.done(dry, right)
}

fn chord(at: u32) -> Vec<GestureEvent> {
    [48., 55., 60., 64., 67., 71., 74., 79.]
        .into_iter()
        .enumerate()
        .map(|(i, pitch_midi)| GestureEvent {
            sample_offset: at,
            kind: GestureKind::NoteOn {
                voice_slot: i as u16,
                voicing_id: DefId(1),
                tone_id: DefId(i as u64 + 1),
                pitch_midi,
                velocity: 0.8,
            },
        })
        .collect()
}

// Renders the patch for `SECONDS`, replaying a chord every second, and
// returns the time spent in `process` and a checksum of the output bits.
fn time(k: &mut dyn AudioKernel) -> (Duration, u64) {
    let blocks = SECONDS * RATE as usize / BLOCK;
    let input: Vec<f32> = (0..BLOCK)
        .map(|i| ((i as f32) * 0.37).sin() * 0.5)
        .collect();
    let [mut l, mut r] = [vec![0.; BLOCK], vec![0.; BLOCK]];
    let mut spent = Duration::ZERO;
    let mut sum = 0u64;
    for n in 0..blocks {
        let frame = n * BLOCK;
        let events = if frame.is_multiple_of(RATE as usize) {
            chord(0)
        } else {
            vec![]
        };
        let start = Instant::now();
        k.process(
            TransportSlice {
                start_frame: frame as u64,
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                frames: BLOCK as u32,
            },
            &events,
            &mut AudioBlock {
                inputs: &[&input, &input],
                sidechain: &[],
                outputs: &mut [&mut l, &mut r],
                frames: BLOCK,
                sample_rate: RATE,
            },
        );
        spent += start.elapsed();
        for x in l.iter().chain(&r) {
            sum = sum.rotate_left(5) ^ u64::from(x.to_bits());
        }
    }
    (spent, sum)
}

#[test]
#[ignore = "timing; run with --release -- --ignored --nocapture"]
fn interpreter_against_compiled_code() {
    println!("{SECONDS} s at {RATE} Hz in {BLOCK}-frame blocks, eight voices for instruments");
    println!(
        "{:<16} {:>12} {:>12} {:>8}",
        "patch", "interp ms", "jit ms", "ratio"
    );
    for (name, program) in [
        ("drive effect", drive_effect()),
        ("plucked string", plucked_string()),
        ("wavetable pad", wavetable_pad()),
    ] {
        let mut interpreted = VoicePatchKernel::new(NodeId(1), RATE, program.clone()).unwrap();
        let mut compiled = PatchJitKernel::new(NodeId(1), RATE, program).unwrap();
        assert_eq!(compiled.jit_report().interpreted_ops, 0, "{name}");
        // Warm both up once, then take the faster of three runs.
        let mut best = [Duration::MAX; 2];
        let mut sums = [0; 2];
        for _ in 0..3 {
            for (i, k) in [
                &mut interpreted as &mut dyn AudioKernel,
                &mut compiled as &mut dyn AudioKernel,
            ]
            .into_iter()
            .enumerate()
            {
                k.reset(RATE);
                let (spent, sum) = time(k);
                best[i] = best[i].min(spent);
                sums[i] = sum;
            }
        }
        assert_eq!(sums[0], sums[1], "{name}: the backends disagree");
        let [a, b] = best.map(|d| d.as_secs_f64() * 1e3);
        println!("{name:<16} {a:>12.1} {b:>12.1} {:>7.2}x", a / b);
    }
}
