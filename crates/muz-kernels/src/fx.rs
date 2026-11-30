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
    }
);
pub type CompressorKernel = Processor<Compressor>;
impl Processor<Compressor> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(id, rate, &[-18., 4., 5., 80., 0.])
    }
}
impl Dsp for Compressor {
    const MAGIC: u32 = 0x434f4d50;
    fn sample(&mut self, p: &[f32; 12], rate: f32, x: [f32; 2], key: [f32; 2]) -> [f32; 2] {
        let peak = key[0].abs().max(key[1].abs()).max(1e-10);
        let reduction = (20. * peak.log10() - p[0]).max(0.) * (1. - 1. / p[1].max(1.));
        let ms = if reduction > self.reduction {
            p[2]
        } else {
            p[3]
        };
        let blend = -(-1. / (ms.max(0.01) * 0.001 * rate)).exp_m1();
        self.reduction += blend * (reduction - self.reduction);
        let g = db_gain(p[4] - self.reduction);
        x.map(|v| v * g)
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
