use crate::{
    engine::{Engine, Unit},
    patch_interp::{STRIDE, string_step},
    processor::{Ramp, db_gain, flush_denormal},
};
use muz_rt::AudioBlock;
use muz_types::devices::param::{fx_delay, fx_reverb, synth_waveguide};
use muz_types::*;

state!(
    struct StringVoice {
        active: u32,
        tone: u64,
        frequency: Ramp,
        velocity: f32,
        volume: f32,
        level: f32,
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
impl StringVoice {
    /// Excitation amplitude: note velocity scaled by the volume and level lanes.
    fn drive(&self) -> f32 {
        self.velocity * self.volume * self.level
    }
}
impl Unit for Waveguide {
    // 0x57415633: volume and level lanes kept apart from the note velocity.
    const MAGIC: u32 = 0x57415633;
    fn reset(&mut self, _: u32) {
        self.lines.fill(0.);
        self.voices = Default::default();
    }
    fn event(&mut self, e: GestureKind, frame: u64, rate: u32) {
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
                    let seed = crate::engine::onset_seed(pitch_midi, frame);
                    v.rng = (seed as u32 ^ (seed >> 32) as u32) | 1;
                }
                if matches!(e, GestureKind::NoteOn { .. }) || v.tone != tone_id.0 {
                    // A new note starts with neutral lanes; its own lane events follow.
                    v.volume = 1.;
                    v.level = 1.;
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
            // Volume and level lanes scale the excitation; see `consumed_expression_lanes`.
            GestureKind::VoiceExpression {
                voice_slot,
                param: ParamIdx(lane @ (0 | 4)),
                value,
            } => {
                let v = &mut self.voices[voice_slot as usize % 16];
                let value = if value.is_finite() { value.max(0.) } else { 1. };
                if lane == 0 {
                    v.volume = value;
                } else {
                    v.level = value;
                }
            }
            _ => {}
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        let mut sum = 0.;
        for (v, line) in self
            .voices
            .iter_mut()
            .zip(self.lines.as_chunks_mut::<STRIDE>().0)
            .filter(|(v, _)| v.active != 0)
        {
            v.rng = v.rng.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (v.rng as i32) as f32 / 2147483648.;
            let excitation = if v.burst > 0 {
                v.burst -= 1;
                noise * v.drive()
            } else if v.release == 0 {
                match p[synth_waveguide::EXCITATION].round() as u32 {
                    1 => {
                        let speed = 0.12 * v.drive() - line[2];
                        speed * (-3. * speed.abs()).exp() * 0.18
                    }
                    2 => 0.04 * (v.drive() - line[2]).tanh() + 0.012 * noise * v.drive(),
                    _ => 0.,
                }
            } else {
                0.
            };
            sum += string_step(
                line,
                excitation,
                v.frequency.value,
                if v.release == 0 {
                    p[synth_waveguide::FEEDBACK]
                } else {
                    0.7
                },
                p[synth_waveguide::DAMPING],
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
        [sum * db_gain(p[synth_waveguide::GAIN_DB]); 2]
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
        let d = (p[fx_delay::TIME_S] * rate).clamp(1., (n - 1) as f32);
        let a = self.line[(i + n - d as usize) % n];
        let b = self.line[(i + n - d as usize - 1) % n];
        let wet: [f32; 2] = std::array::from_fn(|ch| a[ch] + d.fract() * (b[ch] - a[ch]));
        self.line[i] =
            std::array::from_fn(|ch| x[ch] + wet[ch] * p[fx_delay::FEEDBACK].clamp(-0.999, 0.999));
        self.cursor = ((i + 1) % n) as u32;
        std::array::from_fn(|ch| x[ch] + p[fx_delay::MIX].clamp(0., 1.) * (wet[ch] - x[ch]))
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
    /// Linear interpolation between whole-sample taps; `back` must be at least 1.
    fn read_frac(&self, back: f32) -> f32 {
        let whole = back as usize;
        let a = self.read(whole);
        let b = self.read(whole + 1);
        a + (back - whole as f32) * (b - a)
    }
    fn push(&mut self, value: f32) {
        let len = self.samples.len();
        self.samples[self.cursor as usize % len] = value;
        self.cursor = ((self.cursor as usize + 1) % len) as u32;
    }
}

/// Slow, per-line delay modulation (Hz) that breaks up the metallic ringing of a static FDN.
const ROOM_MOD_HZ: [f32; 8] = [0.31, 0.37, 0.43, 0.47, 0.53, 0.59, 0.67, 0.71];
/// Peak modulation depth in samples at 48 kHz.
const ROOM_MOD_DEPTH: f32 = 1.5;
/// Peak level, about -180 dBFS, below which input and recirculating state count as silence.
const REVERB_QUIET: f32 = 1e-9;

#[derive(Default)]
pub struct Reverb {
    lines: [ReverbDelay; 8],
    diffusers: [[ReverbDelay; 4]; 2],
    pre: [ReverbDelay; 2],
    damp: [f32; 8],
    early_lp: [f32; 2],
    hp: [f32; 2],
    phases: [f32; 8],
    quiet: u32,
    asleep: u32,
    config: Option<(f32, f32, f32, f32)>,
    delays: [f32; 8],
    feedback: [f32; 8],
    damping: f32,
    early_taps: [[usize; 6]; 2],
    high: f32,
}
payload!(
    Reverb, lines, diffusers, pre, damp, early_lp, hp, phases, quiet, asleep
);

pub type ReverbKernel = Engine<Reverb>;
impl ReverbKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        crate::fx::make_unit(id, rate, crate::registry::catalogue_defaults("fx.reverb"))
    }
}

impl Reverb {
    /// Frames of quiet after which every delay line holds only sub-threshold residue.
    fn settle_frames(&self) -> u32 {
        let longest = self
            .lines
            .iter()
            .chain(self.diffusers.iter().flatten())
            .chain(&self.pre)
            .map(|line| line.samples.len())
            .max()
            .unwrap_or(0);
        longest as u32 + 1
    }
}

impl Unit for Reverb {
    const STATIC_SILENCE: bool = true;
    // 0x52564235: true stereo injection, modulated fractional lines, silence state.
    const MAGIC: u32 = 0x52564235;
    fn reset(&mut self, rate: u32) {
        let scale = rate.max(1) as f32 / 48000.;
        let depth = ROOM_MOD_DEPTH * scale;
        for (line, delay) in self.lines.iter_mut().zip(ROOM_DELAYS) {
            line.reset((delay * 2.5 * scale + depth).ceil().max(1.) as usize + 3);
        }
        for side in &mut self.diffusers {
            for (line, delay) in side.iter_mut().zip(DIFFUSION_DELAYS) {
                line.reset((delay * scale).round().max(1.) as usize);
            }
        }
        for pre in &mut self.pre {
            pre.reset((rate.max(1) as f32 * 0.601).ceil() as usize + 2);
        }
        self.hp = [0.; 2];
        self.high = 1. - (-std::f32::consts::TAU * 180. / rate.max(1) as f32).exp();
        self.damp = [0.; 8];
        self.early_lp = [0.; 2];
        self.phases = std::array::from_fn(|i| i as f32 / 8.);
        self.quiet = 0;
        self.asleep = 0;
        self.config = None;
    }

    fn advance_silence(&mut self, audio: &AudioBlock<'_>) -> bool {
        self.asleep != 0
            && audio
                .inputs
                .iter()
                .all(|ch| ch[..audio.frames].iter().all(|&v| v == 0.))
    }

    fn tick(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let rate = rate.max(1.);
        let mix = p[fx_reverb::MIX].clamp(0., 1.);
        let loud = x[0].abs().max(x[1].abs()) >= REVERB_QUIET;
        if self.asleep != 0 {
            if !loud {
                // The tail has died away: only the dry signal remains, state stays frozen.
                return x.map(|v| v * (1. - mix));
            }
            self.asleep = 0;
            self.quiet = 0;
        }
        let config = (
            p[fx_reverb::FEEDBACK],
            p[fx_reverb::DAMPING],
            p[fx_reverb::SIZE],
            p[fx_reverb::EARLY_MS],
        );
        if self.config != Some(config) {
            self.config = Some(config);
            let size = p[fx_reverb::SIZE].clamp(0.25, 2.5);
            let depth = ROOM_MOD_DEPTH * rate / 48000.;
            self.delays = ROOM_DELAYS.map(|d| (d * size * rate / 48000.).max(depth + 1.));
            let feedback = p[fx_reverb::FEEDBACK].clamp(0., 1.);
            // The reference feedback is for the 1423-sample line at 48 kHz.
            self.feedback = self
                .delays
                .map(|d| feedback.powf(d * 48000. / (rate * ROOM_DELAYS[0])));
            self.damping = 1. - p[fx_reverb::DAMPING].clamp(0., 1.).powf(48000. / rate);
            self.early_taps = EARLY.map(|side| {
                side.map(|(fraction, _)| {
                    (fraction * (p[fx_reverb::EARLY_MS].clamp(1., 100.) / 1000.) * rate)
                        .round()
                        .max(1.) as usize
                })
            });
        }
        let predelay = (p[fx_reverb::PRE_DELAY_MS].clamp(0., 500.) / 1000. * rate).round() as usize;
        let mut peak = x[0].abs().max(x[1].abs());
        // Each input channel has its own high-pass, pre-delay and diffuser chain: left feeds the
        // even lines and right the odd ones, so a one-sided source starts on its own side.
        let diffuse: [f32; 2] = std::array::from_fn(|ch| {
            self.hp[ch] = flush_denormal(self.hp[ch] + self.high * (x[ch] - self.hp[ch]));
            let pre = x[ch] - self.hp[ch];
            peak = peak.max(pre.abs());
            self.pre[ch].push(pre);
            let mut diffuse = self.pre[ch].read(predelay + 1);
            for line in &mut self.diffusers[ch] {
                let y = line.read(line.samples.len()) - 0.6 * diffuse;
                let write = flush_denormal(diffuse + 0.6 * y);
                peak = peak.max(write.abs());
                line.push(write);
                diffuse = y;
            }
            diffuse
        });
        let depth = ROOM_MOD_DEPTH * rate / 48000.;
        let taps: [f32; 8] = std::array::from_fn(|i| {
            let phase = self.phases[i];
            // Triangle LFO in [-1, 1].
            let lfo = 4. * (phase - 0.5).abs() - 1.;
            self.phases[i] = (phase + ROOM_MOD_HZ[i] / rate).fract();
            self.lines[i].read_frac(self.delays[i] + depth * lfo)
        });
        let sum = taps.iter().sum::<f32>() * 0.25;
        for (i, tap) in taps.into_iter().enumerate() {
            self.damp[i] = flush_denormal(self.damp[i] + self.damping * (tap - sum - self.damp[i]));
            let write = flush_denormal(diffuse[i % 2] * 0.35 + self.damp[i] * self.feedback[i]);
            peak = peak.max(write.abs());
            self.lines[i].push(write);
        }
        let mut wet = [
            (taps[0] + taps[2] - taps[4] + taps[6]) * 0.5,
            (taps[1] + taps[3] - taps[5] + taps[7]) * 0.5,
        ];
        let early = p[fx_reverb::EARLY].clamp(0., 1.);
        if early > 0. {
            for (ch, y) in wet.iter_mut().enumerate() {
                let sum = EARLY[ch]
                    .iter()
                    .zip(self.early_taps[ch])
                    .map(|(&(_, gain), tap)| gain * self.pre[ch].read(predelay + tap + 1))
                    .sum::<f32>();
                self.early_lp[ch] = flush_denormal(
                    self.early_lp[ch] + self.damping * (sum * 0.66 - self.early_lp[ch]),
                );
                *y += early * self.early_lp[ch];
            }
        }
        if peak < REVERB_QUIET {
            self.quiet += 1;
            if self.quiet >= self.settle_frames() {
                self.asleep = 1;
            }
        } else {
            self.quiet = 0;
        }
        std::array::from_fn(|ch| x[ch] * (1. - mix) + wet[ch] * mix)
    }
}
