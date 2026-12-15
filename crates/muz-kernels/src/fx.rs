use super::processor::*;
use crate::registry::catalogue_defaults;
use crate::{creative_fx::halfband_taps, patch_interp::Fir};
use muz_types::NodeId;
use muz_types::devices::param::{fx_delay, fx_eq, fx_gain};
#[derive(Clone, Copy, Debug)]
pub enum FilterMode {
    LowPass,
    HighPass,
    BandPass,
}
state!(
    pub(crate) struct FilterState {
        ic1: f32,
        ic2: f32,
    }
);
impl FilterState {
    pub(crate) fn filter(&mut self, input: f32, cutoff: f32, q: f32, mode: u32, rate: f32) -> f32 {
        let g = (std::f32::consts::PI * (cutoff / rate).clamp(0.00001, 0.48)).tan();
        let k = q.clamp(0.1, 30.).recip();
        self.with_coefficients(input, g, k, mode)
    }
    pub(crate) fn with_coefficients(&mut self, input: f32, g: f32, k: f32, mode: u32) -> f32 {
        let band = (self.ic1 + g * (input - self.ic2)) / (1. + g * (g + k));
        let low = self.ic2 + g * band;
        self.ic1 = 2. * band - self.ic1;
        self.ic2 = 2. * low - self.ic2;
        match mode {
            1 => input - k * band - low,
            2 => band,
            _ => low,
        }
    }
}
state!(
    pub struct Svf {
        coeff: crate::state::Derived<(f32, f32, u32)>,
        filters: [FilterState; 2],
    }
);
pub type SvfFilterKernel = Processor<Svf>;
impl Processor<Svf> {
    pub fn new(id: NodeId, rate: u32, mode: FilterMode) -> Self {
        let type_id = match mode {
            FilterMode::LowPass => "fx.lp",
            FilterMode::HighPass => "fx.hp",
            FilterMode::BandPass => "fx.bp",
        };
        // The filter mode rides in the slot after the catalogue parameters.
        let mut defaults = catalogue_defaults(type_id);
        defaults.push(mode as u32 as f32);
        Self::build(id, rate, &defaults)
    }
}
impl Dsp for Svf {
    fn settled(&self) -> bool {
        self.filters
            .iter()
            .all(|s| s.ic1.abs() < 1e-30 && s.ic2.abs() < 1e-30)
    }
    fn clear_tail(&mut self) {
        self.filters = Default::default();
    }
    const MAGIC: u32 = 0x53564631;
    fn prepare(&mut self, p: &Params, rate: f32) {
        use muz_types::devices::param::fx_lp::{COUNT as MODE, CUTOFF_HZ, Q};
        self.coeff.0 = (
            (std::f32::consts::PI * (p[CUTOFF_HZ] / rate).clamp(0.00001, 0.48)).tan(),
            p[Q].clamp(0.1, 30.).recip(),
            p[MODE].round() as u32,
        );
    }
    fn sample(&mut self, _: &Params, _: f32, x: [f32; 2], _: [f32; 2]) -> [f32; 2] {
        let (g, k, mode) = self.coeff.0;
        std::array::from_fn(|i| self.filters[i].with_coefficients(x[i], g, k, mode))
    }
}
state!(
    pub struct Compressor {
        envelope: f32,
        times: [f32; 3],
        coefficients: [f32; 2],
    }
);
pub type CompressorKernel = Processor<Compressor>;
impl Processor<Compressor> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &catalogue_defaults("fx.comp"))
    }
}
impl Dsp for Compressor {
    const MAGIC: u32 = 0x434f4d51;
    fn sample(&mut self, p: &Params, rate: f32, x: [f32; 2], key: [f32; 2]) -> [f32; 2] {
        use muz_types::devices::param::fx_comp::*;
        let detector = key[0].abs().max(key[1].abs());
        let times = [rate, p[ATTACK_MS], p[RELEASE_MS]];
        if self.times != times {
            self.coefficients =
                [p[ATTACK_MS], p[RELEASE_MS]].map(|ms| (-1. / (ms.max(0.01) * 0.001 * rate)).exp());
            self.times = times;
        }
        let coefficient = self.coefficients[usize::from(detector <= self.envelope)];
        self.envelope = detector + coefficient * (self.envelope - detector);
        let level = 20. * self.envelope.max(1e-20).log10();
        let knee = |over: f32| {
            let width = p[KNEE_DB].clamp(0., 60.);
            if width == 0. || over.abs() >= width * 0.5 {
                over.max(0.)
            } else {
                (over + width * 0.5).powi(2) / (2. * width)
            }
        };
        let reduction = knee(level - p[THRESHOLD_DB]) * (1. - p[RATIO].max(1.).recip());
        let taper = ((level + 78.) / 6.).clamp(0., 1.);
        let upward = if p[UPWARD] >= 0.5 && taper > 0. {
            let boost =
                knee(p[UPWARD_THRESHOLD_DB] - level) * (1. - p[UPWARD_RATIO].max(1.).recip());
            boost.min(p[MAX_UP_DB].clamp(0., 36.)) * taper * taper * (3. - 2. * taper)
        } else {
            0.
        };
        let mix = p[MIX].clamp(0., 1.);
        let gain = (1. - mix) + db_gain(upward - reduction) * db_gain(p[MAKEUP_DB]) * mix;
        x.map(|v| v * gain)
    }
}
state!(
    pub struct Crunch {
        up: [Fir; 2],
        down: [Fir; 2],
        tone: [f32; 2],
    }
);
pub type AmpCrunchKernel = Processor<Crunch>;
impl Processor<Crunch> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &catalogue_defaults("fx.amp_crunch"))
    }
}
impl Crunch {
    /// One 4x-rate step: waveshaper into the one-pole tone filter.
    fn shape(&mut self, x: [f32; 2], drive: f32, blend: f32) -> [f32; 2] {
        std::array::from_fn(|ch| {
            self.tone[ch] =
                flush_denormal(self.tone[ch] + blend * ((drive * x[ch]).tanh() - self.tone[ch]));
            self.tone[ch]
        })
    }
}
impl Dsp for Crunch {
    // 0x43524e44: 4x oversampling through two half-band stages each way.
    const MAGIC: u32 = 0x43524e44;
    /// Two half-band stages up and down: 16 frames for the 2x pair, 8 for the 4x pair.
    const LATENCY_FRAMES: u32 = 24;
    fn settled(&self) -> bool {
        self.tone == [0.; 2] && self.up.iter().chain(&self.down).all(Fir::silent)
    }
    fn clear_tail(&mut self) {
        *self = Self::default();
    }
    fn sample(&mut self, p: &Params, rate: f32, x: [f32; 2], _key: [f32; 2]) -> [f32; 2] {
        use muz_types::devices::param::fx_amp_crunch::{DRIVE, OUTPUT_DB, TONE_HZ};
        let blend =
            -(-std::f32::consts::TAU * (p[TONE_HZ] / (rate * 4.)).clamp(0.00001, 0.11)).exp_m1();
        let trim = db_gain(p[OUTPUT_DB]);
        let taps = halfband_taps();
        let mut outer = self.up[0].upsample(x, taps);
        for frame in &mut outer {
            let inner = self.up[1].upsample(*frame, taps);
            let inner = inner.map(|v| self.shape(v, p[DRIVE], blend));
            *frame = self.down[1].decimate(inner, taps);
        }
        self.down[0].decimate(outer, taps).map(|v| v * trim)
    }
}
state!(
    pub struct Bus {
        coeff: crate::state::Derived<[f32; 3]>,
    }
);
pub type StereoBusKernel = Processor<Bus>;
impl Processor<Bus> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &catalogue_defaults("bus.stereo"))
    }
}
impl Dsp for Bus {
    const MAGIC: u32 = 0x42555331;
    fn prepare(&mut self, p: &Params, _: f32) {
        use muz_types::devices::param::bus_stereo::{GAIN_DB, PAN};
        let pan = p[PAN].clamp(-1., 1.);
        self.coeff.0 = [db_gain(p[GAIN_DB]), 1. - pan.max(0.), 1. + pan.min(0.)];
    }
    fn sample(&mut self, _: &Params, _: f32, x: [f32; 2], _: [f32; 2]) -> [f32; 2] {
        let [gain, l, r] = self.coeff.0;
        [x[0] * gain * l, x[1] * gain * r]
    }
}

use crate::engine::{Engine, Unit};
use std::f32::consts::TAU;

pub(crate) fn wet_mix(x: [f32; 2], y: [f32; 2], mix: f32) -> [f32; 2] {
    let mix = mix.clamp(0., 1.);
    std::array::from_fn(|ch| x[ch] + mix * (y[ch] - x[ch]))
}

pub(crate) fn smoothing(ms: f32, rate: f32) -> f32 {
    -(-1. / (ms.clamp(0.001, 60_000.) * 0.001 * rate)).exp_m1()
}

pub(crate) fn follow(current: f32, target: f32, attack: f32, release: f32, rate: f32) -> f32 {
    let coeff = smoothing(if target > current { attack } else { release }, rate);
    current + coeff * (target - current)
}

pub(crate) fn lowpass(state: &mut f32, input: f32, freq: f32, rate: f32) -> f32 {
    *state += -(-TAU * (freq / rate).clamp(0., 0.49)).exp_m1() * (input - *state);
    *state
}

pub(crate) fn balance(x: [f32; 2], pan: f32) -> [f32; 2] {
    let pan = pan.clamp(-1., 1.);
    [x[0] * (1. - pan.max(0.)), x[1] * (1. + pan.min(0.))]
}

state!(
    pub(crate) struct PolarityGain {
        gain: crate::state::Derived<f32>,
    }
);
impl Dsp for PolarityGain {
    const MAGIC: u32 = 0x47414932;
    fn prepare(&mut self, p: &Params, _: f32) {
        self.gain.0 = db_gain(p[fx_gain::GAIN_DB])
            * p[fx_gain::GAIN_LINEAR].clamp(0., 1.)
            * if p[fx_gain::INVERT] >= 0.5 { -1. } else { 1. };
    }
    fn sample(&mut self, _: &Params, _: f32, x: [f32; 2], _: [f32; 2]) -> [f32; 2] {
        // Canonicalize signed zero while preserving non-finite input diagnostics.
        x.map(|v| 0. + v * self.gain.0)
    }
}

state!(
    pub(crate) struct Biquad {
        z1: f32,
        z2: f32,
    }
);
impl Biquad {
    pub(crate) fn tick(&mut self, x: f32, [b0, b1, b2, a1, a2]: [f32; 5]) -> f32 {
        let y = b0 * x + self.z1;
        self.z1 = b1 * x + self.z2 - a1 * y;
        self.z2 = b2 * x - a2 * y;
        y
    }
}

pub(crate) fn eq_coeff(freq: f32, q: f32, gain: f32, mode: u32, rate: f32) -> [f32; 5] {
    let w = TAU * (freq / rate).clamp(0.00001, 0.49);
    let (sin, cos) = w.sin_cos();
    let a = db_gain(0.5 * gain.clamp(-96., 48.));
    let alpha = sin / (2. * q.clamp(0.1, 32.));
    let (plus, minus) = (a + 1., a - 1.);
    let beta = 2. * a.sqrt() * alpha;
    let (b, d) = match mode {
        1 => (
            [
                a * (plus - minus * cos + beta),
                2. * a * (minus - plus * cos),
                a * (plus - minus * cos - beta),
            ],
            [
                plus + minus * cos + beta,
                -2. * (minus + plus * cos),
                plus + minus * cos - beta,
            ],
        ),
        2 => (
            [
                a * (plus + minus * cos + beta),
                -2. * a * (minus + plus * cos),
                a * (plus + minus * cos - beta),
            ],
            [
                plus - minus * cos + beta,
                2. * (minus - plus * cos),
                plus - minus * cos - beta,
            ],
        ),
        3 => ([1., -2. * cos, 1.], [1. + alpha, -2. * cos, 1. - alpha]),
        _ => (
            [1. + alpha * a, -2. * cos, 1. - alpha * a],
            [1. + alpha / a, -2. * cos, 1. - alpha / a],
        ),
    };
    [b[0], b[1], b[2], d[1], d[2]].map(|v| v / d[0])
}

state!(
    pub(crate) struct Eq {
        coefficients: crate::state::Derived<[f32; 5]>,
        filters: [Biquad; 2],
    }
);
impl Dsp for Eq {
    fn settled(&self) -> bool {
        self.filters
            .iter()
            .all(|s| s.z1.abs() < 1e-30 && s.z2.abs() < 1e-30)
    }
    fn clear_tail(&mut self) {
        self.filters = Default::default();
    }
    const MAGIC: u32 = 0x45514233;
    fn prepare(&mut self, p: &Params, rate: f32) {
        self.coefficients.0 = eq_coeff(
            p[fx_eq::FREQUENCY_HZ],
            p[fx_eq::Q],
            p[fx_eq::GAIN_DB],
            p[fx_eq::MODE].round() as u32,
            rate,
        );
    }
    fn sample(&mut self, _: &Params, _: f32, x: [f32; 2], _: [f32; 2]) -> [f32; 2] {
        let c = self.coefficients.0;
        std::array::from_fn(|i| self.filters[i].tick(x[i], c))
    }
}

#[derive(Default)]
pub(crate) struct DelayLine {
    ring: Vec<[f32; 2]>,
    cursor: u32,
}
payload!(DelayLine, ring, cursor);
impl DelayLine {
    pub(crate) fn silent(&self) -> bool {
        self.ring.iter().all(|s| *s == [0.; 2])
    }
    pub(crate) fn advance_zeros(&mut self, frames: usize) {
        self.cursor = ((self.cursor as usize + frames % self.ring.len()) % self.ring.len()) as u32;
    }
    pub(crate) fn reset(&mut self, frames: usize) {
        self.ring.resize(frames.max(4), [0.; 2]);
        self.ring.fill([0.; 2]);
        self.cursor = 0;
    }
    pub(crate) fn push(&mut self, x: [f32; 2]) {
        let i = self.cursor as usize % self.ring.len();
        self.ring[i] = x;
        self.cursor = ((i + 1) % self.ring.len()) as u32;
    }
    pub(crate) fn read(&self, back: f32) -> [f32; 2] {
        let back = back.clamp(1., (self.ring.len() - 2) as f32);
        self.at(f64::from(self.cursor) - f64::from(back))
    }
    pub(crate) fn position(&self) -> f64 {
        f64::from(self.cursor)
    }
    pub(crate) fn capacity(&self) -> usize {
        self.ring.len()
    }
    pub(crate) fn at(&self, pos: f64) -> [f32; 2] {
        let n = self.ring.len();
        let pos = pos.rem_euclid(n as f64);
        let i = pos as usize % n;
        let t = pos.fract() as f32;
        std::array::from_fn(|ch| {
            self.ring[i][ch] + t * (self.ring[(i + 1) % n][ch] - self.ring[i][ch])
        })
    }
    pub(crate) fn frame_at(&self, index: usize) -> [f32; 2] {
        self.ring[index]
    }
    pub(crate) fn cubic_at(&self, pos: f64) -> [f32; 2] {
        self.cubic_with(pos, |i| self.ring[i])
    }
    pub(crate) fn cubic_with(&self, pos: f64, sample: impl Fn(usize) -> [f32; 2]) -> [f32; 2] {
        let n = self.ring.len();
        let pos = pos.rem_euclid(n as f64);
        let i = pos as usize % n;
        let [y0, y1, y2, y3] = [n - 1, 0, 1, 2].map(|d| sample((i + d) % n));
        let f = pos.fract() as f32;
        std::array::from_fn(|ch| {
            let (a, b, c, d) = (y0[ch], y1[ch], y2[ch], y3[ch]);
            let a0 = -0.5 * a + 1.5 * b - 1.5 * c + 0.5 * d;
            let a1 = a - 2.5 * b + 2. * c - 0.5 * d;
            let a2 = -0.5 * a + 0.5 * c;
            ((a0 * f + a1) * f + a2) * f + b
        })
    }
}

#[derive(Default)]
pub(crate) struct StereoDelay {
    line: DelayLine,
    filtered: [f32; 2],
}
payload!(StereoDelay, line, filtered);
impl Unit for StereoDelay {
    const DURATION: Option<usize> = Some(fx_delay::TIME_S);
    const MAGIC: u32 = 0x444c5933;
    fn reset(&mut self, rate: u32) {
        self.line.reset(rate as usize * 2 + 3);
        self.filtered = [0.; 2];
    }
    fn tick(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let wet = self.line.read(p[fx_delay::TIME_S].clamp(0., 2.) * rate);
        let damping = p
            .get(fx_delay::DAMPING)
            .copied()
            .unwrap_or(0.)
            .clamp(0., 0.999);
        if damping == 0. {
            self.filtered = wet;
        } else {
            for (ch, v) in self.filtered.iter_mut().enumerate() {
                *v += (1. - damping) * (wet[ch] - *v);
            }
        }
        let ping = p[fx_delay::PING_PONG].clamp(0., 1.);
        let feedback = p[fx_delay::FEEDBACK].clamp(-0.999, 0.999);
        self.line.push(std::array::from_fn(|ch| {
            let f = self.filtered[ch] + ping * (self.filtered[1 - ch] - self.filtered[ch]);
            x[ch] + f * feedback
        }));
        wet_mix(x, wet, p[fx_delay::MIX])
    }
}

pub(crate) fn make_unit<U: Unit + Default>(id: NodeId, rate: u32, params: Vec<f32>) -> Engine<U> {
    let mut unit = U::default();
    unit.reset(rate);
    Engine::build(id, rate, unit, params)
}

pub(crate) fn allpass(state: &mut f32, x: f32, coefficient: f32) -> f32 {
    let y = coefficient * x + *state;
    *state = x - coefficient * y;
    y
}
