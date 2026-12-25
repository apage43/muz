//! Compiled patch programs against the interpreter, one `PatchOp` variant at a
//! time. Outputs and snapshots are compared bit for bit. No tolerance is needed:
//! both backends reach the same maths-library entry points and perform the same
//! float operations in the same order.
#![allow(non_snake_case)]

use muz_kernels::{PatchJitKernel, VoicePatchKernel, write_wav_stereo};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob};
use muz_types::*;
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

const RATE: u32 = 48_000;
const ID: NodeId = NodeId(3);

/// Every `PatchOp` variant. A new variant fails to compile here until it is
/// named, and `every_variant_matches_the_interpreter` then fails until a case
/// exercises it.
fn variant(op: &PatchOp) -> &'static str {
    use PatchOp::*;
    match op {
        Const(_) => "Const",
        Param(_) => "Param",
        NoteFreq => "NoteFreq",
        NoteVelocity => "NoteVelocity",
        NoteGate => "NoteGate",
        DetuneRatio { .. } => "DetuneRatio",
        Add(..) => "Add",
        Sub(..) => "Sub",
        Mul(..) => "Mul",
        Div(..) => "Div",
        Pow(..) => "Pow",
        Tanh(_) => "Tanh",
        Clip { .. } => "Clip",
        OscSine { .. } => "OscSine",
        OscSaw { .. } => "OscSaw",
        OscSquare { .. } => "OscSquare",
        OscTriangle { .. } => "OscTriangle",
        NoiseWhite { .. } => "NoiseWhite",
        FilterSvfLp { .. } => "FilterSvfLp",
        FilterSvfHp { .. } => "FilterSvfHp",
        FilterSvfBp { .. } => "FilterSvfBp",
        OnePoleLp { .. } => "OnePoleLp",
        EnvAdsr { .. } => "EnvAdsr",
        WaveguideString { .. } => "WaveguideString",
        AudioInL => "AudioInL",
        AudioInR => "AudioInR",
        TargetFreq => "TargetFreq",
        NoteAge => "NoteAge",
        SongBeats => "SongBeats",
        SongSeconds => "SongSeconds",
        Tempo => "Tempo",
        SampleRate => "SampleRate",
        KeysHeld { .. } => "KeysHeld",
        NoteExpr { .. } => "NoteExpr",
        Osc { .. } => "Osc",
        Wavetable { .. } => "Wavetable",
        Shape { .. } => "Shape",
        BowJunction { .. } => "BowJunction",
        Resonator { .. } => "Resonator",
        DelayRead { .. } => "DelayRead",
        DelayWrite { .. } => "DelayWrite",
        OnePoleHp { .. } => "OnePoleHp",
        Allpass1 { .. } => "Allpass1",
        FilterNotch { .. } => "FilterNotch",
        Mseg { .. } => "Mseg",
        Slew { .. } => "Slew",
        Hold { .. } => "Hold",
        Clamp { .. } => "Clamp",
        Abs(_) => "Abs",
        Recip(_) => "Recip",
        Exp2(_) => "Exp2",
        Log2(_) => "Log2",
        Sqrt(_) => "Sqrt",
        ZoneReader { .. } => "ZoneReader",
    }
}
const VARIANTS: usize = 54;

struct Build {
    p: PatchProgram,
}
impl Build {
    fn op(&mut self, op: PatchOp) -> u16 {
        self.p.ops.push(op);
        (self.p.ops.len() - 1) as u16
    }
    fn k(&mut self, x: f32) -> u16 {
        self.op(PatchOp::Const(x))
    }
    fn slot(&mut self, n: u16) -> u16 {
        let slot = self.p.state_f32_slots;
        self.p.state_f32_slots += n;
        slot
    }
    fn line(&mut self) -> u16 {
        let line = self.p.delay_line_slots;
        self.p.delay_line_slots += 1;
        line
    }
    fn add(&mut self, a: u16, b: u16) -> u16 {
        self.op(PatchOp::Add(a, b))
    }
    fn mul(&mut self, a: u16, b: u16) -> u16 {
        self.op(PatchOp::Mul(a, b))
    }
    fn scaled(&mut self, a: u16, k: f32) -> u16 {
        let k = self.k(k);
        self.mul(a, k)
    }
    // `a * k + c`
    fn affine(&mut self, a: u16, k: f32, c: f32) -> u16 {
        let x = self.scaled(a, k);
        let c = self.k(c);
        self.add(x, c)
    }
    fn param(&mut self, i: u16) -> u16 {
        self.op(PatchOp::Param(ParamIdx(i)))
    }
    fn sine(&mut self, freq: u16) -> u16 {
        let state_slot = self.slot(1);
        self.op(PatchOp::OscSine { state_slot, freq })
    }
}

struct Case {
    name: String,
    program: PatchProgram,
}

// The right output carries the exact bits of the left through a `Hold` that
// samples every frame: mixing a voice into the output loses the sign of a
// zero, and a snapshot of the held value does not.
fn finish(name: &str, mut b: Build, out: u16) -> Case {
    let rate = b.op(PatchOp::SampleRate);
    let state_slot = b.slot(1);
    let held = b.op(PatchOp::Hold {
        state_slot,
        input: out,
        rate_hz: rate,
    });
    b.p.out_left = out;
    b.p.out_right = held;
    Case {
        name: name.to_owned(),
        program: b.p,
    }
}
fn fx(name: &str, f: impl FnOnce(&mut Build, u16, u16) -> u16) -> Case {
    let mut b = Build {
        p: PatchProgram {
            is_fx: true,
            ..PatchProgram::default()
        },
    };
    let x = b.op(PatchOp::AudioInL);
    let y = b.op(PatchOp::AudioInR);
    let out = f(&mut b, x, y);
    finish(name, b, out)
}
fn voice(name: &str, f: impl FnOnce(&mut Build) -> u16) -> Case {
    let mut b = Build {
        p: PatchProgram::default(),
    };
    let out = f(&mut b);
    finish(name, b, out)
}

fn cases(dir: &Path) -> Vec<Case> {
    use PatchOp::*;
    let mut all = vec![
        fx("const", |b, _, _| b.k(-0.0)),
        fx("param", |b, x, _| {
            let (p, q) = (b.param(0), b.param(1));
            let scaled = b.mul(q, x);
            b.add(p, scaled)
        }),
        fx("detune", |b, x, _| {
            let up = b.op(DetuneRatio { cents: 7. });
            let down = b.op(DetuneRatio { cents: -1200. });
            let near = b.op(DetuneRatio { cents: 0.013 });
            let x = b.mul(x, up);
            let y = b.mul(down, near);
            b.add(x, y)
        }),
        fx("audio_in", |b, x, y| b.op(Sub(x, y))),
        fx("add", |b, x, y| b.op(Add(x, y))),
        fx("sub", |b, x, y| b.op(Sub(x, y))),
        fx("mul", |b, x, y| b.op(Mul(x, y))),
        fx("div", |b, x, y| b.op(Div(x, y))),
        fx("pow", |b, x, y| b.op(Pow(x, y))),
        fx("abs", |b, x, _| b.op(Abs(x))),
        fx("tanh", |b, x, _| b.op(Tanh(x))),
        fx("recip", |b, x, _| b.op(Recip(x))),
        fx("exp2", |b, x, _| b.op(Exp2(x))),
        fx("log2", |b, x, _| b.op(Log2(x))),
        fx("sqrt", |b, x, _| b.op(Sqrt(x))),
        fx("clip", |b, x, _| {
            b.op(Clip {
                src: x,
                min: -0.25,
                max: 0.5,
            })
        }),
        fx("clip_point", |b, x, _| {
            b.op(Clip {
                src: x,
                min: 0.1,
                max: 0.1,
            })
        }),
        fx("clip_zero", |b, x, _| {
            b.op(Clip {
                src: x,
                min: -0.0,
                max: 0.0,
            })
        }),
        fx("clamp", |b, x, y| {
            let max = b.affine(y, -0.5, 0.1);
            b.op(Clamp {
                src: x,
                min: y,
                max,
            })
        }),
        // Bounds that are zeros of either sign, where `min` and `max` are open.
        fx("clamp_zero", |b, x, y| {
            let min = b.scaled(y, 0.);
            let max = b.scaled(x, 0.);
            b.op(Clamp { src: x, min, max })
        }),
        fx("sample_rate", |b, x, _| {
            let rate = b.op(SampleRate);
            b.mul(rate, x)
        }),
        fx("tempo", |b, x, _| {
            let tempo = b.op(Tempo);
            b.add(tempo, x)
        }),
        fx("song_beats", |b, x, _| {
            let beats = b.op(SongBeats);
            b.add(beats, x)
        }),
        fx("song_seconds", |b, x, _| {
            let seconds = b.op(SongSeconds);
            b.add(seconds, x)
        }),
        voice("note_freq", |b| {
            let freq = b.op(NoteFreq);
            b.scaled(freq, 0.001)
        }),
        voice("note_velocity", |b| b.op(NoteVelocity)),
        voice("note_gate", |b| b.op(NoteGate)),
        voice("target_freq", |b| {
            let (target, freq) = (b.op(TargetFreq), b.op(NoteFreq));
            let x = b.op(Sub(target, freq));
            b.scaled(x, 0.01)
        }),
        voice("note_age", |b| b.op(NoteAge)),
        voice("keys_held", |b| {
            let near = b.op(KeysHeld { gap_s: 0.005 });
            let far = b.op(KeysHeld { gap_s: 10. });
            let x = b.scaled(far, 0.125);
            b.add(near, x)
        }),
        voice("noise", |b| {
            let (first, second) = (b.slot(1), b.slot(1));
            let x = b.op(NoiseWhite { state_slot: first });
            let y = b.op(NoiseWhite { state_slot: second });
            b.mul(x, y)
        }),
    ];
    for slot in 0..=8 {
        all.push(voice(&format!("note_expr_{slot}"), |b| {
            b.op(NoteExpr { slot })
        }));
    }

    // Envelopes, each multiplied into a tone so that the voice mix moves too.
    let adsr = [
        ("adsr", [0.002, 0.004, 0.6, 0.003], false),
        ("adsr_instant", [0., 0.0005, 0.2, 0.001], false),
        ("adsr_one_shot", [0.001, 0.003, 0., 0.5], true),
        ("adsr_clamped", [100., 0., 2., 0.], false),
        ("adsr_slow", [0.5, 2., 0.5, 0.2], false),
    ];
    for (name, [attack_s, decay_s, sustain, release_s], one_shot) in adsr {
        all.push(voice(name, |b| {
            let state_slot = b.slot(4);
            let env = b.op(EnvAdsr {
                state_slot,
                attack_s,
                decay_s,
                sustain,
                release_s,
                one_shot,
            });
            let freq = b.op(NoteFreq);
            let tone = b.sine(freq);
            let x = b.mul(env, tone);
            b.add(x, env)
        }));
    }
    let attack = vec![
        (0.002, 1., 0.),
        (0., 0.5, 0.),
        (0.003, 0.8, 1.),
        (0.002, 0.3, 2.),
    ];
    let release = vec![(0.004, 0.1, 2.), (0., 0.2, 1.), (0.001, 0., 0.)];
    let odd = vec![
        (f32::NAN, 0.4, f32::NAN),
        (-1., 0.7, -3.),
        (0.00001, 0.9, 7.4),
        (0.0015, -0.6, 1.4),
        (0.0000104, 0.2, 2.),
    ];
    let msegs = [
        ("mseg", attack.clone(), release.clone(), 0.3, false),
        ("mseg_one_shot", attack.clone(), release.clone(), 0.3, true),
        ("mseg_empty", vec![], vec![], 0.45, false),
        ("mseg_no_release", attack.clone(), vec![], -0.2, false),
        (
            "mseg_long",
            vec![(0.5, 1., 1.)],
            vec![(0.5, 0., 2.)],
            0.6,
            false,
        ),
        ("mseg_odd", odd.clone(), odd, 0.1, false),
    ];
    for (name, attack, release, sustain, one_shot) in msegs {
        all.push(voice(name, |b| {
            let state_slot = b.slot(1);
            b.op(Mseg {
                state_slot,
                attack,
                release,
                sustain,
                one_shot,
            })
        }));
    }

    // Oscillators at a note's frequency, and at frequencies from below zero to
    // beyond the Nyquist limit.
    for wild in [false, true] {
        let name = |name: &str| format!("{}{name}", if wild { "wild_" } else { "" });
        let make = |name: &str, f: &dyn Fn(&mut Build, u16, u16, u16) -> u16| {
            if wild {
                fx(name, |b, x, y| {
                    let freq = b.scaled(y, 30_000.);
                    f(b, freq, x, y)
                })
            } else {
                voice(name, |b| {
                    let freq = b.op(NoteFreq);
                    let ratio = b.op(DetuneRatio { cents: 9. });
                    let freq = b.mul(freq, ratio);
                    let lfo = b.k(310.);
                    let x = b.sine(lfo);
                    let y = b.param(1);
                    f(b, freq, x, y)
                })
            }
        };
        all.push(make(&name("osc_sine"), &|b, freq, _, _| b.sine(freq)));
        all.push(make(&name("osc_saw"), &|b, freq, _, _| {
            let state_slot = b.slot(1);
            b.op(OscSaw { state_slot, freq })
        }));
        all.push(make(&name("osc_square"), &|b, freq, x, _| {
            let state_slot = b.slot(1);
            let duty = b.affine(x, 0.6, 0.5);
            b.op(OscSquare {
                state_slot,
                freq,
                duty,
            })
        }));
        all.push(make(&name("osc_triangle"), &|b, freq, _, _| {
            let state_slot = b.slot(1);
            b.op(OscTriangle { state_slot, freq })
        }));
        for waveform in 0..=3 {
            all.push(make(&name(&format!("osc_{waveform}")), &|b, freq, x, y| {
                let state_slot = b.slot(1);
                let duty = b.affine(y, 0.7, 0.4);
                let fm = b.scaled(x, 400.);
                let phase = b.scaled(x, if wild { 1e7 } else { 1.7 });
                b.op(Osc {
                    state_slot,
                    waveform,
                    freq,
                    duty,
                    fm,
                    phase,
                })
            }));
        }
    }

    // Filters and smoothers with controls that sweep through and past their ranges.
    all.extend([
        fx("one_pole_lp", |b, x, y| {
            let state_slot = b.slot(1);
            let cutoff_hz = b.scaled(y, 30_000.);
            b.op(OnePoleLp {
                state_slot,
                input: x,
                cutoff_hz,
            })
        }),
        fx("one_pole_hp", |b, x, y| {
            let state_slot = b.slot(1);
            let cutoff_hz = b.scaled(y, 30_000.);
            b.op(OnePoleHp {
                state_slot,
                input: x,
                cutoff_hz,
            })
        }),
        fx("allpass1", |b, x, y| {
            let state_slot = b.slot(1);
            let freq_hz = b.scaled(y, 30_000.);
            b.op(Allpass1 {
                state_slot,
                input: x,
                freq_hz,
            })
        }),
        fx("notch", |b, x, y| {
            let state_slot = b.slot(1);
            let cutoff_hz = b.scaled(y, 26_000.);
            let q = b.affine(x, 20., 8.);
            b.op(FilterNotch {
                state_slot,
                input: x,
                cutoff_hz,
                q,
            })
        }),
        fx("slew", |b, x, y| {
            let state_slot = b.slot(1);
            let up = b.op(Abs(y));
            let rise_s = b.scaled(up, 0.002);
            let fall_s = b.scaled(y, 0.001);
            b.op(Slew {
                state_slot,
                input: x,
                rise_s,
                fall_s,
            })
        }),
        fx("hold", |b, x, y| {
            let state_slot = b.slot(1);
            let rate_hz = b.scaled(y, 60_000.);
            b.op(Hold {
                state_slot,
                input: x,
                rate_hz,
            })
        }),
        fx("resonator", |b, x, y| {
            let state_slot = b.slot(1);
            let input = b.scaled(x, 0.01);
            let freq_hz = b.scaled(y, 26_000.);
            let decay_s = b.scaled(x, 0.05);
            b.op(Resonator {
                state_slot,
                input,
                freq_hz,
                decay_s,
            })
        }),
        fx("resonator_fixed", |b, x, _| {
            let state_slot = b.slot(1);
            let freq_hz = b.k(733.);
            let decay_s = b.k(0.01);
            b.op(Resonator {
                state_slot,
                input: x,
                freq_hz,
                decay_s,
            })
        }),
    ]);
    for mode in 0..3 {
        for fixed in [false, true] {
            let name = format!("svf_{mode}{}", if fixed { "_fixed" } else { "" });
            all.push(fx(&name, |b, x, y| {
                let state_slot = b.slot(2);
                let (cutoff_hz, q) = if fixed {
                    (b.k(1800.), b.k(4.))
                } else {
                    (b.scaled(y, 26_000.), b.affine(y, 20., 8.))
                };
                let input = x;
                b.op(match mode {
                    0 => FilterSvfLp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    1 => FilterSvfHp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    _ => FilterSvfBp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                })
            }));
        }
    }

    // Shaper tables: a few points, many points (deeper bisection), points
    // that are dropped or merged, a lone point and no usable point at all.
    let many: Vec<[f32; 2]> = (0..97)
        .map(|k| {
            let x = k as f32 / 12. - 4.;
            [x, (x * 1.7).sin() * 0.8]
        })
        .collect();
    let tables = [
        ("", vec![[-1., -0.8], [-0.2, -0.5], [0.3, 0.6], [1., 0.9]]),
        ("_many", many),
        (
            "_ragged",
            vec![
                [0.5, 0.2],
                [f32::NAN, 1.],
                [-0.5, -0.4],
                [0.5, 0.9],
                [f32::INFINITY, 0.],
                [-3., 0.1],
            ],
        ),
        ("_point", vec![[0.25, -0.3]]),
        ("_empty", vec![[f32::NAN, f32::NAN]]),
    ];
    for (suffix, points) in tables {
        for adaa in [false, true] {
            let name = format!("shape{suffix}{}", if adaa { "_adaa" } else { "" });
            all.push(fx(&name, |b, x, y| {
                b.p.shape_tables = vec![vec![[0., 0.]], points.clone()];
                let state_slot = b.slot(1);
                // Inputs past the table's ends, and steps that cross the ADAA
                // threshold in both directions.
                let src = b.scaled(x, 3.);
                let slow = b.scaled(y, 1e-6);
                let src = b.add(src, slow);
                let shaped = b.op(Shape {
                    state_slot,
                    table_idx: 1,
                    src,
                    adaa,
                });
                b.op(Tanh(shaped))
            }));
        }
    }
    all.push(fx("bow", |b, x, y| {
        let state_slot = b.slot(1);
        let v_bow = b.k(0.3);
        let force = b.op(Abs(y));
        let v_hr = b.scaled(y, 0.1);
        let z_eff = b.k(0.5);
        let f = b.op(BowJunction {
            state_slot,
            v_h: x,
            v_bow,
            force,
            v_hr,
            z_eff,
            mu_s: 0.8,
            mu_d: 0.3,
            v0: 0.1,
            noise: 0.2,
        });
        b.scaled(f, 0.5)
    }));
    // Bowing at playing levels, where the junction alternates between sticking
    // and slipping and the friction noise matters.
    // A wide `v0` also reaches the slipping root taken when `p > 0`.
    for v0 in [0.02, 0.5] {
        all.push(fx(&format!("bow_slip_{v0}"), |b, x, y| {
            let state_slot = b.slot(1);
            let v_h = b.scaled(x, 0.4);
            let v_bow = b.affine(y, 0.1, 0.2);
            let force = b.affine(y, 0.35, 0.3);
            let v_hr = b.scaled(x, -0.15);
            let z_eff = b.affine(x, 0.2, 0.8);
            let f = b.op(BowJunction {
                state_slot,
                v_h,
                v_bow,
                force,
                v_hr,
                z_eff,
                mu_s: 1.2,
                mu_d: 0.35,
                v0,
                noise: 0.4,
            });
            b.scaled(f, 0.5)
        }));
    }
    // Friction constants out of range on every side.
    all.push(fx("bow_clamped", |b, x, y| {
        let state_slot = b.slot(1);
        let v_bow = b.k(0.05);
        let force = b.op(Abs(y));
        let z_eff = b.scaled(y, 1e5);
        let f = b.op(BowJunction {
            state_slot,
            v_h: x,
            v_bow,
            force,
            v_hr: x,
            z_eff,
            mu_s: -3.,
            mu_d: 40.,
            v0: 1e6,
            noise: 9.,
        });
        b.scaled(f, 0.5)
    }));
    for interp in 0..=2 {
        // Damping beyond one is clamped like any other out-of-range ratio.
        for over in [false, true] {
            let name = format!("delay_{interp}{}", if over { "_over" } else { "" });
            all.push(fx(&name, |b, x, y| {
                let delay_slot = b.line();
                let span = b.op(Abs(y));
                let delay_s = b.affine(span, 0.004, 0.0001);
                let read = b.op(DelayRead {
                    delay_slot,
                    delay_s,
                    max_s: 0.01,
                    interp,
                });
                let feedback = b.k(0.5);
                let damping = b.k(if over { 3000. } else { 0.2 });
                let input = b.scaled(x, 0.5);
                let written = b.op(DelayWrite {
                    delay_slot,
                    input,
                    feedback,
                    damping,
                });
                b.add(read, written)
            }));
        }
    }
    // Delays of one to two samples, where the allpass reads fall back to linear.
    for interp in 0..=2 {
        all.push(fx(&format!("delay_short_{interp}"), |b, x, y| {
            let delay_slot = b.line();
            let span = b.op(Abs(y));
            let delay_s = b.affine(span, 1. / RATE as f32, 1. / RATE as f32);
            let read = b.op(DelayRead {
                delay_slot,
                delay_s,
                max_s: 0.0001,
                interp,
            });
            let feedback = b.k(-0.7);
            let damping = b.k(0.1);
            let written = b.op(DelayWrite {
                delay_slot,
                input: x,
                feedback,
                damping,
            });
            b.add(read, written)
        }));
    }
    // Strings tuned to a whole number of samples, and swept through and past
    // the line's range.
    for sweep in [false, true] {
        all.push(fx(
            if sweep {
                "string_sweep"
            } else {
                "string_whole"
            },
            |b, x, y| {
                let delay_slot = b.line();
                let excite = b.scaled(x, 0.1);
                let freq_hz = if sweep { b.scaled(y, 6000.) } else { b.k(480.) };
                let feedback = b.affine(y, 0.2, 0.9);
                let damping = b.op(Abs(x));
                b.op(WaveguideString {
                    delay_slot,
                    excite,
                    freq_hz,
                    feedback,
                    damping,
                })
            },
        ));
    }
    // A write that reads a later register, resolved through a feedback edge.
    all.push(fx("delay_feedback_edge", |b, x, _| {
        let (read_line, write_line) = (b.line(), b.line());
        let delay_s = b.k(4. / RATE as f32);
        let feedback = b.k(0.5);
        let damping = b.k(0.);
        let read = b.op(DelayRead {
            delay_slot: read_line,
            delay_s,
            max_s: 0.01,
            interp: 0,
        });
        let later = b.p.ops.len() as u16 + 1;
        let write = b.op(DelayWrite {
            delay_slot: write_line,
            input: later,
            feedback,
            damping,
        });
        let sum = b.add(x, damping);
        assert_eq!(sum, later);
        b.p.feedback_edges = vec![(read, write)];
        b.add(read, write)
    }));
    all.push(voice("waveguide", |b| {
        let delay_slot = b.line();
        let state_slot = b.slot(1);
        let noise = b.op(NoiseWhite { state_slot });
        let gate = b.op(NoteGate);
        let excite = b.mul(noise, gate);
        let freq_hz = b.op(NoteFreq);
        let feedback = b.k(0.98);
        let damping = b.param(1);
        b.op(WaveguideString {
            delay_slot,
            excite,
            freq_hz,
            feedback,
            damping,
        })
    }));
    // Inputs that land exactly on a point whose value is a negative zero, so a
    // backend that interpolated there would return a positive zero.
    all.push(fx("shape_on_point", |b, x, _| {
        b.p.shape_tables = vec![vec![[-1., 0.5], [0., -0.], [1., 0.5]]];
        let state_slot = b.slot(1);
        // Zeros of the input's sign.
        let src = b.scaled(x, 0.);
        b.op(Shape {
            state_slot,
            table_idx: 0,
            src,
            adaa: false,
        })
    }));
    // Long frames give every band its own cycle, so band blending runs; a
    // moving position reads between frames.
    let long = |f: fn(f32) -> f32| (0..2048).map(|i| f(i as f32 / 2048.)).collect::<Vec<_>>();
    for warp_mode in [0, 1, 3] {
        all.push(voice(&format!("wavetable_long_{warp_mode}"), |b| {
            b.p.wavetables = vec![
                vec![],
                vec![
                    long(|t| if t < 0.5 { 1. } else { -1. }),
                    long(|t| 2. * t - 1.),
                    long(|t| (t * 37.).sin() * 0.7),
                ],
                vec![long(|t| (t * std::f32::consts::TAU).sin())],
            ];
            let freq = b.op(NoteFreq);
            let freq = b.scaled(freq, 3.);
            let age = b.op(NoteAge);
            let position = b.scaled(age, 40.);
            let warp = b.param(0);
            let read = |b: &mut Build, table_idx| {
                let state_slot = b.slot(1);
                b.op(Wavetable {
                    state_slot,
                    table_idx,
                    freq,
                    position,
                    warp_mode,
                    warp,
                })
            };
            let wide = read(b, 1);
            let lone = read(b, 2);
            let empty = read(b, 0);
            let x = b.add(wide, lone);
            b.add(x, empty)
        }));
    }
    // An effect's input drives the phase step, warp and position directly,
    // including non-finite values.
    for warp_mode in 0..=4 {
        all.push(fx(&format!("wavetable_fx_{warp_mode}"), |b, x, y| {
            b.p.wavetables = vec![vec![
                long(|t| (t * std::f32::consts::TAU).sin()),
                long(|t| 2. * t - 1.),
            ]];
            let state_slot = b.slot(1);
            let freq = b.affine(x, 12_000., 6000.);
            let warp = b.scaled(y, 20.);
            let position = b.affine(y, 0.8, 0.5);
            b.op(Wavetable {
                state_slot,
                table_idx: 0,
                freq,
                position,
                warp_mode,
                warp,
            })
        }));
    }
    for warp_mode in 0..=4 {
        all.push(voice(&format!("wavetable_{warp_mode}"), |b| {
            let frame = |f: fn(f32) -> f32| (0..64).map(|i| f(i as f32 / 64.)).collect::<Vec<_>>();
            b.p.wavetables = vec![vec![
                frame(|t| (t * std::f32::consts::TAU).sin()),
                frame(|t| 2. * t - 1.),
                frame(|t| if t < 0.3 { 1. } else { -0.5 }),
            ]];
            let state_slot = b.slot(1);
            let freq = b.op(NoteFreq);
            let (position, warp) = (b.param(1), b.param(0));
            b.op(Wavetable {
                state_slot,
                table_idx: 0,
                freq,
                position,
                warp_mode,
                warp,
            })
        }));
    }
    let path = dir.join("zone.wav");
    let left: Vec<_> = (0..3000).map(|i| unit(mix(i))).collect();
    let right: Vec<_> = left.iter().map(|&x| 0.5 - x).collect();
    write_wav_stereo(&path, RATE, &left, &right).unwrap();
    all.push(voice("zone", |b| {
        b.p.sample_zones = vec![SampleZoneSpec {
            path: path.to_string_lossy().into_owned(),
            loop_bounds_s: Some((0.01, 0.03)),
            ..SampleZoneSpec::default()
        }];
        let speed = b.affine_param(0);
        let readers = [0, 1, 2].map(|channel| {
            let state_slot = b.slot(1);
            b.op(ZoneReader {
                state_slot,
                first_zone: 0,
                zone_count: 1,
                channel,
                speed,
            })
        });
        let x = b.add(readers[0], readers[1]);
        b.add(x, readers[2])
    }));

    // Whole voices and effects, also under each oversampling factor.
    let mut chains = vec![];
    for oversample in [0, 2, 4] {
        let mut chain = voice(&format!("voice_chain_x{oversample}"), |b| {
            let freq = b.op(NoteFreq);
            let (saw, square, env) = (b.slot(1), b.slot(1), b.slot(4));
            let duty = b.param(1);
            let a = b.op(OscSaw {
                state_slot: saw,
                freq,
            });
            let c = b.op(OscSquare {
                state_slot: square,
                freq,
                duty,
            });
            let mixed = b.add(a, c);
            let env = b.op(EnvAdsr {
                state_slot: env,
                attack_s: 0.002,
                decay_s: 0.01,
                sustain: 0.5,
                release_s: 0.004,
                one_shot: false,
            });
            let sweep = b.param(0);
            let sweep = b.mul(sweep, env);
            let cutoff_hz = b.affine(sweep, 9000., 150.);
            let q = b.k(3.);
            let state_slot = b.slot(2);
            let low = b.op(FilterSvfLp {
                state_slot,
                input: mixed,
                cutoff_hz,
                q,
            });
            let driven = b.scaled(low, 2.5);
            let soft = b.op(Tanh(driven));
            let velocity = b.op(NoteVelocity);
            let level = b.mul(env, velocity);
            b.mul(soft, level)
        });
        chain.program.oversample = oversample;
        chains.push(chain);
        let mut chain = fx(&format!("fx_chain_x{oversample}"), |b, x, y| {
            let state_slot = b.slot(1);
            let cutoff_hz = b.k(5000.);
            let smooth = b.op(OnePoleLp {
                state_slot,
                input: x,
                cutoff_hz,
            });
            let state_slot = b.slot(1);
            let rate = b.k(2.);
            let lfo = b.op(OscTriangle {
                state_slot,
                freq: rate,
            });
            let cutoff_hz = b.affine(lfo, 2000., 2500.);
            let q = b.k(1.5);
            let state_slot = b.slot(2);
            let band = b.op(FilterSvfBp {
                state_slot,
                input: smooth,
                cutoff_hz,
                q,
            });
            let side = b.scaled(y, 0.25);
            let sum = b.add(band, side);
            b.op(Clip {
                src: sum,
                min: -0.9,
                max: 0.9,
            })
        });
        chain.program.oversample = oversample;
        chains.push(chain);
    }
    all.extend(chains);
    all
}

impl Build {
    // A playback speed around one that the script's parameter ramp moves.
    fn affine_param(&mut self, i: u16) -> u16 {
        let p = self.param(i);
        self.affine(p, 0.5, 0.75)
    }
}

fn mix(mut x: u32) -> u32 {
    x = x.wrapping_add(0x9e37_79b9);
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}
fn unit(h: u32) -> f32 {
    (h as i32) as f32 / 2_147_483_648.
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Signal {
    /// Audio-range values with exact zeros of both signs, ones and subnormals.
    Tame,
    /// Finite values from 1e-30 to 1e12.
    Wide,
    /// `Wide` with infinities, NaNs and the largest finite values.
    Hostile,
}
fn sample(signal: Signal, frame: usize, channel: usize) -> f32 {
    const EXACT: [f32; 8] = [0., -0., 1., -1., 0.5, f32::MIN_POSITIVE, 1e-40, -1e-30];
    let wild = [
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        -f32::NAN,
        f32::MAX,
        f32::MIN,
    ];
    let h = mix(frame as u32 * 2 + channel as u32);
    let pick = mix(h);
    if signal == Signal::Hostile && pick.is_multiple_of(13) {
        return wild[(pick / 13) as usize % wild.len()];
    }
    if pick.is_multiple_of(17) {
        return EXACT[(pick / 17) as usize % EXACT.len()];
    }
    match signal {
        Signal::Tame => unit(h),
        _ => unit(h) * 10f32.powi((pick % 43) as i32 - 30),
    }
}

trait Kernel: AudioKernel + SnapshotBlob {}
impl<T: AudioKernel + SnapshotBlob> Kernel for T {}

fn snapshot(k: &dyn Kernel, rate: u32) -> Vec<u8> {
    let mut bytes = vec![0; k.snapshot_byte_len()];
    assert_eq!(k.write_snapshot(rate, &mut bytes), Ok(bytes.len()));
    bytes
}

struct Pair {
    name: String,
    interpreted: VoicePatchKernel,
    compiled: PatchJitKernel,
    rate: u32,
    frame: usize,
    // Large snapshots (sixteen voices of delay memory) are compared less often.
    stride: usize,
    blocks: usize,
}
impl Pair {
    fn new(case: &Case) -> Self {
        let interpreted = VoicePatchKernel::new(ID, RATE, case.program.clone())
            .unwrap_or_else(|e| panic!("{}: {e:?}", case.name));
        let compiled = PatchJitKernel::new(ID, RATE, case.program.clone())
            .unwrap_or_else(|e| panic!("{}: {e:?}", case.name));
        let stride = interpreted.snapshot_byte_len() / 16_384 + 1;
        Self {
            name: case.name.clone(),
            interpreted,
            compiled,
            rate: RATE,
            frame: 0,
            stride,
            blocks: 0,
        }
    }

    // Renders `n` frames through both kernels. `state` also compares snapshots.
    fn run(&mut self, n: usize, signal: Signal, events: &[GestureEvent], state: bool) {
        let x: [Vec<f32>; 2] =
            [0, 1].map(|ch| (0..n).map(|i| sample(signal, self.frame + i, ch)).collect());
        let expected = render(&mut self.interpreted, self.rate, self.frame, &x, events);
        let found = render(&mut self.compiled, self.rate, self.frame, &x, events);
        if let Some(at) = (0..expected.len()).find(|&i| expected[i] != found[i]) {
            panic!(
                "{}: {signal:?} frame {} channel {}: interpreted {:?} ({:#010x}), compiled {:?} ({:#010x})",
                self.name,
                self.frame + at % n,
                at / n,
                f32::from_bits(expected[at]),
                expected[at],
                f32::from_bits(found[at]),
                found[at],
            );
        }
        self.frame += n;
        self.blocks += 1;
        if state && self.blocks.is_multiple_of(self.stride) {
            self.same_state(signal);
        }
    }

    fn same_state(&self, signal: Signal) {
        let a = snapshot(&self.interpreted, self.rate);
        let b = snapshot(&self.compiled, self.rate);
        if let Some(at) = (0..a.len().max(b.len())).find(|&i| a.get(i) != b.get(i)) {
            panic!(
                "{}: {signal:?} snapshots differ after frame {} at byte {at} of {}",
                self.name,
                self.frame,
                a.len(),
            );
        }
    }

    // Each kernel continues from the other's snapshot.
    fn swap(&mut self) {
        let a = snapshot(&self.interpreted, self.rate);
        let b = snapshot(&self.compiled, self.rate);
        assert_eq!(a, b, "{}: snapshots differ before a swap", self.name);
        self.interpreted.read_snapshot(self.rate, &b).unwrap();
        self.compiled.read_snapshot(self.rate, &a).unwrap();
    }

    fn reset(&mut self, rate: u32) {
        self.rate = rate;
        self.frame = 0;
        self.interpreted.reset(rate);
        self.compiled.reset(rate);
        self.same_state(Signal::Tame);
    }
}

// Both channels of one block as bit patterns, left then right.
fn render(
    k: &mut dyn Kernel,
    rate: u32,
    frame: usize,
    x: &[Vec<f32>; 2],
    events: &[GestureEvent],
) -> Vec<u32> {
    let n = x[0].len();
    let ticks = |frames: usize| ScoreTick((2 * CANONICAL_PPQ * frames as i64) / i64::from(rate));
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
            inputs: &[&x[0], &x[1]],
            sidechain: &[],
            outputs: &mut [&mut l, &mut r],
            frames: n,
        },
    );
    l.into_iter().chain(r).map(f32::to_bits).collect()
}

fn at(sample_offset: usize, kind: GestureKind) -> GestureEvent {
    GestureEvent {
        sample_offset: sample_offset as u32,
        kind,
    }
}
fn on(voice_slot: u16, tone: u64, pitch_midi: f64, velocity: f32) -> GestureKind {
    GestureKind::NoteOn {
        voice_slot,
        voicing_id: DefId(1),
        tone_id: DefId(tone),
        pitch_midi,
        velocity,
    }
}
fn off(voice_slot: u16, tone: u64) -> GestureKind {
    GestureKind::NoteOff {
        voice_slot,
        tone_id: DefId(tone),
        release_velocity: 0.,
    }
}
fn expression(voice_slot: u16, slot: u16, value: f32) -> GestureKind {
    GestureKind::VoiceExpression {
        voice_slot,
        param: ParamIdx(slot),
        value,
    }
}
fn set(param: u16, value: f32) -> GestureKind {
    GestureKind::ParamSet {
        param: ParamIdx(param),
        value,
    }
}
fn ramp(param: u16, target: f32, duration_frames: u32) -> GestureKind {
    GestureKind::ParamLinearRamp {
        param: ParamIdx(param),
        target,
        duration_frames,
    }
}

// An effect has one voice whose gate is always open, so its inputs do the work.
fn drive_effect(case: &Case) {
    let mut pair = Pair::new(case);
    pair.run(
        1,
        Signal::Tame,
        &[at(0, set(0, 0.6)), at(0, set(1, -0.3))],
        true,
    );
    for _ in 0..239 {
        pair.run(1, Signal::Tame, &[], true);
    }
    pair.swap();
    pair.run(1, Signal::Wide, &[at(0, ramp(0, 2., 90))], true);
    for _ in 0..159 {
        pair.run(1, Signal::Wide, &[], true);
    }
    pair.run(37, Signal::Tame, &[], true);
    pair.run(256, Signal::Wide, &[], true);
    // Long enough for the longest delay and string lines to wrap.
    pair.run(4400, Signal::Tame, &[], true);
    pair.swap();
    // With infinities and NaNs among the inputs the outputs still agree bit
    // for bit. Snapshots are not compared here: when an operation meets two
    // different NaNs the payload it keeps depends on operand order, which
    // neither backend defines.
    for _ in 0..120 {
        pair.run(1, Signal::Hostile, &[], false);
    }
    // A reset clears every NaN, and the state is identical again.
    pair.reset(44_100);
    pair.run(1, Signal::Tame, &[at(0, on(0, 9, 52.5, 0.7))], true);
    for _ in 0..120 {
        pair.run(1, Signal::Tame, &[], true);
    }
    pair.run(64, Signal::Wide, &[], true);
    pair.swap();
    pair.run(19, Signal::Tame, &[], true);
}

fn script() -> Vec<(usize, GestureKind)> {
    use GestureKind::*;
    vec![
        (0, set(0, 0.7)),
        (0, set(1, 0.3)),
        (3, on(0, 1, 57.3, 0.8)),
        (4, expression(0, 5, 0.25)),
        (4, expression(0, 2, 0.9)),
        (4, expression(0, 1, -0.4)),
        (4, expression(0, 3, 0.6)),
        (4, expression(0, 7, 0.33)),
        (4, expression(0, 8, -0.2)),
        (40, on(1, 2, 64., 0.5)),
        (40, on(2, 3, 71.5, 1.)),
        (90, ramp(0, 0.1, 200)),
        (
            120,
            NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                predecessor_tone_id: DefId(1),
                target_pitch_midi: 62.,
                glide_frames: 150,
                velocity: 0.8,
            },
        ),
        (200, PitchBend { semitones: 0.7 }),
        (260, off(1, 2)),
        (300, ControlChange { cc: 64, value: 1. }),
        (320, off(0, 1)),
        (400, ControlChange { cc: 64, value: 0. }),
        (470, on(0, 4, 45., 0.6)),
        (500, expression(0, 0, 0.5)),
        (500, expression(0, 4, 0.7)),
        (500, expression(0, 6, 0.2)),
        (560, off(0, 4)),
        (560, off(2, 3)),
        (700, on(3, 5, 80., 0.9)),
        (760, ControlChange { cc: 123, value: 0. }),
        (1000, on(0, 6, 60., 0.75)),
        (1000, on(5, 7, 67., 0.4)),
        (1200, off(0, 6)),
        (1300, off(5, 7)),
    ]
}

fn drive_voice(case: &Case) {
    let mut pair = Pair::new(case);
    let script = script();
    let play = |pair: &mut Pair, sizes: &[usize], until: usize| {
        let mut turn = 0;
        while pair.frame < until {
            let n = sizes[turn % sizes.len()].min(until - pair.frame);
            turn += 1;
            let events: Vec<_> = script
                .iter()
                .filter(|(frame, _)| (pair.frame..pair.frame + n).contains(frame))
                .map(|&(frame, kind)| at(frame - pair.frame, kind))
                .collect();
            pair.run(n, Signal::Tame, &events, true);
            if turn % 97 == 0 {
                pair.swap();
            }
        }
    };
    // Blocks shorter than eight frames always take the per-sample path, where
    // the compiled code runs. Longer blocks may be rendered in tiles.
    play(&mut pair, &[1, 2, 3, 5, 7, 4, 6], 960);
    play(&mut pair, &[64, 256, 33, 8, 5], 1700);
    pair.swap();
    pair.reset(44_100);
    play(&mut pair, &[3, 1, 7, 2], 420);
}

fn drive(case: &Case) {
    if case.program.is_fx {
        drive_effect(case)
    } else {
        drive_voice(case)
    }
}

#[test]
fn signed_patch_power_is_real_and_finite() {
    let analysis = muz_sema::QueryDb::check_source_once(
        "power.mz",
        "patch power() : Fx { out stereo(pow(audio.in_l, audio.in_r)) }",
    );
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let mut pair = Pair::new(&Case {
        name: "power".into(),
        program: analysis.patches["power"].program.clone(),
    });
    let input = [
        vec![-0.5, -0.5, -0.5, -0.5, 0., 0.25],
        vec![2., 3., 4., 0.5, -1., 0.5],
    ];
    let expected = [0.25, -0.125, 0.0625, 0., 0., 0.5];
    for kernel in [&mut pair.interpreted as &mut dyn Kernel, &mut pair.compiled] {
        let output = render(kernel, RATE, 0, &input, &[]);
        assert_eq!(output, expected.map(f32::to_bits).repeat(2));
    }
}

#[test]
fn every_variant_matches_the_interpreter() {
    let dir = tempfile::tempdir().unwrap();
    let cases = cases(dir.path());
    let seen: BTreeSet<_> = cases
        .iter()
        .flat_map(|case| case.program.ops.iter().map(variant))
        .collect();
    assert_eq!(seen.len(), VARIANTS, "variants exercised: {seen:?}");
    let failed: Vec<_> = cases
        .iter()
        .filter(|case| catch_unwind(AssertUnwindSafe(|| drive(case))).is_err())
        .map(|case| case.name.as_str())
        .collect();
    assert!(failed.is_empty(), "cases that differ: {failed:?}");
}

#[test]
fn no_instruction_calls_the_interpreter() {
    let dir = tempfile::tempdir().unwrap();
    let mut native = BTreeSet::new();
    for case in cases(dir.path()) {
        let report = PatchJitKernel::new(ID, RATE, case.program.clone())
            .unwrap_or_else(|e| panic!("{}: {e:?}", case.name))
            .jit_report();
        assert_eq!(report.interpreted_ops, 0, "{}", case.name);
        assert_eq!(report.native_ops, case.program.ops.len(), "{}", case.name);
        native.extend(case.program.ops.iter().map(variant));
    }
    assert_eq!(native.len(), VARIANTS, "native variants: {native:?}");
}

// Friction constants are resolved with `clamp`, which a NaN bound would turn
// into a panic on the audio thread. Such a program is refused up front.
#[test]
fn non_finite_bow_friction_is_an_invalid_program() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for which in 0..4 {
            let case = fx("bow_bad", |b, x, y| {
                let state_slot = b.slot(1);
                let v_bow = b.k(0.2);
                let mut friction = [0.8, 0.35, 0.02, 0.1];
                friction[which] = bad;
                let [mu_s, mu_d, v0, noise] = friction;
                b.op(PatchOp::BowJunction {
                    state_slot,
                    v_h: x,
                    v_bow,
                    force: y,
                    v_hr: x,
                    z_eff: y,
                    mu_s,
                    mu_d,
                    v0,
                    noise,
                })
            });
            let op = case
                .program
                .ops
                .iter()
                .position(|op| matches!(op, PatchOp::BowJunction { .. }))
                .map(|i| i as u16);
            assert_eq!(
                VoicePatchKernel::new(ID, RATE, case.program.clone()).err(),
                Some(muz_kernels::PatchError::InvalidProgram { op })
            );
            assert_eq!(
                PatchJitKernel::new(ID, RATE, case.program).err(),
                Some(muz_kernels::PatchError::InvalidProgram { op })
            );
        }
    }
}

#[test]
fn spectral_helpers_preserve_lexical_state_and_jit_snapshots() {
    let source = r#"
fn bell(x) = exp(-0.5 * x * x)
patch partials() : Instrument {
  node fundamental = osc.sine(note.freq)
  node second = osc.sine(note.freq * 2.0)
  node low = bell(note.velocity) * fundamental
  node high = bell(note.velocity + 0.5) * second
  out stereo(low + high)
}
"#;
    let program = |src: &str| {
        let a = muz_sema::QueryDb::check_source_once("partials.mz", src);
        assert!(a.diagnostics.is_empty(), "{:?}", a.diagnostics);
        a.patches["partials"].program.clone()
    };
    let inlined = program(source);
    let written = program(
        &source
            .replace(
                "bell(note.velocity)",
                "exp(-0.5 * note.velocity * note.velocity)",
            )
            .replace(
                "bell(note.velocity + 0.5)",
                "exp(-0.5 * (note.velocity + 0.5) * (note.velocity + 0.5))",
            ),
    );
    let slots = |p: &PatchProgram| {
        p.ops
            .iter()
            .filter_map(|op| match op {
                PatchOp::OscSine { state_slot, .. } => Some(*state_slot),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(slots(&inlined).len(), 2);
    assert_eq!(slots(&inlined), slots(&written));
    assert_eq!(inlined.state_f32_slots, written.state_f32_slots);
    assert!(inlined.ops.len() < written.ops.len());
    drive(&Case {
        name: "partials".into(),
        program: inlined,
    });
}
