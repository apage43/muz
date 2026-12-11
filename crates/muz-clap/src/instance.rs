//! Safe in-process form of the plugin: one `muz-kernels` device driven by
//! note, expression and parameter events.
//!
//! `queue_param`, `push_event`, `render_with`, `process` and `reset` never
//! allocate; construction and state serialisation do.

use crate::{MUZ2_CLAP_FX_ID, MUZ2_CLAP_INSTRUMENT_ID};
use muz_interchange::{
    DEVICE_STATE_MAGIC, DEVICE_STATE_VERSION, DeviceState, DeviceStateError,
    MUZ2_PITCH_BEND_RANGE_SEMITONES, MUZ2_RESERVED_CONTROLLERS,
};
use muz_kernels::{KernelError, instantiate_kernel};
use muz_rt::{AudioBlock, AudioKernel, SnapshotError, SnapshotReader, SnapshotWriter};
use muz_types::devices::param::synth_string_instrument as string;
use muz_types::{
    CANONICAL_PPQ, DefId, DeviceCategory, DeviceInstanceSpec, DeviceSpec, GestureEvent,
    GestureKind, NodeId, ParamIdx, ScoreTick, StringLaneTarget, TransportSlice, VoiceMode,
};
use std::fmt;

/// Internal processing quantum, matching the engine's graph executor.
pub const MUZ2_BLOCK_FRAMES: usize = 256;
/// Polyphony of the native instrument kernels.
pub const MUZ2_VOICES: usize = 16;
const EVENT_CAPACITY: usize = 4096;
/// Releases may use the headroom so a flooded queue never strands a note.
const EVENT_SOFT_LIMIT: usize = EVENT_CAPACITY - MUZ2_VOICES;
const SNAPSHOT_MAGIC: &[u8; 4] = b"MZSB";
const SNAPSHOT_VERSION: u32 = 3;
/// Magic, version, rate, tone counter, stream position, controller state and
/// the two section lengths.
const SNAPSHOT_FIXED_BYTES: usize = 4 + 4 + 4 + 8 + 8 + CONTROLLER_BYTES + 4 + 4;
/// Pitch-wheel range (semitones, cents) and the selected (N)RPN.
const CONTROLLER_BYTES: usize = 4;
const SNAPSHOT_VOICE_BYTES: usize = 1 + 4 + 3 * 2 + 8 + 4 + 8 + 8;
/// A null (N)RPN selector byte.
const RPN_NULL: u8 = 127;
/// Parameter, value and glide length (0 for a set).
const SNAPSHOT_PARAM_BYTES: usize = 2 + 4 + 4;

type Channels = [[f32; MUZ2_BLOCK_FRAMES]; 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Muz2PluginKind {
    Instrument,
    Fx,
}

impl Muz2PluginKind {
    pub const fn plugin_id(self) -> &'static str {
        match self {
            Self::Instrument => MUZ2_CLAP_INSTRUMENT_ID,
            Self::Fx => MUZ2_CLAP_FX_ID,
        }
    }

    pub const fn accepts(self, category: DeviceCategory) -> bool {
        match self {
            Self::Instrument => matches!(
                category,
                DeviceCategory::Instrument | DeviceCategory::VocalSynth
            ),
            Self::Fx => matches!(category, DeviceCategory::InsertFx | DeviceCategory::BusFx),
        }
    }

    const fn default_type_id(self) -> &'static str {
        match self {
            Self::Instrument => "synth.studio",
            Self::Fx => "fx.gain",
        }
    }
}

/// CLAP note identity; `-1` in any field of a query matches every note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoteAddress {
    pub note_id: i32,
    pub port: i16,
    pub channel: i16,
    pub key: i16,
}

impl NoteAddress {
    fn selects(self, note: Self) -> bool {
        (self.note_id == -1 || self.note_id == note.note_id)
            && (self.port == -1 || self.port == note.port)
            && (self.channel == -1 || self.channel == note.channel)
            && (self.key == -1 || self.key == note.key)
    }
}

/// CLAP note expressions, each delivered to the device's per-note expression
/// lane of the same name with the value the renderer would send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Muz2Expression {
    /// Linear gain (CLAP: `0 < x <= 4`): the `volume` lane.
    Volume,
    /// `0` left, `0.5` centre, `1` right: the `pan` lane, read as `-1..1`.
    Pan,
    /// Semitones relative to the note's key: the `tuning` lane for a device
    /// that consumes it, otherwise an instant glide of the note's pitch (see
    /// [`muz_interchange::muz2_tuning_is_lane`]).
    Tuning,
    /// `0..1`: the `vibrato` lane.
    Vibrato,
    /// `0..1`: the `expression` lane.
    Expression,
    /// `0..1`: the `brightness` lane.
    Brightness,
    /// `0..1`: the `pressure` lane.
    Pressure,
}

impl Muz2Expression {
    /// The `GestureKind::VoiceExpression` parameter, as in
    /// `muz_kernels::EXPRESSION_LANES`.
    pub const fn lane(self) -> ParamIdx {
        ParamIdx(match self {
            Self::Volume => 0,
            Self::Pan => 1,
            Self::Expression => 2,
            Self::Tuning => 3,
            Self::Vibrato => 5,
            Self::Brightness => 6,
            Self::Pressure => 7,
        })
    }

    /// The lane value for a CLAP expression value.
    fn lane_value(self, value: f64) -> f32 {
        match self {
            Self::Volume => value.max(0.0) as f32,
            Self::Pan => (value.clamp(0.0, 1.0) * 2.0 - 1.0) as f32,
            _ => value as f32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Muz2EventKind {
    NoteOn {
        note: NoteAddress,
        velocity: f64,
    },
    NoteOff {
        note: NoteAddress,
        velocity: f64,
    },
    NoteChoke {
        note: NoteAddress,
    },
    NoteExpression {
        note: NoteAddress,
        expression: Muz2Expression,
        value: f64,
    },
    ParamValue {
        param: ParamIdx,
        value: f64,
    },
    /// MIDI controller `cc` (0-127), `value` normalised to `0..=1`. The
    /// controllers in `MUZ2_RESERVED_CONTROLLERS` drive RPN 0 (the pitch-wheel
    /// range) instead of reaching the device.
    ControlChange {
        cc: u8,
        value: f64,
    },
    /// Pitch wheel, `-1..=1` with `0` centred; scaled by the pitch-wheel
    /// range into a channel pitch bend.
    PitchWheel {
        value: f64,
    },
    /// Pitch-wheel range (MIDI 2.0 RPN 0); MIDI 1.0 hosts set it with the
    /// controller sequence instead.
    BendRange {
        semitones: u8,
        cents: u8,
    },
    /// Aftertouch `0..=1`: the `pressure` lane of the held notes `note`
    /// selects (every note for channel aftertouch).
    PolyPressure {
        note: NoteAddress,
        value: f64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Muz2Event {
    /// Frame offset within the block; events must be in non-decreasing order.
    pub offset: u32,
    pub kind: Muz2EventKind,
}

/// Host timeline position at the start of the next block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostTransport {
    pub beats: f64,
    pub bpm: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Muz2Error {
    State(DeviceStateError),
    WrongPluginKind {
        type_id: String,
    },
    InvalidSampleRate,
    Snapshot(SnapshotError),
    CorruptSnapshot,
    /// The device in the state cannot be instantiated (unknown type, missing
    /// or unreadable asset).
    Kernel(KernelError),
}

impl fmt::Display for Muz2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(e) => write!(f, "{e}"),
            Self::WrongPluginKind { type_id } => {
                write!(f, "device `{type_id}` does not match this plugin kind")
            }
            Self::InvalidSampleRate => f.write_str("invalid sample rate"),
            Self::Snapshot(e) => match e {
                SnapshotError::UnsupportedByKernel => {
                    f.write_str("snapshot is not supported by this device")
                }
                SnapshotError::BufferTooSmall { required_bytes } => {
                    write!(
                        f,
                        "snapshot buffer is too small (needs {required_bytes} bytes)"
                    )
                }
                SnapshotError::InvalidMagicOrVersion => {
                    f.write_str("invalid snapshot header or unsupported version")
                }
                SnapshotError::SampleRateMismatch { expected, found } => write!(
                    f,
                    "snapshot sample rate mismatch: expected {expected} Hz, found {found} Hz"
                ),
                SnapshotError::CorruptPayload => f.write_str("snapshot payload is corrupt"),
            },
            Self::CorruptSnapshot => f.write_str("corrupt plugin snapshot"),
            Self::Kernel(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Muz2Error {}

impl From<DeviceStateError> for Muz2Error {
    fn from(e: DeviceStateError) -> Self {
        Self::State(e)
    }
}

impl From<KernelError> for Muz2Error {
    fn from(e: KernelError) -> Self {
        Self::Kernel(e)
    }
}

impl From<SnapshotError> for Muz2Error {
    fn from(e: SnapshotError) -> Self {
        Self::Snapshot(e)
    }
}

#[derive(Clone, Copy)]
struct Voice {
    held: bool,
    note: NoteAddress,
    /// Monotonic, so it also orders voices by age; 0 for a slot never used.
    tone: u64,
    velocity: f32,
    pitch: f64,
    /// Instance frame of the note-off, once released.
    released: u64,
}

const SILENT_VOICE: Voice = Voice {
    held: false,
    note: NoteAddress {
        note_id: -1,
        port: -1,
        channel: -1,
        key: -1,
    },
    tone: 0,
    velocity: 0.0,
    pitch: 0.0,
    released: 0,
};

// Live expression follows its note attack, so the instrument can bind it to
// that pending tone. An authored score may stage these lanes before attack.
fn gesture_priority(kind: &GestureKind) -> u8 {
    match kind {
        GestureKind::Keyswitch { .. } | GestureKind::StringTechniqueSet { .. } => 0,
        GestureKind::ControlChange { .. } | GestureKind::PitchBend { .. } => 1,
        GestureKind::StringLaneRamp {
            target: StringLaneTarget::Tone(_),
            ..
        } => 4,
        GestureKind::ParamSet { .. } | GestureKind::ParamLinearRamp { .. } => 2,
        GestureKind::NoteOff { .. } => 3,
        GestureKind::NoteOn { .. } | GestureKind::NoteGlide { .. } => 5,
        GestureKind::VoiceExpression { .. }
        | GestureKind::VoiceExpressionRamp { .. }
        | GestureKind::StringLaneRamp {
            target: StringLaneTarget::ToneExpression(_),
            ..
        }
        | GestureKind::StringBowTurn { .. } => 6,
        GestureKind::StringLaneRamp { .. } => 1,
    }
}

fn gesture_voice(kind: &GestureKind) -> (Option<u16>, Option<DefId>) {
    match *kind {
        GestureKind::NoteOn {
            voice_slot,
            tone_id,
            ..
        }
        | GestureKind::NoteGlide {
            voice_slot,
            tone_id,
            ..
        }
        | GestureKind::NoteOff {
            voice_slot,
            tone_id,
            ..
        } => (Some(voice_slot), Some(tone_id)),
        GestureKind::VoiceExpression { voice_slot, .. }
        | GestureKind::VoiceExpressionRamp { voice_slot, .. } => (Some(voice_slot), None),
        GestureKind::StringLaneRamp {
            target: StringLaneTarget::ToneExpression(tone_id),
            ..
        } => (None, Some(tone_id)),
        _ => (None, None),
    }
}

/// Pitch-wheel range and the registered-parameter selection (MIDI RPN).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Controllers {
    bend_semitones: u8,
    bend_cents: u8,
    /// Selected registered parameter `(msb, lsb)`; [`RPN_NULL`] when none,
    /// or when a non-registered parameter is selected.
    rpn: [u8; 2],
}

impl Controllers {
    const DEFAULT: Self = Self {
        bend_semitones: MUZ2_PITCH_BEND_RANGE_SEMITONES as u8,
        bend_cents: 0,
        rpn: [RPN_NULL; 2],
    };

    fn bend_range(self) -> f64 {
        f64::from(self.bend_semitones) + f64::from(self.bend_cents) / 100.0
    }

    /// Applies one controller of the RPN protocol.
    fn apply(&mut self, cc: u8, value: u8) {
        match cc {
            101 => self.rpn[0] = value,
            100 => self.rpn[1] = value,
            // A non-registered parameter takes data entry away from RPN 0.
            98 | 99 => self.rpn = [RPN_NULL; 2],
            6 if self.rpn == [0, 0] => self.bend_semitones = value,
            38 if self.rpn == [0, 0] => self.bend_cents = value,
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct Param {
    index: u16,
    value: f32,
    /// Differs from what the kernel restores on `reset`.
    touched: bool,
}

pub struct Muz2ClapInstance {
    kind: Muz2PluginKind,
    /// State as loaded; live parameter values are overlaid by [`Self::state`].
    document: DeviceState,
    spec: DeviceSpec,
    /// Host-visible parameters, ascending by index.
    params: Vec<Param>,
    kernel: Box<dyn AudioKernel>,
    sample_rate: u32,
    voices: [Voice; MUZ2_VOICES],
    next_tone: u64,
    frame: u64,
    transport: Option<HostTransport>,
    pending: Vec<GestureEvent>,
    chunk: Vec<GestureEvent>,
    /// Tuning expressions reach the device as its `tuning` lane.
    tuning_lane: bool,
    string_instrument: bool,
    controllers: Controllers,
}

impl Muz2ClapInstance {
    pub fn new(kind: Muz2PluginKind, sample_rate: u32) -> Result<Self, Muz2Error> {
        let type_id = kind.default_type_id();
        let state = DeviceState {
            magic: DEVICE_STATE_MAGIC,
            version: DEVICE_STATE_VERSION,
            type_id: type_id.to_owned(),
            params: Vec::new(),
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            param_specs: Vec::new(),
        };
        let mut instance = Self::from_state(kind, state, sample_rate)?;
        // A fresh device persists its full schema.
        instance.document.params = instance
            .spec
            .params
            .iter()
            .map(|p| (p.index.0, p.id.clone(), p.default_value))
            .collect();
        Ok(instance)
    }

    pub fn from_state(
        kind: Muz2PluginKind,
        state: DeviceState,
        sample_rate: u32,
    ) -> Result<Self, Muz2Error> {
        if sample_rate == 0 {
            return Err(Muz2Error::InvalidSampleRate);
        }
        state.validate()?;
        let spec = state.host_spec(kind == Muz2PluginKind::Instrument);
        if !kind.accepts(spec.category) {
            return Err(Muz2Error::WrongPluginKind {
                type_id: state.type_id,
            });
        }
        let mut instance = DeviceInstanceSpec {
            node_id: NodeId(1),
            path: String::new(),
            spec,
            param_values: Vec::new(),
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        };
        state.apply_to_instance(&mut instance)?;
        let mut kernel = instantiate_kernel(&instance, sample_rate)?;
        kernel.reset(sample_rate);
        let mut params: Vec<Param> = instance
            .spec
            .params
            .iter()
            .map(|p| Param {
                index: p.index.0,
                value: state
                    .params
                    .iter()
                    .find(|(index, ..)| *index == p.index.0)
                    .map_or(p.default_value, |&(_, _, value)| value),
                touched: false,
            })
            .collect();
        params.sort_by_key(|p| p.index);
        params.dedup_by_key(|p| p.index);
        let tuning_lane = state.tuning_is_lane();
        let string_instrument = instance.spec.type_id == string::TYPE_ID;
        Ok(Self {
            kind,
            document: state,
            spec: instance.spec,
            params,
            kernel,
            sample_rate,
            voices: [SILENT_VOICE; MUZ2_VOICES],
            next_tone: 1,
            frame: 0,
            transport: None,
            pending: Vec::with_capacity(EVENT_CAPACITY),
            chunk: Vec::with_capacity(EVENT_CAPACITY),
            tuning_lane,
            string_instrument,
            controllers: Controllers::DEFAULT,
        })
    }

    /// Gestures queued for the next block.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> &[GestureEvent] {
        &self.pending
    }

    /// Pitch-wheel travel each way, in semitones: the MIDI default of
    /// `MUZ2_PITCH_BEND_RANGE_SEMITONES` until RPN 0 sets another.
    pub fn pitch_bend_range(&self) -> f64 {
        self.controllers.bend_range()
    }

    pub fn kind(&self) -> Muz2PluginKind {
        self.kind
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Schema driving the host-visible parameters.
    pub fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    pub fn param(&self, param: ParamIdx) -> Option<f32> {
        let slot = self
            .params
            .binary_search_by_key(&param.0, |p| p.index)
            .ok()?;
        Some(self.params[slot].value)
    }

    /// Current device state, including parameter changes since loading.
    pub fn state(&self) -> DeviceState {
        let mut state = self.document.clone();
        for param in &self.params {
            match state.params.iter_mut().find(|p| p.0 == param.index) {
                Some(entry) => entry.2 = param.value,
                None if param.touched => {
                    let name = self
                        .spec
                        .params
                        .iter()
                        .find(|p| p.index.0 == param.index)
                        .map(|p| p.id.clone())
                        .unwrap_or_default();
                    state.params.push((param.index, name, param.value));
                }
                None => {}
            }
        }
        state.params.sort_by_key(|p| p.0);
        state
    }

    /// Replaces the device. `self` is unchanged on error.
    pub fn load_device_state(&mut self, state: DeviceState) -> Result<(), Muz2Error> {
        *self = Self::from_state(self.kind, state, self.sample_rate)?;
        Ok(())
    }

    /// Serialised `DeviceState` chunk.
    pub fn save_state(&self) -> Result<Vec<u8>, Muz2Error> {
        Ok(self.state().to_chunk()?)
    }

    /// `DeviceState` chunk followed by a DSP snapshot for exact continuation.
    pub fn save_state_with_snapshot(&self) -> Result<Vec<u8>, Muz2Error> {
        let mut out = self.save_state()?;
        let mut kernel = vec![0; self.kernel.snapshot_byte_len()];
        let used = self.kernel.write_snapshot(self.sample_rate, &mut kernel)?;
        kernel.truncate(used);

        // Header, voice table, unprocessed parameter changes, kernel arena.
        let mut section = vec![
            0;
            SNAPSHOT_FIXED_BYTES
                + MUZ2_VOICES * SNAPSHOT_VOICE_BYTES
                + self.pending.len() * SNAPSHOT_PARAM_BYTES
                + used
        ];
        let mut w = SnapshotWriter::new(&mut section);
        w.write_bytes(SNAPSHOT_MAGIC)?;
        w.write_u32(SNAPSHOT_VERSION)?;
        w.write_u32(self.sample_rate)?;
        w.write_u64(self.next_tone)?;
        // The stream position: where the engine's block grid falls, whether a
        // host change is the stream's starting value, and the age of voices.
        w.write_u64(self.frame)?;
        let c = self.controllers;
        w.write_bytes(&[c.bend_semitones, c.bend_cents, c.rpn[0], c.rpn[1]])?;
        for v in &self.voices {
            w.write_bytes(&[u8::from(v.held)])?;
            w.write_u32(v.note.note_id as u32)?;
            for field in [v.note.port, v.note.channel, v.note.key] {
                w.write_bytes(&field.to_le_bytes())?;
            }
            w.write_u64(v.tone)?;
            w.write_f32(v.velocity)?;
            w.write_f64(v.pitch)?;
            w.write_u64(v.released)?;
        }
        let queued = |e: &GestureEvent| match e.kind {
            GestureKind::ParamSet { param, value } => Some((param, value, 0)),
            GestureKind::ParamLinearRamp {
                param,
                target,
                duration_frames,
            } => Some((param, target, duration_frames.max(1))),
            _ => None,
        };
        w.write_u32(self.pending.iter().filter_map(queued).count() as u32)?;
        for (param, value, glide) in self.pending.iter().filter_map(queued) {
            w.write_bytes(&param.0.to_le_bytes())?;
            w.write_f32(value)?;
            w.write_u32(glide)?;
        }
        w.write_u32(used as u32)?;
        w.write_bytes(&kernel)?;
        let length = w.position();
        section.truncate(length);
        out.extend_from_slice(&section);
        Ok(out)
    }

    /// Splits a saved stream into its state and optional snapshot section.
    pub fn split_state(bytes: &[u8]) -> Result<(DeviceState, Option<&[u8]>), Muz2Error> {
        let (state, used) = DeviceState::from_chunk_prefix(bytes)?;
        let rest = &bytes[used..];
        if !rest.is_empty() && !rest.starts_with(SNAPSHOT_MAGIC) {
            return Err(Muz2Error::CorruptSnapshot);
        }
        Ok((state, (!rest.is_empty()).then_some(rest)))
    }

    /// Loads either saved form. `self` is unchanged on error.
    pub fn load_state(&mut self, bytes: &[u8]) -> Result<(), Muz2Error> {
        let (state, snapshot) = Self::split_state(bytes)?;
        let mut next = Self::from_state(self.kind, state, self.sample_rate)?;
        if let Some(section) = snapshot {
            next.restore_snapshot(section)?;
        }
        *self = next;
        Ok(())
    }

    /// Restores a snapshot section onto a device built from the matching state.
    /// `self` is unchanged on error.
    pub fn restore_snapshot(&mut self, section: &[u8]) -> Result<(), Muz2Error> {
        let mut r = SnapshotReader::new(section);
        if r.read_bytes(4)? != SNAPSHOT_MAGIC || r.read_u32()? != SNAPSHOT_VERSION {
            return Err(Muz2Error::CorruptSnapshot);
        }
        let found = r.read_u32()?;
        if found != self.sample_rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.sample_rate,
                found,
            }
            .into());
        }
        let next_tone = r.read_u64()?;
        let frame = r.read_u64()?;
        let controllers = match *r.read_bytes(CONTROLLER_BYTES)? {
            [bend_semitones, bend_cents, msb, lsb]
                if [bend_semitones, bend_cents, msb, lsb]
                    .iter()
                    .all(|&b| b < 128) =>
            {
                Controllers {
                    bend_semitones,
                    bend_cents,
                    rpn: [msb, lsb],
                }
            }
            _ => return Err(Muz2Error::CorruptSnapshot),
        };
        let mut voices = [SILENT_VOICE; MUZ2_VOICES];
        let read_i16 = |r: &mut SnapshotReader<'_>| -> Result<i16, Muz2Error> {
            let bytes = r.read_bytes(2)?;
            Ok(i16::from_le_bytes([bytes[0], bytes[1]]))
        };
        for v in &mut voices {
            v.held = r.read_bytes(1)?[0] != 0;
            v.note.note_id = r.read_u32()? as i32;
            v.note.port = read_i16(&mut r)?;
            v.note.channel = read_i16(&mut r)?;
            v.note.key = read_i16(&mut r)?;
            v.tone = r.read_u64()?;
            v.velocity = r.read_f32()?;
            v.pitch = r.read_f64()?;
            v.released = r.read_u64()?;
        }
        let count = r.read_u32()? as usize;
        if count > EVENT_CAPACITY {
            return Err(Muz2Error::CorruptSnapshot);
        }
        let mut queued = Vec::with_capacity(count);
        for _ in 0..count {
            let index = read_i16(&mut r)? as u16;
            let value = r.read_f32()?;
            queued.push((ParamIdx(index), value, r.read_u32()?));
        }
        let length = r.read_u32()? as usize;
        let kernel = r.read_bytes(length)?;
        if r.read_bytes(1).is_ok() {
            return Err(Muz2Error::CorruptSnapshot);
        }
        self.kernel.read_snapshot(self.sample_rate, kernel)?;
        self.voices = voices;
        self.next_tone = next_tone;
        self.frame = frame;
        self.controllers = controllers;
        self.pending.clear();
        for (param, value, glide) in queued {
            let kind = match glide {
                0 => GestureKind::ParamSet { param, value },
                duration_frames => GestureKind::ParamLinearRamp {
                    param,
                    target: value,
                    duration_frames,
                },
            };
            self.pending.push(GestureEvent {
                sample_offset: 0,
                kind,
            });
        }
        for param in &mut self.params {
            param.touched = true;
        }
        Ok(())
    }

    /// Rebuilds the DSP at a new rate, keeping the current parameter values.
    pub fn set_sample_rate(&mut self, sample_rate: u32) -> Result<(), Muz2Error> {
        *self = Self::from_state(self.kind, self.state(), sample_rate)?;
        Ok(())
    }

    /// Silences all voices and clears DSP history; parameter values and the
    /// pitch-wheel range persist.
    pub fn reset(&mut self) {
        self.kernel.reset(self.sample_rate);
        self.voices = [SILENT_VOICE; MUZ2_VOICES];
        self.controllers.rpn = [RPN_NULL; 2];
        self.frame = 0;
        self.pending.clear();
        for p in self.params.iter().filter(|p| p.touched) {
            if self.pending.len() < EVENT_SOFT_LIMIT {
                self.pending.push(GestureEvent {
                    sample_offset: 0,
                    kind: GestureKind::ParamSet {
                        param: ParamIdx(p.index),
                        value: p.value,
                    },
                });
            }
        }
    }

    pub fn set_transport(&mut self, transport: Option<HostTransport>) {
        self.transport = transport;
    }

    fn set_param(&mut self, param: ParamIdx, value: f64) -> Option<f32> {
        let value = value as f32;
        if !value.is_finite() {
            return None;
        }
        let slot = self
            .params
            .binary_search_by_key(&param.0, |p| p.index)
            .ok()?;
        self.params[slot].value = value;
        self.params[slot].touched = true;
        Some(value)
    }

    /// The gesture for a host's change of `param` to `value` at `offset` in
    /// the next block: the engine's live smoothing policy
    /// ([`muz_types::live_param_gesture`]), so a continuous parameter glides
    /// instead of stepping. At the very start of the stream (a fresh or reset
    /// device) the value is the starting state and is set at once, as the
    /// engine sets a stream's initial values.
    fn host_param_gesture(&self, param: ParamIdx, value: f32, offset: u32) -> GestureKind {
        if self.frame == 0 && offset == 0 {
            return GestureKind::ParamSet { param, value };
        }
        let scale = self
            .spec
            .params
            .iter()
            .find(|p| p.index == param)
            .map(|p| p.scale);
        muz_types::live_param_gesture(scale, param, value, self.sample_rate)
    }

    /// Applies a parameter change outside a block (CLAP `params.flush`).
    pub fn queue_param(&mut self, param: ParamIdx, value: f64) {
        let Some(value) = self.set_param(param, value) else {
            return;
        };
        let kind = self.host_param_gesture(param, value, 0);
        let existing = self.pending.iter().position(|e| {
            matches!(
                e.kind,
                GestureKind::ParamSet { param: p, .. } | GestureKind::ParamLinearRamp { param: p, .. }
                    if p == param
            )
        });
        match existing {
            Some(index) => self.pending[index].kind = kind,
            None if self.pending.len() < EVENT_SOFT_LIMIT => self.pending.push(GestureEvent {
                sample_offset: 0,
                kind,
            }),
            None => {}
        }
    }

    /// Queues a gesture at `offset`, which is never before the last queued
    /// one. Within a frame it is placed in the renderer's order, except that
    /// it never moves before an earlier gesture of the same voice.
    fn emit(&mut self, offset: u32, kind: GestureKind) {
        if self.pending.len() >= EVENT_CAPACITY {
            return;
        }
        let priority = gesture_priority(&kind);
        let (slot, tone) = gesture_voice(&kind);
        let mut at = self.pending.len();
        while at > 0 {
            let before = &self.pending[at - 1];
            if before.sample_offset < offset || gesture_priority(&before.kind) <= priority {
                break;
            }
            let (before_slot, before_tone) = gesture_voice(&before.kind);
            if (slot.is_some() && slot == before_slot) || (tone.is_some() && tone == before_tone) {
                break;
            }
            at -= 1;
        }
        // Within the reserved capacity, so this never allocates.
        self.pending.insert(
            at,
            GestureEvent {
                sample_offset: offset,
                kind,
            },
        );
    }

    /// Per-note expression `lane` for the held voices `note` selects.
    /// Released voices are left alone: a glide would re-open them.
    fn express(&mut self, offset: u32, note: NoteAddress, lane: ParamIdx, value: f32) {
        for slot in 0..MUZ2_VOICES {
            let v = self.voices[slot];
            if !v.held || !note.selects(v.note) || self.pending.len() >= EVENT_SOFT_LIMIT {
                continue;
            }
            let kind = if self.string_instrument {
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::ToneExpression(DefId(v.tone)),
                    param: lane,
                    value,
                    duration_frames: 0,
                }
            } else {
                GestureKind::VoiceExpression {
                    voice_slot: slot as u16,
                    param: lane,
                    value,
                }
            };
            self.emit(offset, kind);
        }
    }

    /// Translates one event of the upcoming `frames`-long block into gestures.
    pub fn push_event(&mut self, event: Muz2Event, frames: u32) {
        let floor = self.pending.last().map_or(0, |e| e.sample_offset);
        let offset = event.offset.min(frames.saturating_sub(1)).max(floor);
        let full = self.pending.len() >= EVENT_SOFT_LIMIT;
        let instrument = self.kind == Muz2PluginKind::Instrument;
        match event.kind {
            Muz2EventKind::ParamValue { param, value } => {
                if !full && let Some(value) = self.set_param(param, value) {
                    let kind = self.host_param_gesture(param, value, offset);
                    self.emit(offset, kind);
                }
            }
            Muz2EventKind::NoteOn { note, velocity } => {
                if full || !instrument || note.key < 0 || !velocity.is_finite() {
                    return;
                }
                let slot = self.allocate();
                let tone = self.next_tone;
                // Tone 0 marks a slot never used.
                self.next_tone = self.next_tone.wrapping_add(1).max(1);
                let velocity = (velocity as f32).clamp(0.0, 1.0);
                let pitch = f64::from(note.key);
                self.voices[slot] = Voice {
                    held: true,
                    note,
                    tone,
                    velocity,
                    pitch,
                    released: 0,
                };
                self.emit(
                    offset,
                    GestureKind::NoteOn {
                        voice_slot: slot as u16,
                        voicing_id: DefId(tone),
                        tone_id: DefId(tone),
                        pitch_midi: pitch,
                        velocity,
                    },
                );
            }
            Muz2EventKind::NoteOff { note, velocity } => {
                self.release(offset, note, velocity as f32);
            }
            Muz2EventKind::NoteChoke { note } => self.release(offset, note, 0.0),
            Muz2EventKind::NoteExpression {
                note,
                expression,
                value,
            } => {
                if !value.is_finite() {
                    return;
                }
                if expression != Muz2Expression::Tuning || self.tuning_lane {
                    let value = expression.lane_value(value);
                    self.express(offset, note, expression.lane(), value);
                    return;
                }
                // A device without a tuning lane glides the note's pitch, as
                // the renderer plays a tied pitch change.
                for slot in 0..MUZ2_VOICES {
                    let mut v = self.voices[slot];
                    if !v.held || !note.selects(v.note) || self.pending.len() >= EVENT_SOFT_LIMIT {
                        continue;
                    }
                    let pitch = f64::from(v.note.key) + value;
                    if pitch == v.pitch {
                        // A glide to the pitch it plays changes nothing.
                        continue;
                    }
                    v.pitch = pitch;
                    self.voices[slot] = v;
                    self.emit(
                        offset,
                        GestureKind::NoteGlide {
                            voice_slot: slot as u16,
                            voicing_id: DefId(v.tone),
                            tone_id: DefId(v.tone),
                            predecessor_tone_id: DefId(v.tone),
                            target_pitch_midi: v.pitch,
                            glide_frames: 0,
                            velocity: v.velocity,
                        },
                    );
                }
            }
            Muz2EventKind::ControlChange { cc, value } => {
                if full || cc > 127 || !value.is_finite() {
                    return;
                }
                let value = value.clamp(0.0, 1.0);
                if MUZ2_RESERVED_CONTROLLERS.contains(&cc) {
                    self.controllers.apply(cc, (value * 127.0).round() as u8);
                    return;
                }
                self.emit(
                    offset,
                    GestureKind::ControlChange {
                        cc,
                        value: value as f32,
                    },
                );
            }
            Muz2EventKind::PitchWheel { value } => {
                if full || !value.is_finite() {
                    return;
                }
                let semitones = value.clamp(-1.0, 1.0) * self.controllers.bend_range();
                self.emit(
                    offset,
                    GestureKind::PitchBend {
                        semitones: semitones as f32,
                    },
                );
            }
            Muz2EventKind::BendRange { semitones, cents } => {
                self.controllers.bend_semitones = semitones.min(127);
                self.controllers.bend_cents = cents.min(127);
            }
            Muz2EventKind::PolyPressure { note, value } => {
                if value.is_finite() {
                    let lane = Muz2Expression::Pressure;
                    self.express(offset, note, lane.lane(), lane.lane_value(value));
                }
            }
        }
    }

    /// The voice slot for a new note, as the renderer allocates with its
    /// default policy (`muz_perform::allocate_voices`): the lowest slot never
    /// used, so a release rings out while another is free; else the slot
    /// released longest ago; else the held note that started earliest.
    fn allocate(&self) -> usize {
        if let Some(unused) = self.voices.iter().position(|v| v.tone == 0) {
            return unused;
        }
        (0..MUZ2_VOICES)
            .min_by_key(|&i| {
                let v = self.voices[i];
                (v.held, if v.held { v.tone } else { v.released })
            })
            .unwrap_or(0)
    }

    fn release(&mut self, offset: u32, note: NoteAddress, velocity: f32) {
        for slot in 0..MUZ2_VOICES {
            let v = self.voices[slot];
            if v.held && note.selects(v.note) {
                self.voices[slot].held = false;
                self.voices[slot].released = self.frame.wrapping_add(u64::from(offset));
                self.emit(
                    offset,
                    GestureKind::NoteOff {
                        voice_slot: slot as u16,
                        tone_id: DefId(v.tone),
                        release_velocity: velocity,
                    },
                );
            }
        }
    }

    fn transport_slice(&self, start: usize, frames: usize) -> TransportSlice {
        let tick = |offset: usize| {
            self.transport.map_or(ScoreTick::ZERO, |t| {
                let beats = t.beats + offset as f64 / f64::from(self.sample_rate) * t.bpm / 60.0;
                ScoreTick((beats * CANONICAL_PPQ as f64).round() as i64)
            })
        };
        TransportSlice {
            start_tick: tick(start),
            end_tick: tick(start + frames),
            start_frame: self.frame.wrapping_add(start as u64),
            frames: frames as u32,
        }
    }

    /// Renders the block whose events were queued with [`Self::push_event`].
    /// `load` fills the zeroed main and sidechain scratch for the chunk at
    /// `start` and returns whether an external sidechain is present; `store`
    /// consumes the rendered chunk. Chunks end on the instance's
    /// [`MUZ2_BLOCK_FRAMES`] grid, the engine's block grid, so a device whose
    /// processing depends on where blocks start (a filter that skips a block
    /// once its input and state are silent) renders as the engine does
    /// whenever the host's blocks are whole multiples of the grid.
    pub fn render_with(
        &mut self,
        frames: usize,
        mut load: impl FnMut(usize, usize, &mut Channels, &mut Channels) -> bool,
        mut store: impl FnMut(usize, usize, &Channels),
    ) {
        if frames == 0 {
            return;
        }
        // Subnormals are zero, as on every thread the engine runs kernels on.
        let _flush = muz_graph::DenormalGuard::new();
        let mut next = 0;
        let mut start = 0;
        while start < frames {
            let phase = (self.frame.wrapping_add(start as u64) % MUZ2_BLOCK_FRAMES as u64) as usize;
            let n = (frames - start).min(MUZ2_BLOCK_FRAMES - phase);
            self.chunk.clear();
            while let Some(&event) = self.pending.get(next) {
                if event.sample_offset as usize >= start + n {
                    break;
                }
                self.chunk.push(GestureEvent {
                    sample_offset: (event.sample_offset as usize).saturating_sub(start) as u32,
                    ..event
                });
                next += 1;
            }
            let mut input = [[0.0; MUZ2_BLOCK_FRAMES]; 2];
            let mut side = [[0.0; MUZ2_BLOCK_FRAMES]; 2];
            let mut output = [[0.0; MUZ2_BLOCK_FRAMES]; 2];
            let has_side = load(start, n, &mut input, &mut side);
            let transport = self.transport_slice(start, n);
            let sidechain = [&side[0][..n], &side[1][..n]];
            let [left, right] = &mut output;
            let _ = self.kernel.process(
                transport,
                &self.chunk,
                &mut AudioBlock {
                    inputs: &[&input[0][..n], &input[1][..n]],
                    sidechain: if has_side { &sidechain } else { &[] },
                    outputs: &mut [&mut left[..n], &mut right[..n]],
                    frames: n,
                },
            );
            store(start, n, &output);
            start += n;
        }
        self.pending.clear();
        self.frame = self.frame.wrapping_add(frames as u64);
    }

    /// Processes one block. Its length is that of the shorter output channel;
    /// missing or short inputs read as silence. `sidechain: None` keys any
    /// detector from the main input, as an unconnected engine edge does.
    pub fn process(
        &mut self,
        events: &[Muz2Event],
        input: Option<[&[f32]; 2]>,
        sidechain: Option<[&[f32]; 2]>,
        output: [&mut [f32]; 2],
    ) {
        let [left, right] = output;
        let frames = left.len().min(right.len());
        let block = u32::try_from(frames).unwrap_or(u32::MAX);
        for &event in events {
            self.push_event(event, block);
        }
        let copy = |source: [&[f32]; 2], start: usize, n: usize, dst: &mut Channels| {
            for (from, to) in source.iter().zip(dst) {
                let available = from.get(start..).unwrap_or(&[]);
                let len = available.len().min(n);
                to[..len].copy_from_slice(&available[..len]);
            }
        };
        self.render_with(
            frames,
            |start, n, main, side| {
                if let Some(source) = input {
                    copy(source, start, n, main);
                }
                if let Some(source) = sidechain {
                    copy(source, start, n, side);
                }
                sidechain.is_some()
            },
            |start, n, out| {
                left[start..start + n].copy_from_slice(&out[0][..n]);
                right[start..start + n].copy_from_slice(&out[1][..n]);
            },
        );
    }
}

/// [`Muz2ClapInstance::measure_tail_frames`] for a device still ringing after
/// [`TAIL_LIMIT_SECONDS`]; CLAP reads any value from `i32::MAX` up as infinite.
pub const MUZ2_TAIL_INFINITE: u32 = u32::MAX;
/// Longest tail measured before it is reported as infinite.
const TAIL_LIMIT_SECONDS: u32 = 20;
/// Output this long below [`TAIL_FLOOR`] ends a tail.
const TAIL_SILENCE_SECONDS: f64 = 0.25;
/// -96 dBFS.
const TAIL_FLOOR: f32 = 1.6e-5;
/// How long the probe note of an instrument is held.
const TAIL_NOTE_SECONDS: f64 = 0.1;

impl Muz2ClapInstance {
    /// Frames the device delays its output by.
    pub fn latency_frames(&self) -> u32 {
        self.kernel.latency_frames()
    }

    /// Frames of output that follow the end of the input: after a unit
    /// impulse for an effect, after the release of a short middle-C note for
    /// an instrument, until the output stays below -96 dBFS for a quarter of a
    /// second. [`MUZ2_TAIL_INFINITE`] when it is still sounding after twenty
    /// seconds. Runs the device, so it is reset before and after.
    pub fn measure_tail_frames(&mut self) -> u32 {
        self.reset();
        let rate = f64::from(self.sample_rate);
        let instrument = self.kind == Muz2PluginKind::Instrument;
        // The frame from which output counts as tail.
        let excitation_end = if instrument {
            (rate * TAIL_NOTE_SECONDS).round() as usize
        } else {
            1
        };
        let silence = (rate * TAIL_SILENCE_SECONDS).round() as usize;
        let limit = self.sample_rate as usize * TAIL_LIMIT_SECONDS as usize + excitation_end;
        let note = NoteAddress {
            note_id: -1,
            port: 0,
            channel: 0,
            key: 60,
        };
        let mut input = [0.0_f32; MUZ2_BLOCK_FRAMES];
        let (mut left, mut right) = ([0.0_f32; MUZ2_BLOCK_FRAMES], [0.0_f32; MUZ2_BLOCK_FRAMES]);
        let mut quiet_from = 0_usize;
        let mut frame = 0_usize;
        let tail = loop {
            if frame >= limit {
                break MUZ2_TAIL_INFINITE;
            }
            let block = MUZ2_BLOCK_FRAMES;
            let mut events = [None, None];
            if instrument {
                if frame == 0 {
                    events[0] = Some(Muz2Event {
                        offset: 0,
                        kind: Muz2EventKind::NoteOn {
                            note,
                            velocity: 0.8,
                        },
                    });
                }
                if (frame..frame + block).contains(&excitation_end) {
                    events[1] = Some(Muz2Event {
                        offset: (excitation_end - frame) as u32,
                        kind: Muz2EventKind::NoteOff {
                            note,
                            velocity: 0.0,
                        },
                    });
                }
            } else {
                input[0] = if frame == 0 { 1.0 } else { 0.0 };
            }
            let events: Vec<Muz2Event> = events.into_iter().flatten().collect();
            let source = (!instrument).then_some([&input[..], &input[..]]);
            self.process(&events, source, None, [&mut left, &mut right]);
            for (i, (l, r)) in left.iter().zip(&right).enumerate() {
                // A non-finite sample counts as sound: it never decays.
                if !(l.abs() <= TAIL_FLOOR && r.abs() <= TAIL_FLOOR) {
                    quiet_from = frame + i + 1;
                }
            }
            frame += block;
            let tail_start = quiet_from.max(excitation_end);
            if frame >= tail_start + silence {
                break u32::try_from(tail_start - excitation_end).unwrap_or(MUZ2_TAIL_INFINITE);
            }
        };
        self.reset();
        tail
    }
}
