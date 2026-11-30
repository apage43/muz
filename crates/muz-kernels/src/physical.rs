use crate::{
    engine::{Engine, Unit},
    patch_interp::{STRIDE, string_step},
    processor::{Ramp, db_gain},
};
use muz_types::*;

state!(
    struct StringVoice {
        active: u32,
        tone: u64,
        frequency: Ramp,
        velocity: f32,
        burst: u32,
        rng: u32,
        release: u32,
    }
);
pub struct Waveguide {
    voices: [StringVoice; 16],
    lines: Vec<f32>,
}
payload!(Waveguide, voices, lines);
pub type WaveguideKernel = Engine<Waveguide>;
impl WaveguideKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(
            id,
            rate,
            Waveguide {
                voices: Default::default(),
                lines: vec![0.; 16 * STRIDE],
            },
            vec![-12., 0.995, 0.18, 0.],
        )
    }
}
impl Unit for Waveguide {
    const MAGIC: u32 = 0x57415632;
    fn reset(&mut self, _: u32) {
        self.lines.fill(0.);
        self.voices = Default::default();
    }
    fn event(&mut self, e: GestureKind, rate: u32) {
        match e {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            }
            | GestureKind::NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi: pitch_midi,
                velocity,
                ..
            } => {
                let i = voice_slot as usize % 16;
                let freq = 440. * 2f32.powf((pitch_midi as f32 - 69.) / 12.);
                let v = &mut self.voices[i];
                if let GestureKind::NoteGlide { glide_frames, .. } = e
                    && v.active != 0
                {
                    v.frequency.set(freq, glide_frames);
                } else {
                    self.lines[i * STRIDE..(i + 1) * STRIDE].fill(0.);
                    v.frequency.set(freq, 0);
                    v.burst = (rate as f32 / freq).clamp(2., 4095.) as u32;
                    v.rng = (tone_id.0 as u32) | 1;
                }
                v.active = 1;
                v.velocity = velocity;
                v.release = 0;
                v.tone = tone_id.0;
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                let v = &mut self.voices[voice_slot as usize % 16];
                if v.tone == tone_id.0 {
                    v.release = 1;
                }
            }
            GestureKind::VoiceExpression {
                voice_slot, value, ..
            } => self.voices[voice_slot as usize % 16].velocity = value,
            _ => {}
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        let mut sum = 0.;
        for (v, line) in self
            .voices
            .iter_mut()
            .zip(self.lines.chunks_exact_mut(STRIDE))
            .filter(|(v, _)| v.active != 0)
        {
            v.rng = v.rng.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (v.rng as i32) as f32 / 2147483648.;
            let excitation = if v.burst > 0 {
                v.burst -= 1;
                noise * v.velocity
            } else if v.release == 0 {
                match p[3].round() as u32 {
                    1 => {
                        let speed = 0.12 * v.velocity - line[2];
                        speed * (-3. * speed.abs()).exp() * 0.18
                    }
                    2 => 0.04 * (v.velocity - line[2]).tanh() + 0.012 * noise * v.velocity,
                    _ => 0.,
                }
            } else {
                0.
            };
            sum += string_step(
                line,
                excitation,
                v.frequency.value,
                if v.release == 0 { p[1] } else { 0.7 },
                p[2],
                rate,
            );
            v.frequency.advance();
            if v.release != 0 {
                v.release = v.release.saturating_add(1);
                if v.release > rate as u32 {
                    v.active = 0;
                }
            }
        }
        [sum * db_gain(p[0]); 2]
    }
}

pub struct Delay {
    line: Vec<[f32; 2]>,
    cursor: u32,
}
payload!(Delay, line, cursor);
pub type DelayKernel = Engine<Delay>;
impl DelayKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(
            id,
            rate,
            Delay {
                line: vec![[0.; 2]; rate as usize * 2 + 2],
                cursor: 0,
            },
            vec![0.25, 0.35, 0.3],
        )
    }
}
impl Unit for Delay {
    const MAGIC: u32 = 0x444c5932;
    fn reset(&mut self, rate: u32) {
        self.line.resize(rate as usize * 2 + 2, [0.; 2]);
        self.line.fill([0.; 2]);
        self.cursor = 0;
    }
    fn tick(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let n = self.line.len();
        let i = self.cursor as usize % n;
        let d = (p[0] * rate).clamp(1., (n - 1) as f32);
        let a = self.line[(i + n - d as usize) % n];
        let b = self.line[(i + n - d as usize - 1) % n];
        let wet: [f32; 2] = std::array::from_fn(|ch| a[ch] + d.fract() * (b[ch] - a[ch]));
        self.line[i] = std::array::from_fn(|ch| x[ch] + wet[ch] * p[1].clamp(-0.999, 0.999));
        self.cursor = ((i + 1) % n) as u32;
        std::array::from_fn(|ch| x[ch] + p[2].clamp(0., 1.) * (wet[ch] - x[ch]))
    }
}
pub struct Reverb {
    lines: Vec<Vec<f32>>,
    cursors: [u32; 8],
    filtered: [f32; 8],
}
payload!(Reverb, lines, cursors, filtered);
pub type ReverbKernel = Engine<Reverb>;
impl ReverbKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        let mut u = Reverb {
            lines: vec![vec![]; 8],
            cursors: [0; 8],
            filtered: [0.; 8],
        };
        u.reset(rate);
        Self::build(id, rate, u, vec![0.82, 0.35, 0.18])
    }
}
impl Unit for Reverb {
    const MAGIC: u32 = 0x52564232;
    fn reset(&mut self, rate: u32) {
        for (l, len) in self
            .lines
            .iter_mut()
            .zip([1423, 1601, 1867, 1999, 2131, 2341, 2551, 2791])
        {
            l.resize((len * rate as usize / 48000).max(1), 0.);
            l.fill(0.);
        }
        self.cursors = [0; 8];
        self.filtered = [0.; 8];
    }
    fn tick(&mut self, p: &[f32], _: f32, x: [f32; 2]) -> [f32; 2] {
        let mut wet = [0.; 2];
        let mut sum = 0.;
        for (i, l) in self.lines.iter().enumerate() {
            let v = l[self.cursors[i] as usize % l.len()];
            self.filtered[i] += (1. - p[1].clamp(0., 0.98)) * (v - self.filtered[i]);
            sum += self.filtered[i];
            wet[i % 2] += v * 0.25;
        }
        for (i, l) in self.lines.iter_mut().enumerate() {
            let j = self.cursors[i] as usize % l.len();
            l[j] = x[i % 2] + p[0].clamp(0., 0.999) * (self.filtered[i] - 0.25 * sum);
            self.cursors[i] = ((j + 1) % l.len()) as u32;
        }
        std::array::from_fn(|ch| x[ch] + p[2].clamp(0., 1.) * (wet[ch] - x[ch]))
    }
}
state!(
    pub struct EqBand {
        z1: [f32; 2],
        z2: [f32; 2],
    }
);
pub type ParametricEqKernel = crate::processor::Processor<EqBand>;
impl ParametricEqKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &[1000., 0.707, 0.])
    }
}
impl crate::processor::Dsp for EqBand {
    const MAGIC: u32 = 0x45514232;
    fn sample(&mut self, p: &[f32; 12], rate: f32, x: [f32; 2], _: [f32; 2]) -> [f32; 2] {
        let w = std::f32::consts::TAU * (p[0] / rate).clamp(0.00001, 0.49);
        let a = db_gain(p[2] * 0.5);
        let alpha = w.sin() / (2. * p[1].clamp(0.1, 32.));
        let inv = 1. / (1. + alpha / a);
        let b0 = (1. + alpha * a) * inv;
        let a1 = -2. * w.cos() * inv;
        let b2 = (1. - alpha * a) * inv;
        let a2 = (1. - alpha / a) * inv;
        std::array::from_fn(|i| {
            let y = b0 * x[i] + self.z1[i];
            self.z1[i] = a1 * (x[i] - y) + self.z2[i];
            self.z2[i] = b2 * x[i] - a2 * y;
            y
        })
    }
}
