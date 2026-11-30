use super::processor::*;
use muz_types::NodeId;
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
        filters: [FilterState; 2],
    }
);
pub type SvfFilterKernel = Processor<Svf>;
impl Processor<Svf> {
    pub fn new(id: NodeId, rate: u32, mode: FilterMode) -> Self {
        Self::build(id, rate, &[1200., 0.707, mode as u32 as f32])
    }
}
impl Dsp for Svf {
    const MAGIC: u32 = 0x53564631;
    fn sample(&mut self, p: &[f32; 12], rate: f32, x: [f32; 2], _key: [f32; 2]) -> [f32; 2] {
        std::array::from_fn(|i| self.filters[i].filter(x[i], p[0], p[1], p[2].round() as u32, rate))
    }
}
state!(
    pub struct Compressor {
        reduction: f32,
        upward_gain: f32,
    }
);
pub type CompressorKernel = Processor<Compressor>;
impl Processor<Compressor> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &[-18., 4., 5., 80., 0., 0., -45., 2., 0., 1.])
    }
}
impl Dsp for Compressor {
    const MAGIC: u32 = 0x434f4d50;
    fn sample(&mut self, p: &[f32; 12], rate: f32, x: [f32; 2], key: [f32; 2]) -> [f32; 2] {
        let level = 20. * key[0].abs().max(key[1].abs()).max(1e-10).log10();
        let knee = |over: f32| {
            let width = p[8].clamp(0., 60.);
            if width == 0. || over.abs() >= width * 0.5 {
                over.max(0.)
            } else {
                (over + width * 0.5).powi(2) / (2. * width)
            }
        };
        let reduction = knee(level - p[0]) * (1. - p[1].max(1.).recip());
        let upward = if p[5] >= 0.5 {
            (knee(p[6] - level) * (1. - p[7].max(1.).recip())).min(48.)
        } else {
            0.
        };
        self.reduction = follow(self.reduction, reduction, p[2], p[3], rate);
        self.upward_gain = follow(self.upward_gain, upward, p[2], p[3], rate);
        wet_mix(
            x,
            x.map(|v| v * db_gain(p[4] + self.upward_gain - self.reduction)),
            p[9],
        )
    }
}
state!(
    pub struct Crunch {
        last: [f32; 2],
        tone: [f32; 2],
    }
);
pub type AmpCrunchKernel = Processor<Crunch>;
impl Processor<Crunch> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &[3., 4500., -6.])
    }
}
impl Dsp for Crunch {
    const MAGIC: u32 = 0x43524e43;
    fn sample(&mut self, p: &[f32; 12], rate: f32, x: [f32; 2], _key: [f32; 2]) -> [f32; 2] {
        let blend = -(-std::f32::consts::TAU * (p[1] / (rate * 4.)).clamp(0.00001, 0.11)).exp_m1();
        let trim = db_gain(p[2]);
        std::array::from_fn(|i| {
            for step in 1..=4 {
                let input = self.last[i] + (x[i] - self.last[i]) * step as f32 * 0.25;
                self.tone[i] += blend * ((p[0] * input).tanh() - self.tone[i]);
            }
            self.last[i] = x[i];
            self.tone[i] * trim
        })
    }
}
state!(
    pub struct Bus {}
);
pub type StereoBusKernel = Processor<Bus>;
impl Processor<Bus> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &[0., 0.])
    }
}
impl Dsp for Bus {
    const MAGIC: u32 = 0x42555331;
    fn sample(&mut self, p: &[f32; 12], _rate: f32, x: [f32; 2], _key: [f32; 2]) -> [f32; 2] {
        let g = db_gain(p[0]);
        let pan = p[1].clamp(-1., 1.);
        [x[0] * g * (1. - pan.max(0.)), x[1] * g * (1. + pan.min(0.))]
    }
}

use crate::engine::{Engine, Unit};
use std::f32::consts::{PI, TAU};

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
    pub(crate) struct PolarityGain {}
);
impl Dsp for PolarityGain {
    const MAGIC: u32 = 0x47414932;
    fn sample(&mut self, p: &[f32; 12], _: f32, x: [f32; 2], _: [f32; 2]) -> [f32; 2] {
        let g = db_gain(p[0].clamp(-160., 60.)) * if p[1] >= 0.5 { -1. } else { 1. };
        x.map(|v| v * g)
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
        filters: [Biquad; 2],
    }
);
impl Dsp for Eq {
    const MAGIC: u32 = 0x45514233;
    fn sample(&mut self, p: &[f32; 12], rate: f32, x: [f32; 2], _: [f32; 2]) -> [f32; 2] {
        let c = eq_coeff(p[0], p[1], p[2], p[3].round() as u32, rate);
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
    pub(crate) fn add_at(&mut self, pos: f64, x: [f32; 2]) {
        let n = self.ring.len();
        let i = pos.round().rem_euclid(n as f64) as usize % n;
        for (sample, feedback) in self.ring[i].iter_mut().zip(x) {
            *sample = (*sample + feedback).clamp(-16., 16.);
        }
    }
}

#[derive(Default)]
pub(crate) struct StereoDelay {
    line: DelayLine,
    filtered: [f32; 2],
}
payload!(StereoDelay, line, filtered);
impl Unit for StereoDelay {
    const MAGIC: u32 = 0x444c5933;
    fn reset(&mut self, rate: u32) {
        self.line.reset(rate as usize * 2 + 3);
        self.filtered = [0.; 2];
    }
    fn tick(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let wet = self.line.read(p[0].clamp(0., 2.) * rate);
        for (ch, v) in self.filtered.iter_mut().enumerate() {
            *v += (1. - p[4].clamp(0., 0.999)) * (wet[ch] - *v);
        }
        let ping = p[3].clamp(0., 1.);
        let feedback = p[1].clamp(-0.999, 0.999);
        self.line.push(std::array::from_fn(|ch| {
            let f = self.filtered[ch] + ping * (self.filtered[1 - ch] - self.filtered[ch]);
            x[ch] + f * feedback
        }));
        wet_mix(x, wet, p[2])
    }
}

const ROOM_DELAYS: [f32; 8] = [1423., 1601., 1867., 1999., 2131., 2341., 2551., 2791.];
#[derive(Default)]
pub(crate) struct SizedReverb {
    lines: Vec<DelayLine>,
    pre: DelayLine,
    filtered: [f32; 8],
}
payload!(SizedReverb, lines, pre, filtered);
impl Unit for SizedReverb {
    const MAGIC: u32 = 0x52564233;
    fn reset(&mut self, rate: u32) {
        self.lines.resize_with(4, DelayLine::default);
        for (line, pair) in self.lines.iter_mut().zip(ROOM_DELAYS.chunks_exact(2)) {
            line.reset((pair[1] * 2.5 * rate as f32 / 48000.).ceil() as usize + 3);
        }
        self.pre.reset(rate as usize / 2 + 3);
        self.filtered = [0.; 8];
    }
    fn tick(&mut self, p: &[f32], rate: f32, x: [f32; 2]) -> [f32; 2] {
        let predelay = p[4].clamp(0., 500.) * 0.001 * rate;
        let input = if predelay < 1. {
            x
        } else {
            self.pre.read(predelay)
        };
        self.pre.push(x);
        let size = p[3].clamp(0.25, 2.5) * rate / 48000.;
        let mut wet = [0.; 2];
        for (i, &d) in ROOM_DELAYS.iter().enumerate() {
            let v = self.lines[i / 2].read(d * size)[i % 2];
            self.filtered[i] += (1. - p[1].clamp(0., 0.98)) * (v - self.filtered[i]);
            wet[i % 2] += 0.25 * v;
        }
        let sum = self.filtered.iter().sum::<f32>();
        for (i, line) in self.lines.iter_mut().enumerate() {
            line.push(std::array::from_fn(|ch| {
                input[ch] + p[0].clamp(0., 0.999) * (self.filtered[2 * i + ch] - 0.25 * sum)
            }));
        }
        wet_mix(x, wet, p[2])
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

pub(crate) fn allpass_coeff(freq: f32, rate: f32) -> f32 {
    let t = (PI * (freq / rate).clamp(0.00001, 0.49)).tan();
    (t - 1.) / (t + 1.)
}
