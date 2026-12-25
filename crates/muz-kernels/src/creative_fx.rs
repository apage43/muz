use crate::{
    engine::{Engine, Unit},
    fx::{
        Biquad, DelayLine, FilterState, allpass, balance, eq_coeff, follow, lowpass, make_unit,
        smoothing, wet_mix,
    },
    morph_filter::ZPlane,
    patch_interp::{FIR_TAPS, Fir},
    processor::{Dsp, Processor, db_gain},
};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::devices::param::{
    fx_allpass, fx_bitcrusher, fx_chorus, fx_drive, fx_dynamic_eq, fx_envelope_filter,
    fx_freq_shift, fx_gate, fx_granular, fx_limiter, fx_morph_filter, fx_pitch_shift, fx_rotary,
    fx_spring, fx_stereo, fx_stutter, fx_sympathetic, fx_tape, fx_transient,
};
use muz_types::{GestureEvent, NodeId, RenderHorizon, TransportSlice};
use std::{f32::consts::TAU, f64::consts::PI};

macro_rules! effect {
    ($name:ty, $magic:expr, $state:ident, $rate:ident, $reset:block $(, $hook:item)*) => {
        impl Unit for $name {
            const MAGIC: u32 = $magic;
            $($hook)*
            fn reset(&mut self, $rate: u32) {
                let $state = self;
                $reset
            }
            fn tick(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
                self.sample(p, rate.max(1.), x.map(safe)).map(safe)
            }
        }
    };
}
fn safe(x: f32) -> f32 {
    if x.is_finite() {
        x.clamp(-1e6, 1e6)
    } else {
        0.
    }
}
fn peak(x: [f32; 2]) -> f32 {
    x[0].abs().max(x[1].abs())
}
fn level(x: f32) -> f32 {
    20. * x.max(1e-12).log10()
}
fn phase_step(phase: &mut f64, frequency: f32, rate: f32) -> f32 {
    let u = *phase as f32;
    *phase = (*phase + f64::from(frequency) / f64::from(rate)).rem_euclid(1.);
    u
}
fn random(state: &mut u32) -> f32 {
    *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
    (*state >> 8) as f32 / 16_777_216.
}
fn frames(ms: f32, rate: u32) -> usize {
    (f64::from(ms) * 0.001 * f64::from(rate)).ceil() as usize
}

state!(
    struct Peak {
        time: u64,
        amplitude: f32,
    }
);
#[derive(Default)]
struct Limiter {
    line: DelayLine,
    queue: Vec<Peak>,
    head: u32,
    count: u32,
    time: u64,
    gain: f32,
    prev0: [f32; 2],
    prev1: [f32; 2],
    prev2: [f32; 2],
    delay: u32,
    initial_ms: f32,
    gains: Option<(f32, f32, f32, f32)>,
}
payload!(
    Limiter, line, queue, head, count, time, gain, prev0, prev1, prev2
);
effect!(Limiter, 0x4c494d32, s, rate, {
    s.delay = frames(s.initial_ms, rate) as u32;
    s.line.reset(s.delay as usize + 3);
    s.queue.resize(s.delay as usize + 2, Peak::default());
    s.queue.fill(Peak::default());
    s.head = 0;
    s.count = 0;
    s.time = 0;
    s.gain = 1.;
    s.prev0 = [0.; 2];
    s.prev1 = [0.; 2];
    s.prev2 = [0.; 2];
});
fn intersample_peak(x0: [f32; 2], x1: [f32; 2], x2: [f32; 2], x3: [f32; 2]) -> f32 {
    let mut max_pk = 0.0_f32;
    for c in 0..2 {
        let (a, b, d, e) = (x0[c], x1[c], x2[c], x3[c]);
        // 4-point Catmull-Rom cubic interpolation at u = 0.25, 0.5, 0.75 between b and d.
        let c0 = b;
        let c1 = 0.5 * (d - a);
        let c2 = a - 2.5 * b + 2.0 * d - 0.5 * e;
        let c3 = 0.5 * (e - a) + 1.5 * (b - d);
        for u in [0.25_f32, 0.5_f32, 0.75_f32] {
            let v = ((c3 * u + c2) * u + c1) * u + c0;
            max_pk = max_pk.max(v.abs());
        }
    }
    max_pk
}
impl Limiter {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let (gain, ceiling) = match self.gains {
            Some((a, b, g, c)) if a == p[fx_limiter::GAIN_DB] && b == p[fx_limiter::CEILING_DB] => {
                (g, c)
            }
            _ => {
                let g = db_gain(p[fx_limiter::GAIN_DB].clamp(-96., 48.));
                let c = db_gain(p[fx_limiter::CEILING_DB].clamp(-96., 0.));
                self.gains = Some((p[fx_limiter::GAIN_DB], p[fx_limiter::CEILING_DB], g, c));
                (g, c)
            }
        };
        let input = x.map(|v| safe(v * gain));
        let isp = intersample_peak(self.prev0, self.prev1, self.prev2, input);
        self.prev0 = self.prev1;
        self.prev1 = self.prev2;
        self.prev2 = input;
        let incoming_peak = peak(input).max(isp);
        let len = self.queue.len();
        let mut head = self.head as usize % len;
        let mut count = (self.count as usize).min(len - 1);
        while count > 0 && self.queue[head].time < self.time.saturating_sub(u64::from(self.delay)) {
            head = (head + 1) % len;
            count -= 1;
        }
        while count > 0 && self.queue[(head + count - 1) % len].amplitude <= incoming_peak {
            count -= 1;
        }
        self.queue[(head + count) % len] = Peak {
            time: self.time,
            amplitude: incoming_peak,
        };
        self.head = head as u32;
        self.count = (count + 1) as u32;
        self.time += 1;
        let window_gain = (ceiling / self.queue[head].amplitude.max(ceiling)).min(1.);
        if window_gain < self.gain {
            // Guaranteed-convergence linear lookahead ramp: reaches `window_gain` smoothly
            // within `ramp_frames <= delay - 2` (accounting for 4-tap intersample lookahead)
            // so peaks never experience exponential shortfall or hard-clip flat-topping.
            let lookahead_frames = frames(
                p[fx_limiter::LOOKAHEAD_MS].clamp(0., self.initial_ms),
                rate as u32,
            )
            .min(self.delay as usize);
            let ramp_frames = lookahead_frames.saturating_sub(2).max(1) as f32;
            let step = (1.0 - window_gain) / ramp_frames;
            self.gain = (self.gain - step).max(window_gain);
        } else {
            self.gain = follow(
                self.gain,
                window_gain,
                p[fx_limiter::RELEASE_MS],
                p[fx_limiter::RELEASE_MS],
                rate,
            );
        }
        let delayed = if self.delay == 0 {
            input
        } else {
            self.line.read(self.delay as f32)
        };
        self.line.push(input);
        let gain = self.gain.min(ceiling / peak(delayed).max(ceiling));
        delayed.map(|v| v * gain)
    }
}

struct Lookahead(Engine<Limiter>);
impl AudioKernel for Lookahead {
    fn node_id(&self) -> NodeId {
        self.0.node_id()
    }
    fn latency_frames(&self) -> u32 {
        self.0.unit.delay
    }
    fn horizon(&self) -> RenderHorizon {
        self.0.horizon()
    }
    fn reset(&mut self, rate: u32) {
        self.0.reset(rate);
    }
    fn process(
        &mut self,
        t: TransportSlice,
        e: &[GestureEvent],
        a: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        self.0.process(t, e, a)
    }
}
impl SnapshotBlob for Lookahead {
    fn snapshot_byte_len(&self) -> usize {
        self.0.snapshot_byte_len()
    }
    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        self.0.write_snapshot(rate, dst)
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.0.read_snapshot(rate, src)
    }
}

#[derive(Default)]
struct Chorus {
    delay: DelayLine,
    phase: f64,
}
payload!(Chorus, delay, phase);
effect!(Chorus, 0x43485232, s, rate, {
    s.delay.reset(frames(100., rate) + 3);
    s.phase = 0.;
});
impl Chorus {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let phase = phase_step(&mut self.phase, p[fx_chorus::RATE_HZ].clamp(0., 20.), rate);
        let voices = (p[fx_chorus::VOICES].round() as usize).clamp(1, 8);
        let offset = p[fx_chorus::SPREAD].clamp(0., 1.) * 0.5;
        let depth = p[fx_chorus::DEPTH_MS].clamp(0., 40.);
        let center = p[fx_chorus::DELAY_MS].clamp(0., 60.);
        let mut y = [0.; 2];
        for i in 0..voices {
            let ph = phase + i as f32 / voices as f32;
            for (ch, wet) in y.iter_mut().enumerate() {
                let time = center + depth * (TAU * (ph + ch as f32 * offset)).sin();
                let back = time.max(0.) * 0.001 * rate;
                let tap = if back < 1. {
                    x[ch] + back * (self.delay.read(1.)[ch] - x[ch])
                } else {
                    self.delay.read(back)[ch]
                };
                *wet += tap / voices as f32;
            }
        }
        self.delay.push(std::array::from_fn(|ch| {
            x[ch] + p[fx_chorus::FEEDBACK].clamp(-0.95, 0.95) * y[ch]
        }));
        wet_mix(x, y, p[fx_chorus::MIX])
    }
}

#[derive(Default)]
struct Disperser {
    stages: [[f64; 32]; 2],
    last: [f64; 2],
    current: [f64; 32],
    active: u32,
    target: [f64; 32],
    gains: [f64; 32],
    settled: bool,
    key: Option<(f32, usize, f32, f32)>,
}
payload!(Disperser, stages, last, current, active);
effect!(
    Disperser,
    0x41505033,
    s,
    _rate,
    {
        *s = Self::default();
    },
    fn process_span(
        &mut self,
        p: &[f32],
        ramps: &mut [crate::processor::Ramp],
        rate: f32,
        a: &mut AudioBlock<'_>,
    ) -> bool {
        if !self.settled || ramps.iter().any(|r| r.remaining != 0) {
            return false;
        }
        let count = (p[fx_allpass::STAGES].round() as usize).clamp(1, 32);
        if self.key
            != Some((
                p[fx_allpass::FREQUENCY_HZ],
                count,
                p[fx_allpass::PINCH],
                rate,
            ))
        {
            return false;
        }
        if self.last.iter().all(|x| x.abs() < 1e-100)
            && self
                .stages
                .iter()
                .all(|s| s[..count].iter().all(|x| x.abs() < 1e-100))
            && a.inputs
                .iter()
                .all(|ch| ch[..a.frames].iter().all(|&v| v == 0.))
        {
            self.last = [0.; 2];
            self.stages = [[0.; 32]; 2];
            for out in &mut *a.outputs {
                out[..a.frames].fill(0.);
            }
            return true;
        }
        if p[fx_allpass::FEEDBACK] != 0. || a.outputs.len() != 2 {
            return false;
        }
        // With zero feedback a stage can run across a whole channel tile.
        for ch in 0..2 {
            let input = a.inputs.get(ch).or(a.inputs.first());
            let output = &mut a.outputs[ch][..a.frames];
            for (idx, tile) in output.chunks_mut(256).enumerate() {
                let mut wet = [0.; 256];
                let wet = &mut wet[..tile.len()];
                let dry = |i| input.map_or(0., |src| safe(src[idx * 256 + i]));
                for (i, v) in wet.iter_mut().enumerate() {
                    *v = f64::from(dry(i));
                }
                for (state, &gain) in self.stages[ch][..count].iter_mut().zip(&self.gains) {
                    let mut z = *state;
                    for s in &mut *wet {
                        let v = (*s - z) * gain;
                        let low = v + z;
                        z = low + v;
                        *s = 2. * low - *s;
                    }
                    *state = z;
                }
                self.last[ch] = wet[wet.len() - 1];
                let mix = p[fx_allpass::MIX].clamp(0., 1.);
                for (i, v) in tile.iter_mut().enumerate() {
                    let x = dry(i);
                    *v = safe(x + mix * (wet[i] as f32 - x));
                }
            }
        }
        true
    },
    fn restored(&mut self) {
        self.key = None;
        self.settled = false;
    }
);
impl Disperser {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let count = (p[fx_allpass::STAGES].round() as usize).clamp(1, 32);
        let key = (
            p[fx_allpass::FREQUENCY_HZ],
            count,
            p[fx_allpass::PINCH],
            rate,
        );
        let previous = self.active.min(32) as usize;
        if self.key != Some(key) {
            for (i, target) in self.target[..count].iter_mut().enumerate() {
                let octave = (2. * i as f64 / (count - 1).max(1) as f64 - 1.)
                    * f64::from(p[fx_allpass::PINCH].clamp(-4., 4.));
                let hz = (f64::from(p[fx_allpass::FREQUENCY_HZ]) * octave.exp2() / f64::from(rate))
                    .clamp(0.00001, 0.49);
                *target = (PI * hz).tan();
                if i >= previous {
                    self.current[i] = *target;
                }
            }
            self.key = Some(key);
            self.settled = false;
        }
        if count < previous {
            for channel in &mut self.stages {
                channel[count..].fill(0.);
            }
        }
        self.active = count as u32;
        if !self.settled {
            self.settled = true;
            let step = 1. - (-1. / (f64::from(rate) * 0.001)).exp();
            for i in 0..count {
                let g = &mut self.current[i];
                *g += (self.target[i] - *g) * step;
                if (self.target[i] - *g).abs() <= self.target[i] * 1e-9 {
                    *g = self.target[i];
                }
                self.settled &= *g == self.target[i];
                self.gains[i] = *g / (1. + *g);
            }
        }
        let y = std::array::from_fn(|ch| {
            let mut wet = f64::from(x[ch])
                + f64::from(p[fx_allpass::FEEDBACK].clamp(-0.95, 0.95)) * self.last[ch];
            for (state, gain) in self.stages[ch][..count].iter_mut().zip(&self.gains) {
                let v = (wet - *state) * gain;
                let low = v + *state;
                *state = low + v;
                wet = 2. * low - wet;
            }
            self.last[ch] = wet;
            wet as f32
        });
        wet_mix(x, y, p[fx_allpass::MIX])
    }
}

#[derive(Default)]
struct PitchShift {
    delay: DelayLine,
    phase: f64,
}
payload!(PitchShift, delay, phase);
effect!(PitchShift, 0x50534832, s, rate, {
    s.delay.reset(frames(250., rate) + 4);
    s.phase = 0.;
});
impl PitchShift {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let ratio = ((p[fx_pitch_shift::SEMITONES] + p[fx_pitch_shift::CENTS] * 0.01)
            .clamp(-48., 48.)
            / 12.)
            .exp2();
        let window = p[fx_pitch_shift::WINDOW_MS].clamp(5., 250.) * 0.001 * rate;
        let phase = phase_step(&mut self.phase, (1. - ratio) * rate / window.max(1.), rate);
        let other = (phase + 0.5).fract();
        let a = self.delay.read(1. + phase * window);
        let b = self.delay.read(1. + other * window);
        let w = 0.5 - 0.5 * (TAU * phase).cos();
        self.delay.push(x);
        let shifted = wet_mix(b, a, w);
        wet_mix(
            x,
            shifted,
            p[fx_pitch_shift::MIX] * ((ratio - 1.).abs() * 100.).min(1.),
        )
    }
}

state!(
    struct Sympathetic {
        modes: [[f32; 2]; 24],
        low: f32,
    }
);
effect!(Sympathetic, 0x53594d32, s, _rate, {
    *s = Self::default();
});
impl Sympathetic {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let input = 0.5 * (x[0] + x[1]);
        let low = lowpass(&mut self.low, input, 1800., rate);
        let damping = p[fx_sympathetic::DAMPING].clamp(0., 1.);
        let input = input + damping * (low - input);
        let mut y = [0.; 2];
        for (i, z) in self.modes.iter_mut().enumerate() {
            let f = 82.4069 * (i as f32 / 12.).exp2();
            if f >= rate * 0.45 {
                break;
            }
            let pole = (-6.907755 * (1. + damping * i as f32 / 6.)
                / (p[fx_sympathetic::DECAY_S].clamp(0.01, 30.) * rate))
                .exp();
            let (sin, cos) = (TAU * f / rate).sin_cos();
            let re = pole * (cos * z[0] - sin * z[1]) + (1. - pole) * input;
            z[1] = pole * (sin * z[0] + cos * z[1]);
            z[0] = re;
            let ch = i % 2;
            y[ch] += re * 0.5;
            y[1 - ch] += re * 0.2;
        }
        wet_mix(
            x,
            y.map(|v| v * db_gain(p[fx_sympathetic::GAIN_DB].clamp(-96., 36.))),
            p[fx_sympathetic::MIX],
        )
    }
}

state!(
    struct Grain {
        position: f64,
        age: u32,
        length: u32,
        step: f64,
        pan: f32,
    }
);
#[derive(Default)]
struct Granular {
    line: DelayLine,
    grains: [Grain; 16],
    spawn: f64,
    rng: u32,
}
payload!(Granular, line, grains, spawn, rng);
effect!(Granular, 0x47524e32, s, rate, {
    s.line.reset(frames(3000., rate) + 4);
    s.grains.fill(Grain::default());
    s.spawn = 1.;
    s.rng = 0x8bbf3f11;
});
impl Granular {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let length = (p[fx_granular::GRAIN_MS].clamp(5., 300.) * 0.001 * rate)
            .round()
            .max(2.) as u32;
        if self.spawn >= 1. {
            self.spawn = self.spawn.fract();
            if let Some(grain) = self.grains.iter_mut().find(|g| g.length == 0) {
                let step = f64::from((p[fx_granular::PITCH_ST].clamp(-24., 24.) / 12.).exp2());
                let spray =
                    f64::from(p[fx_granular::SPRAY].clamp(0., 1.) * rate * random(&mut self.rng));
                let back = (step.max(1.) * f64::from(length) + spray + 2.)
                    .min(self.line.capacity() as f64 - 2.);
                *grain = Grain {
                    position: self.line.position() - back,
                    age: 0,
                    length,
                    step,
                    pan: 0.6 * (2. * random(&mut self.rng) - 1.),
                };
            }
        }
        self.spawn += f64::from(p[fx_granular::DENSITY].clamp(0., 150.) / rate);
        let mut wet = [0.; 2];
        let mut weight = 0.;
        for g in self.grains.iter_mut().filter(|g| g.length > 0) {
            let phase = g.age as f32 / g.length as f32;
            let window = 0.5 - 0.5 * (TAU * phase).cos();
            let v = balance(self.line.at(g.position), g.pan);
            for ch in 0..2 {
                wet[ch] += v[ch] * window;
            }
            weight += window;
            g.position += g.step;
            g.age += 1;
            if g.age >= g.length {
                g.length = 0;
            }
        }
        if p[fx_granular::FREEZE] < 0.5 {
            self.line.push(x);
        }
        wet_mix(x, wet.map(|v| v / weight.max(1.)), p[fx_granular::MIX])
    }
}

#[derive(Default)]
struct Stereo {
    delay: DelayLine,
    side_low: f32,
}
payload!(Stereo, delay, side_low);
effect!(Stereo, 0x53544532, s, rate, {
    s.delay.reset(frames(60., rate) + 3);
    s.side_low = 0.;
});
impl Stereo {
    fn sample(&mut self, p: &[f32], rate: f32, mut x: [f32; 2]) -> [f32; 2] {
        let dry = x;
        if p[fx_stereo::HAAS_MS].abs() >= 0.001 {
            let ch = usize::from(p[fx_stereo::HAAS_MS] >= 0.);
            x[ch] = self
                .delay
                .read(p[fx_stereo::HAAS_MS].abs().min(60.) * 0.001 * rate)[ch];
        }
        self.delay.push(dry);
        let mid = 0.5 * (x[0] + x[1]);
        let side = 0.5 * (x[0] - x[1]);
        let bass = lowpass(&mut self.side_low, side, p[fx_stereo::MONO_BELOW_HZ], rate);
        let side = (side
            - if p[fx_stereo::MONO_BELOW_HZ] > 0. {
                bass
            } else {
                0.
            })
            * p[fx_stereo::WIDTH].clamp(0., 4.);
        let pan = p[fx_stereo::PAN].clamp(-1., 1.);
        [
            (mid + side) * (1. - pan).sqrt(),
            (mid - side) * (1. + pan).sqrt(),
        ]
    }
}

fn shaper(x: f32, mode: u32) -> f32 {
    match mode {
        1 => {
            if x >= 0. {
                -(-x).exp_m1()
            } else {
                0.5 * (2. * x).exp_m1()
            }
        }
        2 => x.clamp(-1., 1.),
        3 => 1. - ((x + 1.).rem_euclid(4.) - 2.).abs(),
        4 => x.abs().min(1.),
        _ => x.tanh(),
    }
}
struct Drive {
    up: [Fir; 2],
    down: [Fir; 2],
    dry: DelayLine,
    tone: [f32; 2],
    dc_in: [f32; 2],
    dc_out: [f32; 2],
    stages: usize,
    taps: [f32; FIR_TAPS],
    // Derived gain and filter coefficients; never part of a DSP checkpoint.
    controls: [f32; 6],
    coefficients: [f32; 5],
}
impl Default for Drive {
    fn default() -> Self {
        Self {
            up: Default::default(),
            down: Default::default(),
            dry: DelayLine::default(),
            tone: [0.; 2],
            dc_in: [0.; 2],
            dc_out: [0.; 2],
            stages: 0,
            taps: drive_taps(),
            controls: [f32::NAN; 6],
            coefficients: [0.; 5],
        }
    }
}
payload!(Drive, up, down, dry, tone, dc_in, dc_out);
effect!(
    Drive,
    0x44525634,
    s,
    _rate,
    {
        s.up = Default::default();
        s.down = Default::default();
        s.dry.reset(s.latency_frames() as usize + 3);
        s.tone = [0.; 2];
        s.dc_in = [0.; 2];
        s.dc_out = [0.; 2];
    },
    fn latency_frames(&self) -> u32 {
        [0, 16, 24][self.stages]
    },
    // Advancing the all-zero filter and dry lines changes nothing they will output.
    const STATIC_SILENCE: bool = true;,
    fn advance_silence(&mut self, audio: &AudioBlock<'_>) -> bool {
        if self.tone != [0.; 2]
            || self.dc_in != [0.; 2]
            || self.dc_out != [0.; 2]
            || !self.dry.silent()
            || audio
                .inputs
                .iter()
                .take(2)
                .any(|ch| ch[..audio.frames].iter().any(|&x| x != 0.))
            || self.up[..self.stages]
                .iter()
                .chain(&self.down[..self.stages])
                .any(|f| !f.silent())
        {
            return false;
        }
        self.dry.advance_zeros(audio.frames);
        for stage in 0..self.stages {
            let n = audio.frames * (2 << stage);
            self.up[stage].advance_zeros(n);
            self.down[stage].advance_zeros(n);
        }
        true
    }
);
/// The shared Kaiser half-band used by every 2x oversampling stage outside patches.
pub(crate) fn halfband_taps() -> &'static [f32; FIR_TAPS] {
    static TAPS: std::sync::OnceLock<[f32; FIR_TAPS]> = std::sync::OnceLock::new();
    TAPS.get_or_init(drive_taps)
}
fn drive_taps() -> [f32; FIR_TAPS] {
    fn bessel(x: f64) -> f64 {
        let (mut sum, mut term) = (1., 1.);
        for k in 1..40 {
            term *= (x / (2. * f64::from(k))).powi(2);
            sum += term;
        }
        sum
    }
    let half = (FIR_TAPS / 2) as f64;
    let taps: [f64; FIR_TAPS] = std::array::from_fn(|i| {
        let m = i as f64 - half;
        let sinc = if m == 0. {
            0.5
        } else {
            (PI * 0.5 * m).sin() / (PI * m)
        };
        sinc * bessel(8. * (1. - (m / half).powi(2)).sqrt()) / bessel(8.)
    });
    let dc = taps.iter().sum::<f64>();
    taps.map(|t| (t / dc) as f32)
}
impl Drive {
    fn oversample(&mut self, x: [f32; 2], shape: impl Fn(f32) -> f32 + Copy) -> [f32; 2] {
        if self.stages == 0 {
            return x.map(shape);
        }
        let mut outer = self.up[0].upsample(x, &self.taps);
        for item in &mut outer {
            *item = if self.stages == 2 {
                let inner = self.up[1].upsample(*item, &self.taps).map(|p| p.map(shape));
                self.down[1].decimate(inner, &self.taps)
            } else {
                item.map(shape)
            };
        }
        self.down[0].decimate(outer, &self.taps)
    }

    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let mode = p[fx_drive::MODE].round() as u32;
        let drive = p[fx_drive::DRIVE].clamp(0., 64.);
        // A place on the curve, not a share of the drive: the curves are
        // steep up to 1, and a bias further out would swallow quiet signal.
        let bias = p[fx_drive::ASYMMETRY].clamp(-1., 1.);
        let controls = [
            drive,
            p[fx_drive::MODE],
            bias,
            p[fx_drive::TONE_HZ],
            p[fx_drive::OUTPUT_DB],
            rate,
        ];
        if self.controls != controls {
            self.controls = controls;
            self.coefficients = [
                if mode == 0 {
                    drive.tanh().max(1e-8)
                } else {
                    1.
                },
                shaper(bias, mode),
                (-TAU * 10. / rate).exp(),
                -(-TAU * (p[fx_drive::TONE_HZ] / rate).clamp(0., 0.49)).exp_m1(),
                db_gain(p[fx_drive::OUTPUT_DB].clamp(-96., 36.)),
            ];
        }
        let [norm, offset, pole, tone, gain] = self.coefficients;
        let shape = |v| {
            if mode == 0 && drive == 1. && bias == 0. {
                v
            } else {
                (shaper(v * drive + bias, mode) - offset) / norm
            }
        };
        let latency = self.latency_frames();
        let dry = if latency == 0 {
            x
        } else {
            self.dry.read(latency as f32)
        };
        self.dry.push(x);
        let mut wet = self.oversample(x, shape);
        if mode == 0 && drive == 1. && bias == 0. {
            wet = dry;
        }
        for (ch, sample) in wet.iter_mut().enumerate() {
            if bias != 0. {
                let blocked = *sample - self.dc_in[ch] + pole * self.dc_out[ch];
                self.dc_in[ch] = *sample;
                self.dc_out[ch] = blocked;
                *sample = blocked;
            }
            if p[fx_drive::TONE_HZ] < 19500. {
                self.tone[ch] += tone * (*sample - self.tone[ch]);
                *sample = self.tone[ch];
            } else {
                self.tone[ch] = *sample;
            }
        }
        wet_mix(dry, wet, p[fx_drive::MIX]).map(|v| v * gain)
    }
}

const TAPE_OS_LATENCY: u32 = 16;

#[derive(Default)]
struct Tape {
    up: Fir,
    down: Fir,
    dry: DelayLine,
    delay: DelayLine,
    phase: [f64; 2],
    low: [f32; 2],
    rng: u32,
    initial_center_ms: f32,
    initial_center_frames: u32,
}
payload!(Tape, up, down, dry, delay, phase, low, rng);
effect!(
    Tape,
    0x54415033,
    s,
    rate,
    {
        s.up = Fir::default();
        s.down = Fir::default();
        s.initial_center_frames =
            (f64::from(s.initial_center_ms) * 0.001 * f64::from(rate)).round() as u32;
        s.dry
            .reset(TAPE_OS_LATENCY as usize + frames(20., rate) + 4);
        s.delay.reset(frames(40., rate) + 4);
        s.phase = [0.; 2];
        s.low = [0.; 2];
        s.rng = 0xdd1f4831;
    },
    fn latency_frames(&self) -> u32 {
        TAPE_OS_LATENCY + self.initial_center_frames
    }
);
impl Tape {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let wow_hz = p[fx_tape::WOW_HZ].clamp(0., 20.);
        let flutter_hz = p[fx_tape::FLUTTER_HZ].clamp(0., 150.);
        let wow = if wow_hz > 0. {
            TAU * phase_step(&mut self.phase[0], wow_hz, rate)
        } else {
            0.
        };
        let flutter = if flutter_hz > 0. {
            TAU * phase_step(&mut self.phase[1], flutter_hz, rate)
        } else {
            0.
        };
        let depth = [
            p[fx_tape::WOW_DEPTH].clamp(0., 10.),
            p[fx_tape::FLUTTER_DEPTH].clamp(0., 5.),
        ];
        let mod_active = depth[0] > 0. || depth[1] > 0.;
        let center_frames = if mod_active {
            (1. + depth[0] + depth[1]) * rate * 0.001
        } else {
            0.
        };

        // Delay-compensate the dry branch for 2x oversampler latency plus center tape delay.
        let dry = self.dry.read(TAPE_OS_LATENCY as f32 + center_frames);
        self.dry.push(x);

        // 2x halfband oversampling around the nonlinear tanh tape saturator.
        let drive = p[fx_tape::DRIVE].clamp(0.01, 64.);
        let norm = drive.tanh().max(0.01);
        let taps = halfband_taps();
        let up = self
            .up
            .upsample(x, taps)
            .map(|pair| pair.map(|v| (drive * v).tanh() / norm));
        let saturated = self.down.decimate(up, taps);
        self.delay.push(saturated);

        let noise = db_gain(p[fx_tape::HISS_DB].clamp(-160., -12.));
        let tone_hz = p[fx_tape::TONE_HZ];
        let wet = std::array::from_fn(|ch| {
            let tapped = if mod_active {
                let wow_j = if wow_hz > 0. {
                    depth[0] * (wow + ch as f32 * 0.19).sin()
                } else {
                    0.
                };
                let flutter_j = if flutter_hz > 0. {
                    depth[1] * (flutter + ch as f32 * 0.4).sin()
                } else {
                    0.
                };
                let back = (1. + center_frames + (wow_j + flutter_j) * rate * 0.001).max(1.);
                self.delay.read(back)[ch]
            } else {
                saturated[ch]
            };
            let shaped = if tone_hz < 19500. {
                lowpass(&mut self.low[ch], tapped, tone_hz, rate)
            } else {
                self.low[ch] = tapped;
                tapped
            };
            shaped + noise * (2. * random(&mut self.rng) - 1.)
        });
        wet_mix(dry, wet, p[fx_tape::MIX])
    }
}

const SPRINGS_MS: [f32; 3] = [31.7, 38.9, 44.3];

#[derive(Default)]
struct Spring {
    lines: Vec<DelayLine>,
    phase: [f64; 3],
    dispersion: [[f32; 8]; 2],
    damping: [f32; 3],
    input_low: [f32; 2],
}
payload!(Spring, lines, phase, dispersion, damping, input_low);
effect!(Spring, 0x53505232, s, rate, {
    s.lines.resize_with(3, DelayLine::default);
    for (line, ms) in s.lines.iter_mut().zip(SPRINGS_MS) {
        line.reset(frames(ms + 2., rate) + 4);
    }
    s.phase = [0.; 3];
    s.dispersion = [[0.; 8]; 2];
    s.damping = [0.; 3];
    s.input_low = [0.; 2];
});
impl Spring {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let boing = p[fx_spring::BOING].clamp(0., 1.);
        let decay = p[fx_spring::DECAY].clamp(0.05, 20.);
        let damping = p[fx_spring::DAMPING].clamp(0., 1.);
        let freq = 10_000. * (1. - 0.95 * damping).powi(2) + 350.;
        let excitation: [f32; 2] = std::array::from_fn(|ch| {
            let dry = x[ch] - lowpass(&mut self.input_low[ch], x[ch], 80., rate);
            let mut y = (dry * 1.7).tanh();
            let c = 0.16 + 0.56 * boing + ch as f32 * 0.018;
            for z in &mut self.dispersion[ch] {
                y = allpass(z, y, c);
            }
            y
        });
        let y: [f32; 3] = std::array::from_fn(|i| {
            let phase = phase_step(&mut self.phase[i], [0.73, 1.07, 1.31][i], rate);
            self.lines[i].read((SPRINGS_MS[i] + (TAU * phase).sin() * boing * 0.28) * rate * 0.001)
                [0]
        });
        let cross = y.iter().sum::<f32>() / 3.;
        let drives = [
            excitation[0],
            0.5 * (excitation[0] + excitation[1]),
            excitation[1],
        ];
        for i in 0..3 {
            let feedback = (-6.907755 * SPRINGS_MS[i] * 0.001 / decay).exp();
            let v = lowpass(&mut self.damping[i], 0.9 * y[i] - 0.1 * cross, freq, rate);
            self.lines[i].push([0.35 * drives[i] + feedback * v; 2]);
        }
        wet_mix(
            x,
            [y[0] + 0.45 * y[1], y[2] + 0.45 * y[1]],
            p[fx_spring::MIX],
        )
    }
}

#[derive(Default)]
struct Rotary {
    horn: DelayLine,
    drum: DelayLine,
    crossover: [f32; 2],
    phase: [f64; 2],
    speed: [f32; 2],
}
payload!(Rotary, horn, drum, crossover, phase, speed);
effect!(Rotary, 0x524f5432, s, rate, {
    s.horn.reset(frames(16., rate) + 3);
    s.drum.reset(frames(16., rate) + 3);
    s.crossover = [0.; 2];
    s.phase = [0., 0.37];
    s.speed = [0.; 2];
});
impl Rotary {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let drive = p[fx_rotary::DRIVE].clamp(0., 32.);
        let input = 0.5 * (x[0] + x[1]);
        let input = if drive <= 0.001 {
            input
        } else {
            (drive * input).tanh() / drive.tanh()
        };
        let low = lowpass(&mut self.crossover[0], input, 800., rate);
        let low = lowpass(&mut self.crossover[1], low, 800., rate);
        self.horn.push([input - low; 2]);
        self.drum.push([low; 2]);
        let mut y = [0.; 2];
        for (i, line) in [&self.horn, &self.drum].into_iter().enumerate() {
            let target = p[fx_rotary::SPEED_HZ].clamp(0., 16.) * [1., 0.79][i];
            let accel = [7., 3.5][i] / rate;
            self.speed[i] += (target - self.speed[i]).clamp(-accel, accel);
            let ph = phase_step(&mut self.phase[i], self.speed[i], rate);
            let depth = p[[fx_rotary::HORN_DEPTH, fx_rotary::DRUM_DEPTH][i]].clamp(0., 1.);
            for (ch, v) in y.iter_mut().enumerate() {
                let facing = (TAU * (ph + if ch == 0 { 0.16 } else { -0.16 })).cos();
                let delay = 1. + (5. - facing * depth * [2.8, 1.6][i]) * 0.001 * rate;
                *v += line.read(delay)[ch] * (1. - 0.42 * depth * (1. - facing));
            }
        }
        wet_mix(x, y, p[fx_rotary::MIX])
    }
}

fn filter_mode(state: &mut FilterState, x: f32, f: f32, q: f32, mode: u32, rate: f32) -> f32 {
    if mode == 3 {
        x - state.filter(x, f, q, 2, rate) / q
    } else {
        state.filter(x, f, q, mode, rate)
    }
}
state!(
    struct EnvelopeFilter {
        envelope: f32,
        filters: [FilterState; 2],
    }
);
effect!(EnvelopeFilter, 0x454e4632, s, _rate, {
    *s = Self::default();
});
impl EnvelopeFilter {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        self.envelope = follow(
            self.envelope,
            peak(x),
            p[fx_envelope_filter::ATTACK_MS],
            p[fx_envelope_filter::RELEASE_MS],
            rate,
        );
        let f = p[fx_envelope_filter::BASE_HZ].clamp(0., rate)
            + p[fx_envelope_filter::RANGE_HZ].clamp(-rate, rate)
                * (p[fx_envelope_filter::SENSITIVITY].clamp(0., 100.) * self.envelope)
                    .clamp(0., 1.);
        let q = p[fx_envelope_filter::Q].clamp(0.1, 30.);
        let mode = p[fx_envelope_filter::MODE].round() as u32;
        let y =
            std::array::from_fn(|ch| filter_mode(&mut self.filters[ch], x[ch], f, q, mode, rate));
        wet_mix(x, y, p[fx_envelope_filter::MIX])
    }
}

state!(
    struct Bitcrusher {
        held: [f32; 2],
        remaining: f64,
        period: f64,
    }
);
effect!(Bitcrusher, 0x42544333, s, _rate, {
    *s = Self::default();
    s.period = 1.;
});
impl Bitcrusher {
    fn sample(&mut self, p: &[f32], _: f32, x: [f32; 2]) -> [f32; 2] {
        let period = f64::from(p[fx_bitcrusher::DOWNSAMPLE].clamp(1., 256.));
        if self.period != period {
            self.remaining *= period / self.period;
            self.period = period;
        }
        if self.remaining <= 1e-9 {
            self.held = x;
            self.remaining += period;
        }
        self.remaining -= 1.;
        let scale = (p[fx_bitcrusher::BITS].clamp(1., 24.) - 1.).exp2();
        let wet = self.held.map(|v| (v * scale).round() / scale);
        wet_mix(x, wet, p[fx_bitcrusher::MIX])
    }
}

state!(
    struct DynamicEq {
        eq: [Biquad; 2],
        det_filter: [FilterState; 2],
        envelope: f64,
    }
);
impl Dsp for DynamicEq {
    const MAGIC: u32 = 0x44595135;
    const SIDECHAIN_CHANNELS: usize = 2;
    fn sample(
        &mut self,
        p: &crate::processor::Params,
        rate: f32,
        x: [f32; 2],
        key: [f32; 2],
    ) -> [f32; 2] {
        let x = x.map(safe);
        let key_safe = key.map(safe);
        let freq = p[fx_dynamic_eq::FREQUENCY_HZ];
        let q = p[fx_dynamic_eq::Q].clamp(0.1, 30.);
        let mode = (p[fx_dynamic_eq::MODE].round() as u32).min(3);
        let broadband = p[fx_dynamic_eq::DETECT_MODE] >= 0.5;
        let filtered_key = std::array::from_fn(|ch| match mode {
            // LowShelf: 2-pole SVF lowpass detector
            1 => self.det_filter[ch].filter(key_safe[ch], freq, q.clamp(0.4, 1.414), 0, rate),
            // HighShelf: 2-pole SVF highpass detector
            2 => self.det_filter[ch].filter(key_safe[ch], freq, q.clamp(0.4, 1.414), 1, rate),
            // Bell / Peak: unity-peak-gain 2-pole SVF bandpass detector (band / q)
            _ => self.det_filter[ch].filter(key_safe[ch], freq, q, 2, rate) / q,
        });
        let detector = f64::from(peak(if broadband { key_safe } else { filtered_key }));
        let ms = if detector > self.envelope {
            p[fx_dynamic_eq::ATTACK_MS]
        } else {
            p[fx_dynamic_eq::RELEASE_MS]
        };
        self.envelope = envelope_step(
            self.envelope,
            detector,
            time_coefficient(f64::from(ms), rate),
        );
        let over = db_level(self.envelope) - f64::from(p[fx_dynamic_eq::THRESHOLD_DB]);
        let knee = if over <= -3. {
            0.
        } else if over >= 3. {
            over
        } else {
            (over + 3.).powi(2) / 12.
        };
        let cut = (knee * (1. - f64::from(p[fx_dynamic_eq::RATIO].clamp(1., 40.)).recip()))
            .min(f64::from(p[fx_dynamic_eq::MAX_CUT_DB].abs().min(60.)));
        let coeff = eq_coeff(
            freq,
            q,
            -(cut as f32),
            if mode == 3 { 0 } else { mode },
            rate,
        );
        std::array::from_fn(|ch| safe(self.eq[ch].tick(x[ch], coeff)))
    }
}

fn time_coefficient(ms: f64, rate: f32) -> f64 {
    (-1. / (ms.max(0.05) * 0.001 * f64::from(rate))).exp()
}

fn envelope_step(previous: f64, input: f64, coefficient: f64) -> f64 {
    let value = input + coefficient * (previous - input);
    if value.abs() < 1e-24 { 0. } else { value }
}

fn db_level(x: f64) -> f64 {
    20. * x.max(1e-12).log10()
}

state!(
    struct Transient {
        envelopes: [f64; 3],
        gain_db: f64,
        times: crate::state::Derived<[f32; 3]>,
        coefficients: crate::state::Derived<[[f64; 2]; 3]>,
        smooth: crate::state::Derived<f64>,
    }
);
effect!(Transient, 0x54524133, s, _rate, {
    *s = Self::default();
});
impl Transient {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let times = [p[fx_transient::FAST_MS], p[fx_transient::SLOW_MS], rate];
        if self.times.0 != times {
            self.times.0 = times;
            let attack = f64::from(p[fx_transient::FAST_MS].clamp(0.5, 50.));
            let release = f64::from(p[fx_transient::SLOW_MS].clamp(10., 300.));
            self.coefficients.0 = [
                [0.15, attack],
                [attack * 3.5, release],
                [release * 0.45, release * 3.2],
            ]
            .map(|times| times.map(|ms| time_coefficient(ms, rate)));
            self.smooth.0 = time_coefficient(3., rate);
        }
        let input = f64::from(peak(x));
        for (env, coefficients) in self.envelopes.iter_mut().zip(self.coefficients.0) {
            *env = envelope_step(*env, input, coefficients[usize::from(input <= *env)]);
        }
        let [fast, medium, slow] = self.envelopes.map(db_level);
        let attack = ((fast - medium).max(0.) / 10.).tanh();
        let sustain = ((slow - fast).max(0.) / 14.).tanh();
        let floor = ((fast.max(slow) + 78.) / 6.).clamp(0., 1.);
        let gate = floor * floor * (3. - 2. * floor);
        let target = gate
            * (attack * f64::from(p[fx_transient::ATTACK].clamp(-36., 36.))
                + sustain * f64::from(p[fx_transient::SUSTAIN].clamp(-36., 36.)));
        self.gain_db = envelope_step(self.gain_db, target.clamp(-24., 24.), self.smooth.0);
        let gain = 10f64.powf(self.gain_db / 20.);
        wet_mix(
            x,
            x.map(|v| {
                let wet = f64::from(v) * gain;
                let amplitude = wet.abs();
                if amplitude <= 2. {
                    wet as f32
                } else {
                    (wet.signum() * (2. + (amplitude - 2.).tanh())) as f32
                }
            }),
            p[fx_transient::MIX],
        )
    }
}

state!(
    struct MorphFilter {
        filters: [FilterState; 2],
        z_plane: ZPlane,
    }
);
effect!(MorphFilter, 0x4d4f5233, s, _rate, {
    *s = Self::default();
});
impl MorphFilter {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        if p[fx_morph_filter::PRESET].round() < 6. {
            return self.z_plane.tick(p, rate, x);
        }
        let morph = p[fx_morph_filter::MORPH].clamp(0., 1.5) * 2.;
        let i = (morph as usize).min(2);
        let mix = morph - i as f32;
        let q = p[fx_morph_filter::Q].clamp(0.1, 30.);
        let drive = p[fx_morph_filter::DRIVE].clamp(0., 32.);
        let y = std::array::from_fn(|ch| {
            let v = if drive <= 0.001 {
                x[ch]
            } else {
                (x[ch] * drive).tanh() / drive.tanh()
            };
            let filter = &mut self.filters[ch];
            let previous = *filter;
            let low = filter.filter(v, p[fx_morph_filter::CUTOFF_HZ], q, 0, rate);
            let band = 0.5 * (filter.ic1 + previous.ic1);
            let high = v - band / q - low;
            let modes = [low, band / q, high, high + low];
            modes[i] + (modes[i + 1] - modes[i]) * mix
        });
        wet_mix(x, y, p[fx_morph_filter::MIX])
    }
}

const BRANCH_STAGES: usize = 6;
/// Complete elliptic integral of the first kind K(m) via arithmetic-geometric mean.
fn ellipk_agm(m: f64) -> f64 {
    let mut a = 1.0_f64;
    let mut b = (1.0 - m).max(1e-30).sqrt();
    for _ in 0..32 {
        let next_a = 0.5 * (a + b);
        let next_b = (a * b).sqrt();
        if (next_a - next_b).abs() <= 1e-15 * next_a {
            a = next_a;
            break;
        }
        a = next_a;
        b = next_b;
    }
    PI / (2.0 * a)
}

/// Jacobi elliptic `cn(u, m) / sn(u, m)` via descending Landen transformation.
fn ellip_cn_over_sn(u: f64, m: f64) -> f64 {
    let mut a = [0.0_f64; 32];
    let mut c = [0.0_f64; 32];
    a[0] = 1.0;
    let mut b_cur = (1.0 - m).max(1e-30).sqrt();
    c[0] = m.max(0.0).sqrt();
    let mut n = 0usize;
    while n + 1 < a.len() && c[n].abs() > 1e-15 {
        let an = a[n];
        let bn = b_cur;
        a[n + 1] = 0.5 * (an + bn);
        b_cur = (an * bn).sqrt();
        c[n + 1] = 0.5 * (an - bn);
        n += 1;
    }
    let mut phi = (1u64 << n) as f64 * a[n] * u;
    for k in (1..=n).rev() {
        let ratio = (c[k] / a[k] * phi.sin()).clamp(-1.0, 1.0);
        phi = 0.5 * (phi + ratio.asin());
    }
    let (sn, cn) = phi.sin_cos();
    cn / sn.max(1e-30)
}

/// Design a 12-pole (6+6) equal-ripple 90-degree phase-splitting allpass pair
/// over `[f_lo, f_hi]` warped through the bilinear transform at `sample_rate`.
fn design_hilbert_12(sample_rate: f64) -> ([f64; BRANCH_STAGES], [f64; BRANCH_STAGES]) {
    let f_lo = 20.0_f64.min(sample_rate * 0.05).max(1.0);
    let f_hi = 20_000.0_f64.min(sample_rate * 0.47).max(f_lo * 2.0);
    let f_min = (PI * f_lo / sample_rate).tan();
    let f_max = (PI * f_hi / sample_rate).tan();
    let kp = (f_min / f_max).clamp(1e-9, 0.999);
    let m = 1.0 - kp * kp;
    let big_k = ellipk_agm(m);

    let mut gains_i = [0.0_f64; BRANCH_STAGES];
    let mut gains_q = [0.0_f64; BRANCH_STAGES];
    let total = (BRANCH_STAGES * 2) as f64;
    for r in 1..=(BRANCH_STAGES * 2) {
        let u = (2 * r - 1) as f64 * big_k / (2.0 * total);
        let g = (f_max * ellip_cn_over_sn(u, m)).max(1e-12);
        let alpha = g / (1.0 + g);
        let idx = (r - 1) / 2;
        if r % 2 == 1 {
            gains_i[idx] = alpha;
        } else {
            gains_q[idx] = alpha;
        }
    }
    (gains_i, gains_q)
}

#[inline]
fn allpass_cascade(
    gains: &[f64; BRANCH_STAGES],
    state: &mut [f64; BRANCH_STAGES],
    mut x: f64,
) -> f64 {
    for k in 0..BRANCH_STAGES {
        let s = state[k];
        let v = (x - s) * gains[k];
        let lp = v + s;
        state[k] = lp + v;
        x = 2.0 * lp - x;
    }
    x
}

#[derive(Default)]
struct FrequencyShift {
    gains: [[f64; BRANCH_STAGES]; 2],
    state_i: [[f64; BRANCH_STAGES]; 2],
    state_q: [[f64; BRANCH_STAGES]; 2],
    phase: [f64; 2],
    last: [f32; 2],
}
payload!(FrequencyShift, state_i, state_q, phase, last);
effect!(FrequencyShift, 0x46515332, s, rate, {
    *s = Self::default();
    let (i, q) = design_hilbert_12(f64::from(rate.max(1)));
    s.gains = [i, q];
});
impl FrequencyShift {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let y = std::array::from_fn(|ch| {
            let v =
                f64::from(x[ch] + p[fx_freq_shift::FEEDBACK].clamp(-0.95, 0.95) * self.last[ch]);
            let a = allpass_cascade(&self.gains[0], &mut self.state_i[ch], v);
            let b = allpass_cascade(&self.gains[1], &mut self.state_q[ch], v);
            let hz = p[fx_freq_shift::SHIFT_HZ]
                + p[fx_freq_shift::STEREO_OFFSET_HZ] * if ch == 0 { 1. } else { -1. };
            let phase = phase_step(
                &mut self.phase[ch],
                hz.clamp(-rate * 0.49, rate * 0.49),
                rate,
            );
            let (sin, cos) = (std::f64::consts::TAU * f64::from(phase)).sin_cos();
            let wet = safe((a * cos - b * sin) as f32);
            self.last[ch] = wet;
            wet
        });
        wet_mix(x, y, p[fx_freq_shift::MIX])
    }
}

state!(
    struct FrozenFrame {
        epoch: u64,
        sample: [f32; 2],
    }
);
state!(
    struct StutterGhost {
        position: f64,
        speed: f64,
        gain: f32,
        remaining: f64,
        length: f64,
        live: bool,
        frozen: bool,
    }
);

#[derive(Default)]
struct Stutter {
    line: DelayLine,
    frozen: Vec<FrozenFrame>,
    epoch: u64,
    holding: bool,
    anchor: f64,
    initial_loop_len: f64,
    phase: f64,
    speed: f64,
    ghost: StutterGhost,
}
payload!(
    Stutter,
    line,
    frozen,
    epoch,
    holding,
    anchor,
    initial_loop_len,
    phase,
    speed,
    ghost
);
// The magic changed when the inactive path stopped buffering varispeed live audio.
effect!(
    Stutter,
    0x53545535,
    s,
    rate,
    {
        s.line.reset(frames(16100., rate) + 16);
        s.frozen.resize(s.line.capacity(), FrozenFrame::default());
        s.frozen.fill(FrozenFrame::default());
        s.epoch = 0;
        s.holding = false;
        s.anchor = 0.;
        s.initial_loop_len = 0.;
        s.phase = 0.;
        s.speed = 1.;
        s.ghost = StutterGhost::default();
    },
    const DURATION: Option<usize> = Some(fx_stutter::SLICE_S);,
    fn held_duration(&self, rate: u32) -> Option<f32> {
        self.holding
            .then(|| (self.initial_loop_len / f64::from(rate)) as f32)
    }
);

fn stop_fade(speed: f64) -> f32 {
    (speed.abs() / 0.02).min(1.) as f32
}

fn hann(fraction: f64) -> f32 {
    (0.5 * (1. - (PI * fraction).cos())) as f32
}

impl Stutter {
    fn start_ghost(&mut self, ghost: StutterGhost, fade: f64) {
        if fade >= 1. {
            self.ghost = StutterGhost {
                length: fade,
                remaining: fade,
                ..ghost
            };
        }
    }

    fn start_live_ghost(&mut self, fade: f64) {
        self.start_ghost(
            StutterGhost {
                live: true,
                gain: 1.,
                ..Default::default()
            },
            fade,
        );
    }

    fn start_buffer_ghost(&mut self, position: f64, speed: f64, frozen: bool, fade: f64) {
        self.start_ghost(
            StutterGhost {
                position,
                speed,
                frozen,
                gain: stop_fade(speed),
                ..Default::default()
            },
            fade,
        );
    }

    fn captured_frame(&self, i: usize) -> [f32; 2] {
        let frame = self.frozen[i];
        if frame.epoch == self.epoch {
            frame.sample
        } else {
            self.line.frame_at(i)
        }
    }

    fn captured(&self, position: f64) -> [f32; 2] {
        self.line.cubic_with(position, |i| self.captured_frame(i))
    }

    fn push(&mut self, x: [f32; 2]) {
        if self.holding || (self.ghost.frozen && self.ghost.remaining > 0.) {
            // Save each captured frame before the live write head first overwrites it.
            let i = self.line.position() as usize;
            if self.frozen[i].epoch != self.epoch {
                self.frozen[i] = FrozenFrame {
                    epoch: self.epoch,
                    sample: self.line.frame_at(i),
                };
            }
        }
        self.line.push(x);
    }

    fn crossfade(&mut self, x: [f32; 2], wet: [f32; 2], speed: f64) -> [f32; 2] {
        let ghost = self.ghost;
        if ghost.remaining <= 0. {
            return wet;
        }
        let outgoing = if ghost.live {
            x
        } else if ghost.frozen {
            self.captured(ghost.position)
        } else {
            self.line.cubic_at(ghost.position)
        };
        self.ghost.position =
            (ghost.position + ghost.speed).rem_euclid(self.line.capacity() as f64);
        self.ghost.remaining = (ghost.remaining - 1.).max(0.);
        let gain = ghost.gain.min(stop_fade(speed));
        let weight = hann(1. - ghost.remaining / ghost.length);
        core::array::from_fn(|ch| outgoing[ch] * gain * (1. - weight) + wet[ch] * weight)
    }

    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let capacity = self.line.capacity() as f64;
        let max = capacity - 16.;
        let length =
            (f64::from(p[fx_stutter::SLICE_S].clamp(0.005, 4.)) * f64::from(rate)).clamp(16., max);
        let fade = (0.004 * f64::from(rate)).min(length * 0.45);
        let reverse = if p[fx_stutter::REVERSE] >= 0.5 {
            -1.
        } else {
            1.
        };
        let speed = f64::from(
            p[fx_stutter::RATE].clamp(-2., 4.)
                * reverse
                * (1. - p[fx_stutter::TAPE_STOP].clamp(0., 1.)),
        );
        let active = p[fx_stutter::ACTIVE] >= 0.5;

        if active && !self.holding {
            let write = self.line.position();
            self.start_live_ghost(fade);
            self.epoch = self.epoch.wrapping_add(1);
            self.anchor = write;
            self.initial_loop_len = length;
            self.phase = if speed < 0. { length - 1. } else { 0. };
            self.holding = true;
        }

        let start = self.anchor - self.initial_loop_len.max(length);
        let wet = if active {
            if self.phase >= length || self.phase < 0. {
                self.phase = self.phase.rem_euclid(length);
            }
            let position = start + self.phase;
            let mut wet = self.captured(position);
            if speed > 0. && fade >= 1. && self.phase >= length - fade {
                let weight = hann((self.phase - (length - fade)) / fade);
                let pre = self.captured(position - length);
                wet = core::array::from_fn(|ch| wet[ch] * (1. - weight) + pre[ch] * weight);
            }

            let feedback = p[fx_stutter::FEEDBACK].clamp(-0.95, 0.95);
            if feedback != 0. {
                let i = position.round().rem_euclid(capacity) as usize % self.frozen.len();
                let sample = self.captured_frame(i);
                self.frozen[i] = FrozenFrame {
                    epoch: self.epoch,
                    sample: core::array::from_fn(|ch| {
                        (sample[ch] + wet[ch] * feedback).clamp(-16., 16.)
                    }),
                };
            }

            self.phase += speed;
            if self.phase < 0. {
                self.start_buffer_ghost(start + self.phase, speed, true, fade);
            }
            if self.phase >= length || self.phase < 0. {
                self.phase = self.phase.rem_euclid(length);
            }
            self.push(x);
            wet.map(|v| v * stop_fade(speed))
        } else {
            if self.holding {
                self.start_buffer_ghost(
                    start + self.phase.rem_euclid(length),
                    self.speed,
                    true,
                    fade,
                );
                self.holding = false;
            }
            // Inactive means a clean dry pass: `rate` and `tape_stop` only shape the held slice.
            self.push(x);
            x
        };

        let fading = self.ghost.remaining > 0.;
        let wet = self.crossfade(x, wet, speed);
        self.speed = speed;
        if !active && !fading {
            return x;
        }
        let mix = p[fx_stutter::MIX].clamp(0., 1.);
        core::array::from_fn(|ch| x[ch] * (1. - mix) + wet[ch] * mix)
    }
}

state!(
    struct Gate {
        gain: f32,
        hold: u32,
        initialized: u32,
    }
);
effect!(Gate, 0x47415432, s, _rate, {
    *s = Self::default();
});
impl Gate {
    fn sample(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let floor = -p[fx_gate::RANGE_DB].abs().min(120.);
        let delta = level(peak(x)) - p[fx_gate::THRESHOLD_DB];
        if delta >= 0. {
            self.hold = (p[fx_gate::HOLD_MS].clamp(0., 5000.) * 0.001 * rate) as u32;
        }
        let target = if self.hold > 0 {
            self.hold -= 1;
            1.
        } else {
            db_gain((delta.min(0.) * (p[fx_gate::RATIO].clamp(1., 40.) - 1.)).max(floor))
        };
        if self.initialized == 0 {
            self.gain = db_gain(floor);
            self.initialized = 1;
        }
        self.gain += smoothing(
            if target > self.gain {
                p[fx_gate::ATTACK_MS]
            } else {
                p[fx_gate::RELEASE_MS]
            },
            rate,
        ) * (target - self.gain);
        x.map(|v| v * self.gain)
    }
}

pub(crate) fn create(
    kind: &str,
    id: NodeId,
    rate: u32,
    params: Vec<f32>,
    timing: Option<crate::engine::BeatTime>,
) -> Option<Box<dyn AudioKernel>> {
    macro_rules! boxed {
        ($ty:ty) => {
            Box::new(make_unit::<$ty>(id, rate, params))
        };
    }
    Some(match kind {
        "fx.limiter" => {
            let mut limiter = Limiter {
                initial_ms: params[fx_limiter::LOOKAHEAD_MS].clamp(0., 100.),
                ..Limiter::default()
            };
            limiter.reset(rate);
            Box::new(Lookahead(Engine::build(id, rate, limiter, params)))
        }
        "fx.chorus" => boxed!(Chorus),
        "fx.allpass" => boxed!(Disperser),
        "fx.pitch_shift" => boxed!(PitchShift),
        "fx.sympathetic" => boxed!(Sympathetic),
        "fx.granular" => boxed!(Granular),
        "fx.stereo" => boxed!(Stereo),
        "fx.drive" => {
            let stages = match params[fx_drive::OVERSAMPLE].round() as u32 {
                0 | 1 => 0,
                2 | 3 => 1,
                _ => 2,
            };
            let mut unit = Drive {
                stages,
                ..Drive::default()
            };
            unit.reset(rate);
            Box::new(Engine::build(id, rate, unit, params))
        }
        "fx.tape" => {
            let wow_depth = params[fx_tape::WOW_DEPTH].clamp(0., 10.);
            let flutter_depth = params[fx_tape::FLUTTER_DEPTH].clamp(0., 5.);
            let initial_center_ms = if wow_depth == 0. && flutter_depth == 0. {
                0.
            } else {
                1. + wow_depth + flutter_depth
            };
            let mut unit = Tape {
                initial_center_ms,
                ..Tape::default()
            };
            unit.reset(rate);
            Box::new(Engine::build(id, rate, unit, params))
        }
        "fx.spring" => boxed!(Spring),
        "fx.rotary" => boxed!(Rotary),
        "fx.envelope_filter" => boxed!(EnvelopeFilter),
        "fx.bitcrusher" => boxed!(Bitcrusher),
        "fx.dynamic_eq" => Box::new(Processor::<DynamicEq>::build(id, rate, &params)),
        "fx.transient" => boxed!(Transient),
        "fx.morph_filter" => boxed!(MorphFilter),
        "fx.freq_shift" => boxed!(FrequencyShift),
        "fx.stutter" => Box::new(make_unit::<Stutter>(id, rate, params).with_timing(timing)),
        "fx.gate" => boxed!(Gate),
        _ => return None,
    })
}
