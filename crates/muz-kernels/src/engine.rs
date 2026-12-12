use crate::{processor::Ramp, state::State};
use muz_rt::*;
use muz_types::*;

/// Seed for the per-note variation (noise, jitter, detune) of a note that starts at timeline
/// frame `frame` on pitch `pitch_midi`. Both are what any host sees of a note, so a host
/// replaying the same notes at the same frames (`Muz2.clap`) hears the same variation as the
/// renderer, whatever ids either gives its notes.
pub(crate) fn onset_seed(pitch_midi: f64, frame: u64) -> u64 {
    let mut z = frame ^ pitch_midi.to_bits().rotate_left(29) ^ 0x9e37_79b9_7f4a_7c15;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

pub(crate) trait Unit: State + Send {
    const MAGIC: u32;
    /// Bump when saved state or the sound it identifies changes.
    const SNAPSHOT_VERSION: u16 = 1;
    fn reset(&mut self, rate: u32);
    fn latency_frames(&self) -> u32 {
        0
    }
    /// Whether the block is silent and the unit has no tail left, in which
    /// case its output is zero-filled without ticking.
    fn advance_silence(&mut self, _audio: &AudioBlock<'_>) -> bool {
        false
    }
    /// A block [`Self::advance_silence`] accepts leaves every piece of state
    /// that affects later output unchanged, so the kernel reports
    /// [`Tail::Silent`] and the host may skip such blocks. Units that
    /// advance a clock or counter while silent keep this `false`.
    const STATIC_SILENCE: bool = false;
    // Returning true consumes the whole event-free interval, including its ramps.
    fn process_span(
        &mut self,
        _params: &[f32],
        _ramps: &mut [Ramp],
        _rate: f32,
        _audio: &mut AudioBlock<'_>,
    ) -> bool {
        false
    }
    fn restored(&mut self) {}
    /// `event` at timeline frame `frame`.
    fn event(&mut self, _event: GestureKind, _frame: u64, _rate: u32) {}
    fn tick(&mut self, params: &[f32], rate: f32, input: [f32; 2]) -> [f32; 2];
    fn horizon(&self, rate: u32) -> RenderHorizon {
        RenderHorizon::ExactCheckpoint {
            prefix_digest: 0,
            max_interval_frames: rate.into(),
        }
    }
}

pub struct Engine<U> {
    id: NodeId,
    rate: u32,
    defaults: Vec<f32>,
    ramps: Vec<Ramp>,
    values: Vec<f32>,
    pub(crate) unit: U,
}
#[allow(private_bounds)]
impl<U: Unit> Engine<U> {
    pub(crate) fn build(id: NodeId, rate: u32, unit: U, defaults: Vec<f32>) -> Self {
        let ramps = defaults
            .iter()
            .map(|&value| Ramp {
                value,
                target: value,
                remaining: 0,
            })
            .collect();
        Self {
            id,
            rate,
            ramps,
            values: defaults.clone(),
            defaults,
            unit,
        }
    }
    /// The same unit with one parameter slot per value of `defaults`, for units whose device
    /// (and so parameter layout) is chosen after construction.
    pub(crate) fn with_defaults(self, defaults: Vec<f32>) -> Self {
        Self::build(self.id, self.rate, self.unit, defaults)
    }
    pub(crate) fn apply_event(&mut self, kind: GestureKind, frame: u64) {
        let (idx, value, frames) = match kind {
            GestureKind::ParamSet { param, value } => (param, value, 0),
            GestureKind::ParamLinearRamp {
                param,
                target,
                duration_frames,
            } => (param, target, duration_frames),
            other => {
                self.unit.event(other, frame, self.rate);
                return;
            }
        };
        if let Some(ramp) = self.ramps.get_mut(idx.0 as usize) {
            ramp.set(value, frames);
        }
    }
    pub(crate) fn configure(&mut self, index: ParamIdx, value: f32) {
        if let Some(r) = self.ramps.get_mut(index.0 as usize)
            && value.is_finite()
        {
            r.set(value, 0);
            self.defaults[index.0 as usize] = value;
        }
    }
}
impl<U: Unit> SnapshotBlob for Engine<U> {
    fn snapshot_byte_len(&self) -> usize {
        10 + self.unit.bytes() + self.ramps.bytes()
    }
    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        if self.rate != rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.rate,
                found: rate,
            });
        }
        let mut w = SnapshotWriter::new(dst);
        w.write_header(U::MAGIC, U::SNAPSHOT_VERSION, rate)?;
        self.ramps.encode(&mut w)?;
        self.unit.encode(&mut w)?;
        Ok(w.position())
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        let mut r = SnapshotReader::new(src);
        r.read_header(U::MAGIC, U::SNAPSHOT_VERSION, rate)?;
        if src.len() < self.snapshot_byte_len() {
            return Err(SnapshotError::BufferTooSmall {
                required_bytes: self.snapshot_byte_len(),
            });
        }
        if rate != self.rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.rate,
                found: rate,
            });
        }
        self.ramps.decode(&mut r)?;
        self.unit.decode(&mut r)?;
        self.unit.restored();
        Ok(())
    }
}
impl<U: Unit> AudioKernel for Engine<U> {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.unit.latency_frames()
    }
    fn horizon(&self) -> RenderHorizon {
        self.unit.horizon(self.rate)
    }
    fn reset(&mut self, rate: u32) {
        self.rate = rate;
        self.unit.reset(rate);
        for (r, &v) in self.ramps.iter_mut().zip(&self.defaults) {
            r.set(v, 0);
        }
    }
    fn process(
        &mut self,
        t: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        if events.is_empty() {
            if self.ramps.iter().all(|r| r.remaining == 0) && self.unit.advance_silence(audio) {
                for out in &mut *audio.outputs {
                    out[..audio.frames].fill(0.);
                }
                return ProcessStatus::silent_if(U::STATIC_SILENCE);
            }
            for (v, ramp) in self.values.iter_mut().zip(&self.ramps) {
                *v = ramp.value;
            }
            if self
                .unit
                .process_span(&self.values, &mut self.ramps, self.rate as f32, audio)
            {
                return ProcessStatus::SOUNDING;
            }
        }
        let mut events = events.iter().peekable();
        let mut refresh = true;
        for i in 0..audio.frames {
            while let Some(e) = events.next_if(|e| e.sample_offset as usize <= i) {
                self.apply_event(e.kind, t.start_frame + i as u64);
                refresh = true;
            }
            if refresh {
                refresh = false;
                for (v, r) in self.values.iter_mut().zip(&mut self.ramps) {
                    *v = r.value;
                    refresh |= r.remaining != 0;
                    r.advance();
                }
            }
            let input = std::array::from_fn(|ch| {
                audio
                    .inputs
                    .get(ch)
                    .or(audio.inputs.first())
                    .map_or(0., |x| x[i])
            });
            let y = self.unit.tick(&self.values, self.rate as f32, input);
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                out[i] = y[ch % 2];
            }
        }
        ProcessStatus::SOUNDING
    }
}
