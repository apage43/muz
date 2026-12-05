use crate::{
    engine::{Engine, Unit},
    state::State,
};
use muz_rt::{SnapshotError, SnapshotReader, SnapshotWriter};
use muz_types::devices::param::fx_convolution;
use muz_types::{NodeId, ProceduralIrSpec, RenderHorizon};
use rustfft::{Fft, FftPlanner, num_complex::Complex32 as C};
use std::sync::Arc;

const PART: usize = 64;
const FFT: usize = 2 * PART;
impl State for C {
    const SIZE: usize = 8;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_f32(self.re)?;
        w.write_f32(self.im)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.re = r.read_f32()?;
        self.im = r.read_f32()?;
        Ok(())
    }
}
struct Channel {
    head: Vec<f32>,
    ir: Vec<Vec<C>>,
    spectra: Vec<Vec<C>>,
    input: [f32; PART],
    tail: [f32; PART],
    overlap: [f32; PART],
    current: u32,
    offset: u32,
    work: Vec<C>,
    scratch: Vec<C>,
}
payload!(Channel, spectra, input, tail, overlap, current, offset);
impl Channel {
    fn new(ir: &[f32], fwd: &dyn Fft<f32>, scratch: usize) -> Self {
        let mut parts = ir.chunks(PART);
        let head = parts.next().unwrap_or(&[]).to_vec();
        let ir: Vec<_> = parts
            .map(|part| {
                let mut x = vec![C::default(); FFT];
                for (bin, &v) in x.iter_mut().zip(part) {
                    bin.re = v;
                }
                fwd.process(&mut x);
                x
            })
            .collect();
        Self {
            head,
            spectra: vec![vec![C::default(); FFT]; ir.len()],
            ir,
            input: [0.; PART],
            tail: [0.; PART],
            overlap: [0.; PART],
            current: 0,
            offset: 0,
            work: vec![C::default(); FFT],
            scratch: vec![C::default(); scratch],
        }
    }
    fn tick(&mut self, x: f32, fwd: &dyn Fft<f32>, inv: &dyn Fft<f32>) -> f32 {
        let i = self.offset as usize % PART;
        self.input[i] = x;
        let mut y = self.tail[i];
        for (j, &h) in self.head.iter().enumerate() {
            y += h * self.input[(i + PART - j) % PART];
        }
        self.offset = ((i + 1) % PART) as u32;
        let n = self.ir.len();
        if self.offset == 0 && n > 0 {
            let at = self.current as usize % n;
            let slot = &mut self.spectra[at];
            for (bin, &v) in slot.iter_mut().zip(&self.input) {
                *bin = C::new(v, 0.);
            }
            slot[PART..].fill(C::default());
            fwd.process_with_scratch(slot, &mut self.scratch);
            self.work.fill(C::default());
            for (j, h) in self.ir.iter().enumerate() {
                let input = &self.spectra[(at + n - j) % n];
                for ((acc, &a), &b) in self.work.iter_mut().zip(input).zip(h) {
                    *acc += a * b;
                }
            }
            inv.process_with_scratch(&mut self.work, &mut self.scratch);
            for j in 0..PART {
                self.tail[j] = self.work[j].re / FFT as f32 + self.overlap[j];
                self.overlap[j] = self.work[PART + j].re / FFT as f32;
            }
            self.current = ((at + 1) % n) as u32;
        }
        y
    }
    fn clear(&mut self) {
        for s in &mut self.spectra {
            s.fill(C::default());
        }
        self.input.fill(0.);
        self.tail.fill(0.);
        self.overlap.fill(0.);
        self.current = 0;
        self.offset = 0;
    }
}
pub struct Convolution {
    channels: Vec<Channel>,
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    frames: u64,
}
payload!(Convolution, channels);
pub type ConvolutionKernel = Engine<Convolution>;
impl ConvolutionKernel {
    pub fn procedural(id: NodeId, rate: u32, spec: &ProceduralIrSpec) -> Self {
        let (left, right) = crate::ir_gen::generate_procedural_ir(spec, f64::from(rate));
        Self::new(id, rate, &left, &right)
    }

    pub fn new(id: NodeId, rate: u32, left: &[f32], right: &[f32]) -> Self {
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(FFT);
        let inverse = planner.plan_fft_inverse(FFT);
        let scratch = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        let channels = [left, right]
            .map(|h| Channel::new(h, &*forward, scratch))
            .into_iter()
            .collect();
        Self::build(
            id,
            rate,
            Convolution {
                channels,
                forward,
                inverse,
                frames: left.len().max(right.len()) as u64,
            },
            vec![1., 0.],
        )
    }
}
impl Unit for Convolution {
    const MAGIC: u32 = 0x43495232;
    fn reset(&mut self, _: u32) {
        for ch in &mut self.channels {
            ch.clear();
        }
    }
    fn horizon(&self, _: u32) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory {
            frames: self.frames,
        }
    }
    fn tick(&mut self, p: &[f32], _: f32, x: [f32; 2]) -> [f32; 2] {
        std::array::from_fn(|i| {
            let y = self.channels[i].tick(x[i], &*self.forward, &*self.inverse)
                * crate::processor::db_gain(p[fx_convolution::GAIN_DB]);
            x[i] + p[fx_convolution::MIX].clamp(0., 1.) * (y - x[i])
        })
    }
}
