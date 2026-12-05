use super::state::State;
use muz_rt::*;
use muz_types::*;
state!(
    pub(crate) struct Ramp {
        value: f32,
        target: f32,
        remaining: u32,
    }
);
impl Ramp {
    pub fn set(&mut self, value: f32, frames: u32) {
        if value.is_finite() {
            self.target = value;
            self.remaining = frames;
            if frames == 0 {
                self.value = value;
            }
        }
    }
    pub(crate) fn advance(&mut self) {
        if self.remaining != 0 {
            self.value += (self.target - self.value) / self.remaining as f32;
            self.remaining -= 1;
            if self.remaining == 0 {
                self.value = self.target;
            }
        }
    }
}
/// Parameter slots of a `Processor` kernel: room for the largest device in
/// the catalogue plus one hidden slot (the SVF filter mode), so a parameter
/// added to the catalogue can never fall off the end.
pub(crate) const PARAM_SLOTS: usize = MAX_BUILTIN_PARAMS + 1;
pub(crate) type Params = [f32; PARAM_SLOTS];
pub(crate) trait Dsp: State + Copy + Default + Send {
    const MAGIC: u32;
    const SIDECHAIN_CHANNELS: usize = 1;
    /// Fixed processing delay reported to the graph for latency compensation.
    const LATENCY_FRAMES: u32 = 0;
    /// `event` at timeline frame `frame`.
    fn event(&mut self, _event: GestureKind, _frame: u64) {}
    fn settled(&self) -> bool {
        false
    }
    fn clear_tail(&mut self) {}
    fn prepare(&mut self, _params: &Params, _rate: f32) {}
    fn sample(
        &mut self,
        params: &Params,
        rate: f32,
        input: [f32; 2],
        detector: [f32; 2],
    ) -> [f32; 2];
}

pub struct Processor<D> {
    pub(crate) id: NodeId,
    initial: Params,
    params: [Ramp; PARAM_SLOTS],
    pub(crate) dsp: D,
    rate: u32,
}
#[allow(private_bounds)]
impl<D: Dsp> Processor<D> {
    pub(crate) fn build(id: NodeId, rate: u32, defaults: &[f32]) -> Self {
        let mut s = Self {
            id,
            rate,
            initial: [0.; PARAM_SLOTS],
            params: [Ramp::default(); PARAM_SLOTS],
            dsp: D::default(),
        };
        for (i, &v) in defaults.iter().enumerate() {
            s.configure(ParamIdx(i as u16), v);
        }
        s
    }
    pub(crate) fn configure(&mut self, idx: ParamIdx, v: f32) {
        if let Some(p) = self.params.get_mut(idx.0 as usize)
            && v.is_finite()
        {
            p.set(v, 0);
            self.initial[idx.0 as usize] = v;
        }
    }
}
impl<D: Dsp> SnapshotBlob for Processor<D> {
    fn snapshot_byte_len(&self) -> usize {
        10 + D::SIZE + <[Ramp; PARAM_SLOTS]>::SIZE
    }
    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        if self.rate != rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.rate,
                found: rate,
            });
        }
        let mut w = SnapshotWriter::new(dst);
        w.write_header(D::MAGIC, 1, rate)?;
        self.params.encode(&mut w)?;
        self.dsp.encode(&mut w)?;
        Ok(w.position())
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        let mut r = SnapshotReader::new(src);
        r.read_header(D::MAGIC, 1, rate)?;
        let mut params = self.params;
        let mut dsp = self.dsp;
        params.decode(&mut r)?;
        dsp.decode(&mut r)?;
        self.rate = rate;
        self.params = params;
        self.dsp = dsp;
        Ok(())
    }
}
impl<D: Dsp> AudioKernel for Processor<D> {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        D::LATENCY_FRAMES
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactCheckpoint {
            prefix_digest: 0,
            max_interval_frames: self.rate.max(1).into(),
        }
    }
    fn reset(&mut self, rate: u32) {
        self.rate = rate;
        self.dsp = D::default();
        for (p, &v) in self.params.iter_mut().zip(&self.initial) {
            p.set(v, 0);
        }
    }
    fn process(
        &mut self,
        t: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let rate = self.rate.max(1);
        if events.is_empty()
            && self.dsp.settled()
            && self.params.iter().all(|r| r.remaining == 0)
            && audio
                .inputs
                .iter()
                .chain(audio.sidechain)
                .all(|ch| ch[..audio.frames].iter().all(|&v| v == 0.))
        {
            self.dsp.clear_tail();
            for out in &mut *audio.outputs {
                out[..audio.frames].fill(0.);
            }
            return ProcessStatus::SILENT;
        }
        let mut events = events.iter().peekable();
        let mut refresh = true;
        let mut values = [0.; PARAM_SLOTS];
        for i in 0..audio.frames {
            while let Some(e) = events.next_if(|e| e.sample_offset as usize <= i) {
                let (param, value, frames) = match e.kind {
                    GestureKind::ParamSet { param, value } => (param, value, 0),
                    GestureKind::ParamLinearRamp {
                        param,
                        target,
                        duration_frames,
                    } => (param, target, duration_frames),
                    kind => {
                        self.dsp.event(kind, t.start_frame + i as u64);
                        continue;
                    }
                };
                if let Some(p) = self.params.get_mut(param.0 as usize) {
                    p.set(value, frames);
                    refresh = true;
                }
            }
            let read = |channels: &[&[f32]]| {
                std::array::from_fn(|ch| channels.get(ch).or(channels.first()).map_or(0., |x| x[i]))
            };
            let main = read(audio.inputs);
            let detector = if audio.sidechain.len() < D::SIDECHAIN_CHANNELS {
                main
            } else {
                read(audio.sidechain)
            };
            if refresh {
                refresh = false;
                for (value, ramp) in values.iter_mut().zip(&mut self.params) {
                    *value = ramp.value;
                    refresh |= ramp.remaining != 0;
                    ramp.advance();
                }
                self.dsp.prepare(&values, rate as f32);
            }
            let sample = self.dsp.sample(&values, rate as f32, main, detector);
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                out[i] = sample[ch % 2];
            }
        }
        ProcessStatus::SOUNDING
    }
}
pub(crate) fn db_gain(db: f32) -> f32 {
    10f32.powf(db.clamp(-160., 60.) * 0.05)
}
/// Flushes values far below audibility to exact zero so recursive state never decays into
/// subnormal floats, which are slow on most CPUs. The floor stays well above `f32::MIN_POSITIVE`
/// so products of flushed values with ordinary gains remain normal.
pub(crate) fn flush_denormal(x: f32) -> f32 {
    if x.abs() < 1e-20 { 0. } else { x }
}
