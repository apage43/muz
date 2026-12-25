use crate::{
    PatchError, UnansweredNotes, VoicePatchKernel,
    fx::balance,
    processor::{Ramp, db_gain},
    rack::{aligned, subslice},
    state::State,
};
use muz_rt::*;
use muz_types::devices::param::synth_kit;
use muz_types::*;

struct Pad {
    key: u8,
    source: VoicePatchKernel,
    gain: f32,
    pan: f32,
    choke_group: Option<u8>,
    sample_root: Option<f64>,
    align: Vec<[f32; 2]>,
    cursor: u32,
}
pub struct KitKernel {
    id: NodeId,
    rate: u32,
    latency: u32,
    pads: Vec<Pad>,
    initial: [f32; 2],
    params: [Ramp; 2],
    /// Notes no pad answered; a diagnostic count, not voice state.
    unanswered: UnansweredNotes,
}

impl KitKernel {
    pub fn new(id: NodeId, rate: u32, spec: &KitSpec) -> Result<Self, (usize, PatchError)> {
        use PatchOp::*;
        let mut pads: Vec<Pad> = spec
            .voices
            .iter()
            .enumerate()
            .map(|(index, voice)| {
                let (mut patch, sample_root) = match &voice.source {
                    KitVoiceSource::Patch(patch) => ((**patch).clone(), None),
                    KitVoiceSource::Sample(zone) => {
                        let mut zone = (**zone).clone();
                        let root = zone.root_midi;
                        zone.lokey = 0;
                        zone.hikey = 127;
                        (
                            PatchProgram {
                                ops: vec![
                                    Const(1.),
                                    ZoneReader {
                                        state_slot: 0,
                                        first_zone: 0,
                                        zone_count: 1,
                                        channel: 1,
                                        speed: 0,
                                    },
                                    ZoneReader {
                                        state_slot: 1,
                                        first_zone: 0,
                                        zone_count: 1,
                                        channel: 2,
                                        speed: 0,
                                    },
                                    NoteVelocity,
                                    Mul(1, 3),
                                    Mul(2, 3),
                                ],
                                state_f32_slots: 2,
                                out_left: 4,
                                out_right: 5,
                                sample_zones: vec![zone],
                                ..PatchProgram::default()
                            },
                            Some(root),
                        )
                    }
                };
                patch.is_fx = false;
                let source =
                    VoicePatchKernel::new(id, rate, patch).map_err(|error| (index, error))?;
                Ok(Pad {
                    key: voice.midi_note,
                    source,
                    gain: db_gain(voice.gain_db),
                    pan: voice.pan_bias,
                    choke_group: voice.choke_group,
                    sample_root,
                    align: Vec::new(),
                    cursor: 0,
                })
            })
            .collect::<Result<_, _>>()?;
        let latency = pads
            .iter()
            .map(|pad| pad.source.latency_frames())
            .max()
            .unwrap_or(0);
        for pad in &mut pads {
            pad.align
                .resize((latency - pad.source.latency_frames()) as usize, [0.; 2]);
        }
        Ok(Self {
            id,
            rate,
            latency,
            pads,
            initial: [0.; 2],
            params: [Ramp::default(); 2],
            unanswered: UnansweredNotes::default(),
        })
    }

    /// Counts unanswered notes into `notes` (a shared handle).
    pub(crate) fn with_unanswered(mut self, notes: UnansweredNotes) -> Self {
        self.unanswered = notes;
        self
    }

    /// Counts the notes this kernel was sent that no pad answered (shared handle).
    pub fn unanswered_notes(&self) -> UnansweredNotes {
        self.unanswered.clone()
    }

    pub(crate) fn configure(&mut self, ParamIdx(param): ParamIdx, value: f32) {
        if let Some(ramp) = self.params.get_mut(param as usize)
            && value.is_finite()
        {
            self.initial[param as usize] = value;
            ramp.set(value, 0);
        }
    }

    fn event(&mut self, kind: GestureKind) {
        use GestureKind::*;
        match kind {
            NoteOn {
                pitch_midi,
                voice_slot,
                tone_id,
                voicing_id,
                velocity,
            }
            | NoteGlide {
                target_pitch_midi: pitch_midi,
                voice_slot,
                tone_id,
                voicing_id,
                velocity,
                ..
            } => {
                let key = pitch_midi.round() as u8;
                if !self.pads.iter().any(|pad| pad.key == key) {
                    self.unanswered.record(key);
                }
                let mut groups = [false; 256];
                for pad in self.pads.iter().filter(|pad| pad.key == key) {
                    if let Some(group) = pad.choke_group {
                        groups[group as usize] = true;
                    }
                }
                for pad in &mut self.pads {
                    if pad.choke_group.is_some_and(|g| groups[g as usize]) {
                        pad.source.choke(self.rate);
                    }
                    if pad.key == key {
                        pad.source.voice_event(
                            NoteOn {
                                voice_slot,
                                tone_id,
                                voicing_id,
                                velocity,
                                pitch_midi: pad.sample_root.unwrap_or(pitch_midi),
                            },
                            self.rate,
                        );
                    }
                }
            }
            ParamSet { param, value } => {
                if let Some(ramp) = self.params.get_mut(param.0 as usize) {
                    ramp.set(value, 0);
                }
            }
            ParamLinearRamp {
                param,
                target,
                duration_frames,
            } => {
                if let Some(ramp) = self.params.get_mut(param.0 as usize) {
                    ramp.set(target, duration_frames);
                }
            }
            NoteOff { .. } | VoiceExpression { .. } | PitchBend { .. } => {
                for pad in self.pads.iter_mut().filter(|p| p.source.active()) {
                    pad.source.voice_event(kind, self.rate);
                }
            }
            _ => {}
        }
    }
}

impl AudioKernel for KitKernel {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactCheckpoint {
            prefix_digest: 0,
            max_interval_frames: self.rate.into(),
        }
    }
    fn reset(&mut self, rate: u32) {
        self.rate = rate;
        for (p, v) in self.params.iter_mut().zip(self.initial) {
            p.set(v, 0);
        }
        for pad in &mut self.pads {
            pad.source.reset(rate);
            pad.cursor = 0;
            pad.align.fill([0.; 2]);
        }
    }
    fn process(
        &mut self,
        t: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let mut latency_changed = false;
        let mut events = events.iter().peekable();
        for i in 0..audio.frames {
            while let Some(e) = events.next_if(|e| e.sample_offset as usize <= i) {
                self.event(e.kind);
            }
            let mut sum = [0.; 2];
            let slice = subslice(t, i, 1);
            for pad in &mut self.pads {
                let mut left = [0.];
                let mut right = [0.];
                latency_changed |= pad
                    .source
                    .process(
                        slice,
                        &[],
                        &mut AudioBlock {
                            inputs: &[],
                            sidechain: &[],
                            outputs: &mut [&mut left, &mut right],
                            frames: 1,
                        },
                    )
                    .latency_changed;
                let y = balance([left[0] * pad.gain, right[0] * pad.gain], pad.pan);
                let y = aligned(&mut pad.align, &mut pad.cursor, y);
                for ch in 0..2 {
                    sum[ch] += y[ch];
                }
            }
            let gain = db_gain(self.params[synth_kit::GAIN_DB].value);
            let sum = balance(sum.map(|v| v * gain), self.params[synth_kit::PAN].value);
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                out[i] = sum[ch % 2];
            }
            for p in &mut self.params {
                p.advance();
            }
        }
        ProcessStatus::SOUNDING.with_latency_change(latency_changed)
    }
}

impl SnapshotBlob for KitKernel {
    fn snapshot_byte_len(&self) -> usize {
        10 + self.params.bytes()
            + self
                .pads
                .iter()
                .map(|p| p.source.snapshot_byte_len() + p.align.bytes() + p.cursor.bytes())
                .sum::<usize>()
    }

    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        if rate != self.rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.rate,
                found: rate,
            });
        }
        let mut w = SnapshotWriter::new(dst);
        w.write_header(0x4b495432, 2, rate)?;
        self.params.encode(&mut w)?;
        for p in &self.pads {
            p.align.encode(&mut w)?;
            p.cursor.encode(&mut w)?;
        }
        let mut offset = w.position();
        for p in &self.pads {
            offset += p.source.write_snapshot(rate, &mut dst[offset..])?;
        }
        Ok(offset)
    }

    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        if rate != self.rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.rate,
                found: rate,
            });
        }
        if src.len() < self.snapshot_byte_len() {
            return Err(SnapshotError::BufferTooSmall {
                required_bytes: self.snapshot_byte_len(),
            });
        }
        let mut r = SnapshotReader::new(src);
        r.read_header(0x4b495432, 2, rate)?;
        self.params.decode(&mut r)?;
        for p in &mut self.pads {
            p.align.decode(&mut r)?;
            p.cursor.decode(&mut r)?;
        }
        for p in &mut self.pads {
            p.source
                .read_snapshot(rate, r.read_bytes(p.source.snapshot_byte_len())?)?;
        }
        Ok(())
    }
}
