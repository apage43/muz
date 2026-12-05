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
            crate::registry::catalogue_defaults("synth.waveguide"),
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
const ROOM_DELAYS: [f32; 8] = [1423., 1559., 1747., 1999., 2137., 2411., 2683., 2953.];
const DIFFUSION_DELAYS: [f32; 4] = [149., 211., 263., 293.];
const EARLY: [[(f32, f32); 6]; 2] = [
    [
        (0.07, 0.9),
        (0.19, -0.75),
        (0.33, 0.6),
        (0.49, -0.5),
        (0.67, 0.4),
        (0.88, -0.32),
    ],
    [
        (0.13, 0.85),
        (0.26, -0.7),
        (0.41, 0.56),
        (0.58, -0.46),
        (0.77, 0.37),
        (1., -0.3),
    ],
];

#[derive(Default)]
struct ReverbDelay {
    samples: Vec<f32>,
    cursor: u32,
}
payload!(ReverbDelay, samples, cursor);
impl ReverbDelay {
    fn reset(&mut self, capacity: usize) {
        self.samples.resize(capacity, 0.);
        self.samples.fill(0.);
        self.cursor = 0;
    }
    fn read(&self, back: usize) -> f32 {
        let len = self.samples.len();
        self.samples[(self.cursor as usize + len - back) % len]
    }
    fn push(&mut self, value: f32) {
        let len = self.samples.len();
        self.samples[self.cursor as usize % len] = value;
        self.cursor = ((self.cursor as usize + 1) % len) as u32;
    }
}

#[derive(Default)]
pub struct Reverb {
    lines: [ReverbDelay; 8],
    diffusers: [ReverbDelay; 4],
    pre: ReverbDelay,
    damp: [f32; 8],
    early_lp: [f32; 2],
    hp: f32,
    config: Option<(f32, f32, f32, f32)>,
    delays: [usize; 8],
    feedback: [f32; 8],
    damping: f32,
    early_taps: [[usize; 6]; 2],
    high: f32,
}
payload!(Reverb, lines, diffusers, pre, damp, early_lp, hp);

pub type ReverbKernel = Engine<Reverb>;
impl ReverbKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        crate::fx::make_unit(id, rate, crate::registry::catalogue_defaults("fx.reverb"))
    }
}

impl Unit for Reverb {
    const MAGIC: u32 = 0x52564234;
    fn reset(&mut self, rate: u32) {
        let scale = rate.max(1) as f32 / 48000.;
        for (line, delay) in self.lines.iter_mut().zip(ROOM_DELAYS) {
            line.reset((delay * 2.5 * scale).ceil().max(1.) as usize + 1);
        }
        for (line, delay) in self.diffusers.iter_mut().zip(DIFFUSION_DELAYS) {
            line.reset((delay * scale).round().max(1.) as usize);
        }
        self.pre
            .reset((rate.max(1) as f32 * 0.601).ceil() as usize + 2);
        self.hp = 0.;
        self.high = 1. - (-std::f32::consts::TAU * 180. / rate.max(1) as f32).exp();
        self.damp = [0.; 8];
        self.early_lp = [0.; 2];
        self.config = None;
    }

    fn tick(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let rate = rate.max(1.);
        let config = (p[0], p[1], p[3], p[6]);
        if self.config != Some(config) {
            self.config = Some(config);
            let size = p[3].clamp(0.25, 2.5);
            self.delays = ROOM_DELAYS.map(|d| (d * size * rate / 48000.).round().max(1.) as usize);
            let feedback = p[0].clamp(0., 1.);
            // The reference feedback is for the 1423-sample line at 48 kHz.
            self.feedback = self
                .delays
                .map(|d| feedback.powf(d as f32 * 48000. / (rate * ROOM_DELAYS[0])));
            self.damping = 1. - p[1].clamp(0., 1.).powf(48000. / rate);
            self.early_taps = EARLY.map(|side| {
                side.map(|(fraction, _)| {
                    (fraction * (p[6].clamp(1., 100.) / 1000.) * rate)
                        .round()
                        .max(1.) as usize
                })
            });
        }
        let input = (x[0] + x[1]) * 0.5;
        self.hp += self.high * (input - self.hp);
        self.pre.push(input - self.hp);
        let predelay = (p[4].clamp(0., 500.) / 1000. * rate).round() as usize;
        let mut diffuse = self.pre.read(predelay + 1);
        for line in &mut self.diffusers {
            let y = line.read(line.samples.len()) - 0.6 * diffuse;
            line.push(diffuse + 0.6 * y);
            diffuse = y;
        }
        let taps: [f32; 8] = std::array::from_fn(|i| self.lines[i].read(self.delays[i]));
        let sum = taps.iter().sum::<f32>() * 0.25;
        for (i, tap) in taps.into_iter().enumerate() {
            self.damp[i] += self.damping * (tap - sum - self.damp[i]);
            self.lines[i].push(diffuse * 0.35 + self.damp[i] * self.feedback[i]);
        }
        let mut wet = [
            (taps[0] + taps[2] - taps[4] + taps[6]) * 0.5,
            (taps[1] + taps[3] - taps[5] + taps[7]) * 0.5,
        ];
        let early = p[5].clamp(0., 1.);
        if early > 0. {
            for (ch, y) in wet.iter_mut().enumerate() {
                let sum = EARLY[ch]
                    .iter()
                    .zip(self.early_taps[ch])
                    .map(|(&(_, gain), tap)| gain * self.pre.read(predelay + tap + 1))
                    .sum::<f32>();
                self.early_lp[ch] += self.damping * (sum * 0.66 - self.early_lp[ch]);
                *y += early * self.early_lp[ch];
            }
        }
        let mix = p[2].clamp(0., 1.);
        std::array::from_fn(|ch| x[ch] * (1. - mix) + wet[ch] * mix)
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
    fn sample(
        &mut self,
        p: &crate::processor::Params,
        rate: f32,
        x: [f32; 2],
        _: [f32; 2],
    ) -> [f32; 2] {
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
