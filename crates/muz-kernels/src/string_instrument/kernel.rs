//! `muz_rt::AudioKernel` (`Engine<StringInstrumentUnitAdapter>`) wrapper for
//! `synth.string_instrument`.
//!
//! Translates `GestureKind` events (`NoteOn`, `NoteGlide`, `NoteOff`,
//! `VoiceExpression`, `VoiceExpressionRamp`, `StringTechniqueSet`,
//! `StringLaneRamp`, `ControlChange`, `PitchBend`, `Keyswitch`) and catalogue
//! parameters (`muz_types::devices::param::synth_string_instrument`) into
//! zero-allocation calls on [`StringInstrumentUnit`].

use muz_rt::{AudioBlock, SnapshotError, SnapshotReader, SnapshotWriter};
use muz_types::devices::param::synth_string_instrument as p;
use muz_types::{
    BowDirection, GestureKind, NodeId, StringConstraint, StringContactZone, StringHarmonic,
    StringLaneTarget, StringMuteState, StringStroke, StringTechnique, StringVibratoMode,
};

use super::unit::{
    BowDir, Harmonic, MAX_PLAYERS, Mute, PlayerLane, Shading, Stroke, StringEvent,
    StringInstrumentUnit, StringLane, StringParamValues,
};
use crate::engine::{Engine, Unit, onset_seed};
use crate::expression_lanes::pan_gains;
use crate::processor::Ramp;
use crate::state::State;

const MAX_VOICES: usize = 32;
/// Techniques that can wait for their notes at once.
const TECH_QUEUE: usize = 16;
const LANE_COUNT: usize = 8;

const LANE_VOLUME: usize = 0;
const LANE_PAN: usize = 1;
const LANE_EXPRESSION: usize = 2;
const LANE_TUNING: usize = 3;
const LANE_LEVEL: usize = 4;
const LANE_VIBRATO: usize = 5;
const LANE_BRIGHTNESS: usize = 6;
const LANE_PRESSURE: usize = 7;

const KERNEL_MAGIC: u32 = 0x5354_524B;
/// Smoothing ramp for dynamic shading across slurs and tied bow reversals, s:
/// long enough for a bow turn to cross zero and establish Helmholtz lock before
/// a pp -> ff dynamic surge arrives, yet responsive for expressive phrasing.
const GLIDE_DYNAMIC_RAMP_S: f64 = 0.120;

fn lane_default(lane: usize) -> f32 {
    match lane {
        LANE_VOLUME | LANE_EXPRESSION | LANE_LEVEL => 1.0,
        _ => 0.0,
    }
}

#[derive(Clone, Copy, Debug)]
struct ExprLane {
    set: bool,
    value: f32,
    target: f32,
    step: f32,
    remaining: u32,
}

impl ExprLane {
    fn default_for(lane: usize) -> Self {
        let v = lane_default(lane);
        Self {
            set: false,
            value: v,
            target: v,
            step: 0.0,
            remaining: 0,
        }
    }

    fn set_immediate(&mut self, value: f32) {
        self.set = true;
        self.value = value;
        self.target = value;
        self.step = 0.0;
        self.remaining = 0;
    }

    fn set_ramp(&mut self, target: f32, duration_frames: u32) {
        self.set = true;
        if duration_frames == 0 {
            self.set_immediate(target);
        } else {
            self.target = target;
            self.remaining = duration_frames;
            self.step = (target - self.value) / duration_frames as f32;
        }
    }

    fn advance(&mut self) -> bool {
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.value = self.target;
                self.step = 0.0;
            } else {
                self.value += self.step;
            }
            true
        } else {
            false
        }
    }
}

impl Default for ExprLane {
    fn default() -> Self {
        Self::default_for(0)
    }
}

impl State for ExprLane {
    const SIZE: usize = 4 + 4 + 4 + 4 + 4;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_u32(u32::from(self.set))?;
        w.write_f32(self.value)?;
        w.write_f32(self.target)?;
        w.write_f32(self.step)?;
        w.write_u32(self.remaining)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.set = r.read_u32()? != 0;
        self.value = r.read_f32()?;
        self.target = r.read_f32()?;
        self.step = r.read_f32()?;
        self.remaining = r.read_u32()?;
        Ok(())
    }
}

fn default_lanes() -> [ExprLane; LANE_COUNT] {
    std::array::from_fn(ExprLane::default_for)
}

#[derive(Clone, Copy, Debug)]
struct VoiceState {
    active: bool,
    voice_slot: u16,
    pitch_midi: f64,
    velocity: f32,
    player_mask: u16,
    stroke: Stroke,
    bow_span_id: u32,
    onset_order: u64,
    lanes: [ExprLane; LANE_COUNT],
}

impl Default for VoiceState {
    fn default() -> Self {
        Self {
            active: false,
            voice_slot: 0,
            pitch_midi: 60.0,
            velocity: 0.8,
            player_mask: 0,
            stroke: Stroke::Legato,
            bow_span_id: 0,
            onset_order: 0,
            lanes: default_lanes(),
        }
    }
}

impl VoiceState {
    fn has_active_ramp(&self) -> bool {
        self.active && self.lanes.iter().any(|l| l.remaining > 0)
    }
}

fn encode_stroke(s: Stroke) -> u32 {
    match s {
        Stroke::Legato => 0,
        Stroke::Detache => 1,
        Stroke::Martele => 2,
        Stroke::Marcato => 3,
        Stroke::Staccato => 4,
        Stroke::Spiccato => 5,
        Stroke::Sautille => 6,
        Stroke::Ricochet(n) => 0x100 | u32::from(n),
        Stroke::Loure => 7,
        Stroke::TremoloMeasured => 8,
        Stroke::TremoloUnmeasured => 9,
        Stroke::ColLegnoBattuto => 10,
        Stroke::ColLegnoTratto => 11,
        Stroke::Pizzicato => 12,
        Stroke::SnapPizzicato => 13,
        Stroke::LeftHandPizzicato => 14,
    }
}

fn decode_stroke(v: u32) -> Result<Stroke, SnapshotError> {
    if (v & 0xFF00) == 0x100 {
        return Ok(Stroke::Ricochet((v & 0xFF) as u8));
    }
    Ok(match v {
        0 => Stroke::Legato,
        1 => Stroke::Detache,
        2 => Stroke::Martele,
        3 => Stroke::Marcato,
        4 => Stroke::Staccato,
        5 => Stroke::Spiccato,
        6 => Stroke::Sautille,
        7 => Stroke::Loure,
        8 => Stroke::TremoloMeasured,
        9 => Stroke::TremoloUnmeasured,
        10 => Stroke::ColLegnoBattuto,
        11 => Stroke::ColLegnoTratto,
        12 => Stroke::Pizzicato,
        13 => Stroke::SnapPizzicato,
        14 => Stroke::LeftHandPizzicato,
        _ => return Err(SnapshotError::CorruptPayload),
    })
}

fn map_stroke(s: StringStroke) -> Stroke {
    match s {
        StringStroke::Legato => Stroke::Legato,
        StringStroke::Detache => Stroke::Detache,
        StringStroke::Martele => Stroke::Martele,
        StringStroke::Marcato => Stroke::Marcato,
        StringStroke::Staccato => Stroke::Staccato,
        StringStroke::Spiccato => Stroke::Spiccato,
        StringStroke::Sautille => Stroke::Sautille,
        StringStroke::Ricochet(n) => Stroke::Ricochet(n),
        StringStroke::Loure => Stroke::Loure,
        StringStroke::TremoloMeasured => Stroke::TremoloMeasured,
        StringStroke::TremoloUnmeasured => Stroke::TremoloUnmeasured,
        StringStroke::ColLegnoBattuto => Stroke::ColLegnoBattuto,
        StringStroke::ColLegnoTratto => Stroke::ColLegnoTratto,
        StringStroke::Pizzicato => Stroke::Pizzicato,
        StringStroke::SnapPizzicato => Stroke::SnapPizzicato,
        StringStroke::LeftHandPizzicato => Stroke::LeftHandPizzicato,
    }
}

fn keyswitch_to_stroke(key: u8) -> Option<Stroke> {
    match key {
        0 | 24 => Some(Stroke::Legato),
        1 | 25 => Some(Stroke::Spiccato),
        2 | 26 => Some(Stroke::Marcato),
        3 | 27 => Some(Stroke::TremoloUnmeasured),
        4 | 28 => Some(Stroke::Pizzicato),
        5 | 29 => Some(Stroke::Detache),
        _ => None,
    }
}

impl State for VoiceState {
    const SIZE: usize = 4 * 5 + 8 * 2 + LANE_COUNT * ExprLane::SIZE;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_u32(u32::from(self.active))?;
        w.write_u32((u32::from(self.voice_slot) << 16) | u32::from(self.player_mask))?;
        w.write_f32(self.velocity)?;
        w.write_u32(encode_stroke(self.stroke))?;
        w.write_u32(self.bow_span_id)?;
        w.write_f64(self.pitch_midi)?;
        w.write_u64(self.onset_order)?;
        self.lanes.encode(w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.active = r.read_u32()? != 0;
        let packed = r.read_u32()?;
        self.voice_slot = (packed >> 16) as u16;
        self.player_mask = (packed & 0xFFFF) as u16;
        self.velocity = r.read_f32()?;
        self.stroke = decode_stroke(r.read_u32()?)?;
        self.bow_span_id = r.read_u32()?;
        self.pitch_midi = r.read_f64()?;
        self.onset_order = r.read_u64()?;
        self.lanes.decode(r)
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingNote {
    voice_slot: u16,
    pitch_midi: f64,
    velocity: f32,
    frame: u64,
    is_glide: bool,
    glide_frames: u32,
}

impl State for Option<PendingNote> {
    const SIZE: usize = 4 * 3 + 8 * 2;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        match *self {
            None => {
                w.write_u32(0)?;
                w.write_u32(0)?;
                w.write_u32(0)?;
                w.write_f64(0.0)?;
                w.write_u64(0)
            }
            Some(n) => {
                let flags = 1u32 | (u32::from(n.is_glide) << 1) | (u32::from(n.voice_slot) << 16);
                w.write_u32(flags)?;
                w.write_f32(n.velocity)?;
                w.write_u32(n.glide_frames)?;
                w.write_f64(n.pitch_midi)?;
                w.write_u64(n.frame)
            }
        }
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        let flags = r.read_u32()?;
        let velocity = r.read_f32()?;
        let glide_frames = r.read_u32()?;
        let pitch_midi = r.read_f64()?;
        let frame = r.read_u64()?;
        if (flags & 1) == 0 {
            *self = None;
        } else {
            *self = Some(PendingNote {
                voice_slot: (flags >> 16) as u16,
                pitch_midi,
                velocity,
                frame,
                is_glide: (flags & 2) != 0,
                glide_frames,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingSlotLanes {
    occupied: bool,
    voice_slot: u16,
    lanes: [ExprLane; LANE_COUNT],
}

impl Default for PendingSlotLanes {
    fn default() -> Self {
        Self {
            occupied: false,
            voice_slot: 0,
            lanes: default_lanes(),
        }
    }
}

impl State for PendingSlotLanes {
    const SIZE: usize = 4 + LANE_COUNT * ExprLane::SIZE;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_u32(u32::from(self.occupied) | (u32::from(self.voice_slot) << 16))?;
        self.lanes.encode(w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        let packed = r.read_u32()?;
        self.occupied = (packed & 1) != 0;
        self.voice_slot = (packed >> 16) as u16;
        self.lanes.decode(r)
    }
}

/// A technique waiting for the note it was sent ahead of.
#[derive(Clone, Copy, Debug, Default)]
struct StoredTech {
    present: bool,
    /// The player it is for; `u16::MAX` leaves it to whoever gets the note.
    player: u16,
    /// The frame it arrived at.
    frame: u64,
    string_idx: Option<u8>,
    tech: StringTechnique,
}

/// What the technique of the note a player is on asks of that player's
/// lanes, for as long as the note lasts.
#[derive(Clone, Copy, Debug, PartialEq)]
struct NoteShade {
    contact: Option<f32>,
    color: Option<f32>,
    /// Scales the vibrato depth.
    vibrato: f32,
}

impl Default for NoteShade {
    fn default() -> Self {
        Self { contact: None, color: None, vibrato: 1.0 }
    }
}

impl NoteShade {
    fn of(tech: &StringTechnique) -> Self {
        let (contact, color) = match tech.contact_zone {
            StringContactZone::Auto => (None, None),
            StringContactZone::Ordinario => (Some(0.50), None),
            StringContactZone::SulPonticello => (Some(0.92), None),
            StringContactZone::SulTasto => (Some(0.12), None),
            StringContactZone::Flautando => (Some(0.18), Some(0.15)),
        };
        let vibrato = match tech.vibrato_mode {
            StringVibratoMode::Auto => 1.0,
            StringVibratoMode::Senza => 0.0,
            StringVibratoMode::Molto => 1.6,
        };
        Self { contact, color, vibrato }
    }
}

impl State for NoteShade {
    const SIZE: usize = 12;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_f32(self.contact.unwrap_or(f32::NAN))?;
        w.write_f32(self.color.unwrap_or(f32::NAN))?;
        w.write_f32(self.vibrato)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        let (contact, color) = (r.read_f32()?, r.read_f32()?);
        self.contact = (!contact.is_nan()).then_some(contact);
        self.color = (!color.is_nan()).then_some(color);
        self.vibrato = r.read_f32()?;
        Ok(())
    }
}

fn encode_stored_tech(t: &StoredTech, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
    let flags = u32::from(t.present)
        | (t.string_idx.map_or(0xFFu32, u32::from) << 8)
        | (match t.tech.bow_dir {
            BowDirection::Auto => 0,
            BowDirection::Down => 1,
            BowDirection::Up => 2,
            BowDirection::Retake => 3,
        } << 16)
        | (match t.tech.contact_zone {
            StringContactZone::Auto => 0,
            StringContactZone::Ordinario => 1,
            StringContactZone::SulPonticello => 2,
            StringContactZone::SulTasto => 3,
            StringContactZone::Flautando => 4,
        } << 20)
        | (match t.tech.vibrato_mode {
            StringVibratoMode::Auto => 0,
            StringVibratoMode::Senza => 1,
            StringVibratoMode::Molto => 2,
        } << 24)
        | (match t.tech.mute {
            StringMuteState::Inherit => 0,
            StringMuteState::Off => 1,
            StringMuteState::On => 2,
        } << 28);
    let stroke_code = t.tech.stroke.map_or(u32::MAX, |s| encode_stroke(map_stroke(s)));
    let constraint_code = match t.tech.string_constraint {
        StringConstraint::Auto => 0u32,
        StringConstraint::Open => 1,
        StringConstraint::Stopped => 2,
        StringConstraint::Required(s) => 0x100 | u32::from(s),
        StringConstraint::Prefer(s) => 0x200 | u32::from(s),
    };
    let harm_code = match t.tech.harmonic {
        StringHarmonic::None => 0u32,
        StringHarmonic::Natural(n) => 0x100 | u32::from(n),
        StringHarmonic::Artificial(iv) => 0x200 | u32::from(iv),
    };
    w.write_u32(flags)?;
    w.write_u32(stroke_code)?;
    w.write_u32((constraint_code & 0xFFFF) | ((harm_code & 0xFFFF) << 16))?;
    w.write_u32(t.tech.bow_span_id)?;
    w.write_u32(u32::from(t.player))?;
    w.write_u64(t.frame)
}

fn decode_string_stroke(v: u32) -> Result<Option<StringStroke>, SnapshotError> {
    if v == u32::MAX {
        return Ok(None);
    }
    Ok(Some(match decode_stroke(v)? {
        Stroke::Legato => StringStroke::Legato,
        Stroke::Detache => StringStroke::Detache,
        Stroke::Martele => StringStroke::Martele,
        Stroke::Marcato => StringStroke::Marcato,
        Stroke::Staccato => StringStroke::Staccato,
        Stroke::Spiccato => StringStroke::Spiccato,
        Stroke::Sautille => StringStroke::Sautille,
        Stroke::Ricochet(n) => StringStroke::Ricochet(n),
        Stroke::Loure => StringStroke::Loure,
        Stroke::TremoloMeasured => StringStroke::TremoloMeasured,
        Stroke::TremoloUnmeasured => StringStroke::TremoloUnmeasured,
        Stroke::ColLegnoBattuto => StringStroke::ColLegnoBattuto,
        Stroke::ColLegnoTratto => StringStroke::ColLegnoTratto,
        Stroke::Pizzicato => StringStroke::Pizzicato,
        Stroke::SnapPizzicato => StringStroke::SnapPizzicato,
        Stroke::LeftHandPizzicato => StringStroke::LeftHandPizzicato,
    }))
}

fn decode_stored_tech(t: &mut StoredTech, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
    let flags = r.read_u32()?;
    let stroke_code = r.read_u32()?;
    let ch = r.read_u32()?;
    let bow_span_id = r.read_u32()?;
    let player = r.read_u32()? as u16;
    let frame = r.read_u64()?;
    let sidx = (flags >> 8) & 0xFF;
    let constraint_code = ch & 0xFFFF;
    let harm_code = (ch >> 16) & 0xFFFF;
    *t = StoredTech {
        present: (flags & 1) != 0,
        player,
        frame,
        string_idx: if sidx == 0xFF { None } else { Some(sidx as u8) },
        tech: StringTechnique {
            stroke: decode_string_stroke(stroke_code)?,
            bow_dir: match (flags >> 16) & 0xF {
                0 => BowDirection::Auto,
                1 => BowDirection::Down,
                2 => BowDirection::Up,
                3 => BowDirection::Retake,
                _ => return Err(SnapshotError::CorruptPayload),
            },
            contact_zone: match (flags >> 20) & 0xF {
                0 => StringContactZone::Auto,
                1 => StringContactZone::Ordinario,
                2 => StringContactZone::SulPonticello,
                3 => StringContactZone::SulTasto,
                4 => StringContactZone::Flautando,
                _ => return Err(SnapshotError::CorruptPayload),
            },
            string_constraint: match constraint_code & 0xFF00 {
                0 => match constraint_code {
                    0 => StringConstraint::Auto,
                    1 => StringConstraint::Open,
                    2 => StringConstraint::Stopped,
                    _ => return Err(SnapshotError::CorruptPayload),
                },
                0x100 => StringConstraint::Required((constraint_code & 0xFF) as u8),
                0x200 => StringConstraint::Prefer((constraint_code & 0xFF) as u8),
                _ => return Err(SnapshotError::CorruptPayload),
            },
            harmonic: match harm_code & 0xFF00 {
                0 => StringHarmonic::None,
                0x100 => StringHarmonic::Natural((harm_code & 0xFF) as u8),
                0x200 => StringHarmonic::Artificial((harm_code & 0xFF) as u8),
                _ => return Err(SnapshotError::CorruptPayload),
            },
            vibrato_mode: match (flags >> 24) & 0xF {
                0 => StringVibratoMode::Auto,
                1 => StringVibratoMode::Senza,
                2 => StringVibratoMode::Molto,
                _ => return Err(SnapshotError::CorruptPayload),
            },
            mute: match (flags >> 28) & 0xF {
                0 => StringMuteState::Inherit,
                1 => StringMuteState::Off,
                2 => StringMuteState::On,
                _ => return Err(SnapshotError::CorruptPayload),
            },
            bow_span_id,
        },
    };
    Ok(())
}

impl State for StoredTech {
    const SIZE: usize = 28;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        encode_stored_tech(self, w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        decode_stored_tech(self, r)
    }
}

fn params_from_slice(vals: &[f32]) -> StringParamValues {
    if vals.len() < p::COUNT {
        return StringParamValues::default();
    }
    StringParamValues {
        family: (vals[p::FAMILY].round() as i32).clamp(0, 3) as u8,
        body_variant: (vals[p::BODY_VARIANT].round() as i32).clamp(0, 7) as u8,
        tier: (vals[p::TIER].round() as i32).clamp(0, 2) as u8,
        players: (vals[p::PLAYERS].round() as i32).clamp(1, MAX_PLAYERS as i32) as u8,
        seed: vals[p::SEED].round().max(0.0) as u64,
        mute_grams: vals[p::MUTE_GRAMS].clamp(0.0, 15.0),
        rosin: vals[p::ROSIN].clamp(0.0, 2.0),
        reflex_assist: vals[p::REFLEX_ASSIST].clamp(0.0, 1.0),
        ensemble_spread: vals[p::ENSEMBLE_SPREAD].clamp(0.0, 1.0),
        ensemble_detune: vals[p::ENSEMBLE_DETUNE].clamp(0.0, 30.0),
        ensemble_timing_ms: vals[p::ENSEMBLE_TIMING_MS].clamp(0.0, 50.0),
        gain_db: vals[p::GAIN_DB],
    }
}

/// Top-level `synth.string_instrument` DSP adapter wrapped by [`Engine`].
pub struct StringInstrumentUnitAdapter {
    unit: StringInstrumentUnit,
    initial_unit_params: StringParamValues,
    initial_param_slice: [f32; p::COUNT],
    sample_rate: u32,
    voices: [VoiceState; MAX_VOICES],
    pending_notes: [Option<PendingNote>; MAX_VOICES],
    pending_lanes: [PendingSlotLanes; MAX_VOICES],
    latched_stroke: Stroke,
    pending_ks_stroke: Option<Stroke>,
    pending_ks_frame: u64,
    /// Techniques that have arrived and not met their notes, oldest first
    /// and with no gaps.
    pending_tech: [StoredTech; TECH_QUEUE],
    note_shade: [NoteShade; MAX_PLAYERS],
    active_bow_span: [u32; MAX_PLAYERS],
    cc_mod: f32,
    cc_expr: f32,
    cc_bright: f32,
    pitch_bend: f32,
    last_params: [f32; p::COUNT],
    params_initialized: bool,
    onset_counter: u64,
    current_frame: u64,
    voice_gain_l: f32,
    voice_gain_r: f32,
    span_scratch: [[f32; 64]; 2],
}

pub type StringInstrumentKernel = Engine<StringInstrumentUnitAdapter>;

impl StringInstrumentKernel {
    pub fn new(id: NodeId, sample_rate: u32) -> Self {
        let defaults = crate::registry::catalogue_defaults(p::TYPE_ID);
        let unit = StringInstrumentUnitAdapter::new(&defaults, sample_rate);
        Self::build(id, sample_rate, unit, defaults)
    }

    /// The kernel the registry builds for a device with these catalogue
    /// values, one for each parameter in catalogue order.
    pub fn with_params(id: NodeId, sample_rate: u32, values: &[f32]) -> Self {
        let mut kernel = Self::new(id, sample_rate);
        for (idx, &value) in values.iter().enumerate() {
            kernel.configure(muz_types::ParamIdx(idx as u16), value);
        }
        kernel.sync_initial_params(values);
        kernel
    }

    pub(crate) fn sync_initial_params(&mut self, values: &[f32]) {
        self.unit.reconfigure_initial(values);
    }

    /// The section the kernel plays, for meters and for tests: what is set
    /// on it by hand lasts until the kernel is reset.
    pub fn section(&mut self) -> &mut StringInstrumentUnit {
        &mut self.unit.unit
    }
}

impl StringInstrumentUnitAdapter {
    fn new(defaults: &[f32], sample_rate: u32) -> Self {
        let unit_params = params_from_slice(defaults);
        let mut initial_slice = [0.0f32; p::COUNT];
        for (dst, &src) in initial_slice.iter_mut().zip(defaults) {
            *dst = src;
        }
        let unit = StringInstrumentUnit::new(unit_params, sample_rate);
        let mut adapter = Self {
            unit,
            initial_unit_params: unit_params,
            initial_param_slice: initial_slice,
            sample_rate,
            voices: [VoiceState::default(); MAX_VOICES],
            pending_notes: [None; MAX_VOICES],
            pending_lanes: [PendingSlotLanes::default(); MAX_VOICES],
            latched_stroke: Stroke::Legato,
            pending_ks_stroke: None,
            pending_ks_frame: 0,
            pending_tech: [StoredTech::default(); TECH_QUEUE],
            note_shade: [NoteShade::default(); MAX_PLAYERS],
            active_bow_span: [0; MAX_PLAYERS],
            cc_mod: -1.0,
            cc_expr: 1.0,
            cc_bright: -1.0,
            pitch_bend: 0.0,
            last_params: initial_slice,
            params_initialized: false,
            onset_counter: 0,
            current_frame: 0,
            voice_gain_l: 1.0,
            voice_gain_r: 1.0,
            span_scratch: [[0.0; 64]; 2],
        };
        adapter.apply_params_to_unit(&initial_slice, true);
        adapter
    }

    fn reconfigure_initial(&mut self, values: &[f32]) {
        if values.len() < p::COUNT {
            return;
        }
        for (dst, &src) in self.initial_param_slice.iter_mut().zip(values) {
            *dst = src;
        }
        let next = params_from_slice(values);
        let rebuild = !self.initial_unit_params.same_unit(&next);
        self.initial_unit_params = next;
        if rebuild {
            self.unit = StringInstrumentUnit::new(next, self.sample_rate);
        } else {
            self.unit.set_params(next);
        }
        self.apply_params_to_unit(&self.initial_param_slice.clone(), true);
    }

    fn apply_params_to_unit(&mut self, params: &[f32], force: bool) {
        if params.len() < p::COUNT {
            return;
        }
        let dyn_changed = force
            || params[p::MUTE_GRAMS] != self.last_params[p::MUTE_GRAMS]
            || params[p::ROSIN] != self.last_params[p::ROSIN]
            || params[p::REFLEX_ASSIST] != self.last_params[p::REFLEX_ASSIST]
            || params[p::ENSEMBLE_SPREAD] != self.last_params[p::ENSEMBLE_SPREAD]
            || params[p::ENSEMBLE_DETUNE] != self.last_params[p::ENSEMBLE_DETUNE]
            || params[p::ENSEMBLE_TIMING_MS] != self.last_params[p::ENSEMBLE_TIMING_MS]
            || params[p::GAIN_DB] != self.last_params[p::GAIN_DB];
        if dyn_changed {
            let sp = params_from_slice(params);
            self.unit.set_params(sp);
        }
        if force || params[p::DYNAMIC] != self.last_params[p::DYNAMIC] {
            let v = f64::from(params[p::DYNAMIC].clamp(0.0, 1.0));
            self.unit.set_all_player_lanes(PlayerLane::Dynamic, v, 0);
        }
        if force || params[p::COLOR] != self.last_params[p::COLOR] {
            let v = f64::from(params[p::COLOR].clamp(0.0, 1.0));
            self.unit.set_all_player_lanes(PlayerLane::Color, v, 0);
        }
        if force || params[p::CONTACT] != self.last_params[p::CONTACT] {
            let v = f64::from(params[p::CONTACT].clamp(0.0, 1.0));
            self.unit.set_all_player_lanes(PlayerLane::Contact, v, 0);
        }
        if force || params[p::VIBRATO_DEPTH] != self.last_params[p::VIBRATO_DEPTH] {
            let v = f64::from(params[p::VIBRATO_DEPTH].clamp(0.0, 60.0));
            self.unit.set_all_string_lanes(StringLane::VibratoDepth, v, 0);
        }
        if force || params[p::VIBRATO_RATE] != self.last_params[p::VIBRATO_RATE] {
            let v = f64::from(params[p::VIBRATO_RATE].clamp(2.0, 9.0));
            self.unit.set_all_string_lanes(StringLane::VibratoRate, v, 0);
        }
        for (dst, &src) in self.last_params.iter_mut().zip(params) {
            *dst = src;
        }
        self.params_initialized = true;
    }

    fn find_or_alloc_pending_lanes(&mut self, voice_slot: u16) -> Option<&mut PendingSlotLanes> {
        if let Some(pos) = self
            .pending_lanes
            .iter()
            .position(|p| p.occupied && p.voice_slot == voice_slot)
        {
            return Some(&mut self.pending_lanes[pos]);
        }
        let pos = self.pending_lanes.iter().position(|p| !p.occupied)?;
        self.pending_lanes[pos] = PendingSlotLanes {
            occupied: true,
            voice_slot,
            lanes: default_lanes(),
        };
        Some(&mut self.pending_lanes[pos])
    }

    fn take_pending_lanes(&mut self, voice_slot: u16) -> Option<[ExprLane; LANE_COUNT]> {
        let pos = self
            .pending_lanes
            .iter()
            .position(|p| p.occupied && p.voice_slot == voice_slot)?;
        let lanes = self.pending_lanes[pos].lanes;
        self.pending_lanes[pos].occupied = false;
        Some(lanes)
    }

    fn active_voice_index_for_slot(&self, voice_slot: u16) -> Option<usize> {
        self.voices
            .iter()
            .position(|v| v.active && v.voice_slot == voice_slot)
    }

    fn alloc_voice_index(&self, voice_slot: u16) -> usize {
        if let Some(i) = self.active_voice_index_for_slot(voice_slot) {
            return i;
        }
        if let Some(i) = self.voices.iter().position(|v| !v.active) {
            return i;
        }
        // Steal oldest active voice.
        self.voices
            .iter()
            .enumerate()
            .min_by_key(|(_, v)| v.onset_order)
            .map_or(0, |(i, _)| i)
    }

    fn update_output_gain_and_pan(&mut self) {
        // Compute composite linear gain & pan from the most recently struck active voice
        // (or unity when no active voices have volume/level/pan overrides).
        let mut best: Option<&VoiceState> = None;
        for v in &self.voices {
            if v.active && best.is_none_or(|b| v.onset_order > b.onset_order) {
                best = Some(v);
            }
        }
        if let Some(v) = best {
            let vol = v.lanes[LANE_VOLUME].value.max(0.0);
            let lvl = v.lanes[LANE_LEVEL].value.max(0.0);
            let pan = v.lanes[LANE_PAN].value;
            let [pl, pr] = pan_gains(pan);
            self.voice_gain_l = vol * lvl * pl;
            self.voice_gain_r = vol * lvl * pr;
        } else {
            self.voice_gain_l = 1.0;
            self.voice_gain_r = 1.0;
        }
    }

    /// How hard a voice is played, against the dynamic its players are set to.
    fn dynamic_scale(&self, voice: &VoiceState) -> f64 {
        let vel_scale = (f64::from(voice.velocity) / 0.8).clamp(0.15, 1.35);
        let expr = f64::from(voice.lanes[LANE_EXPRESSION].value.max(0.0));
        let cc_scale = f64::from(self.cc_expr.clamp(0.0, 1.5))
            * if self.cc_mod >= 0.0 {
                0.3 + 0.9 * f64::from(self.cc_mod.clamp(0.0, 1.0))
            } else {
                1.0
            };
        vel_scale * expr * cc_scale
    }

    /// Shades the lanes of a voice's players with what the voice and its
    /// technique ask for. `dynamic_ramp_frames` is `Some(0)` for fresh attacks
    /// (snap immediately), `Some(n)` for slurs/tied rebows (smooth 35 ms ramp),
    /// or `None` for continuous lane updates (preserve any in-flight ramp).
    fn apply_voice_lanes_to_players(&mut self, voice_idx: usize, dynamic_ramp_frames: Option<u32>) {
        let v = self.voices[voice_idx];
        if !v.active || v.stroke == Stroke::LeftHandPizzicato {
            return;
        }
        let lane = |l: usize| v.lanes[l].set.then(|| f64::from(v.lanes[l].value));
        let dynamic = self.dynamic_scale(&v);
        let color = lane(LANE_PRESSURE).map(|c| c.clamp(0.0, 1.0));
        let contact = lane(LANE_BRIGHTNESS)
            .or((self.cc_bright >= 0.0).then(|| f64::from(self.cc_bright)))
            .map(|c| c.clamp(0.0, 1.0));
        let vibrato_depth = lane(LANE_VIBRATO).map(|d| d.clamp(0.0, 2.0) * 60.0);
        for player in 0..self.unit.players() {
            if (v.player_mask & (1u16 << player)) != 0 {
                let note = self.note_shade[player];
                let shading = Shading {
                    dynamic,
                    color: note.color.map(f64::from).or(color),
                    contact: note.contact.map(f64::from).or(contact),
                    vibrato_depth,
                    vibrato: f64::from(note.vibrato),
                };
                match dynamic_ramp_frames {
                    Some(frames) => self.unit.shade_over(player, shading, frames),
                    None => self.unit.shade_continue(player, shading),
                }
            }
        }
        self.update_output_gain_and_pan();
    }

    /// Where the players of a voice stop their strings: at once to where the
    /// tuning lane is, and from there along with it if it is on its way.
    fn retune_voice(&mut self, voice_idx: usize) {
        let v = self.voices[voice_idx];
        if !v.active || v.stroke == Stroke::LeftHandPizzicato {
            return;
        }
        let tuned = v.pitch_midi + f64::from(v.lanes[LANE_TUNING].value) + f64::from(self.pitch_bend);
        for player in 0..self.unit.players() {
            if (v.player_mask & (1u16 << player)) != 0 {
                self.unit.retune_player(player, tuned);
            }
        }
        self.glide_voice_tuning(voice_idx);
    }

    /// Sends the stopping fingers of a voice after a tuning lane that is on
    /// its way: one slide to where the lane ends, as long as the lane takes.
    fn glide_voice_tuning(&mut self, voice_idx: usize) {
        let v = self.voices[voice_idx];
        let lane = v.lanes[LANE_TUNING];
        if !v.active || v.stroke == Stroke::LeftHandPizzicato || lane.remaining == 0 {
            return;
        }
        let midi = v.pitch_midi + f64::from(lane.target) + f64::from(self.pitch_bend);
        for player in 0..self.unit.players() {
            if (v.player_mask & (1u16 << player)) != 0 {
                self.unit.dispatch_to(player, StringEvent::Retune { midi, glide_frames: lane.remaining });
            }
        }
    }

    /// The players a lane ramp addressed to `player` is for: `u16::MAX` is
    /// every one of them.
    fn players_for(&self, player: u16) -> std::ops::Range<usize> {
        let players = self.unit.players();
        if player == u16::MAX {
            0..players
        } else {
            let player = usize::from(player);
            player.min(players)..(player + 1).min(players)
        }
    }

    fn push_tech(&mut self, stored: StoredTech) {
        if let Some(slot) = self.pending_tech.iter_mut().find(|t| !t.present) {
            *slot = stored;
        } else {
            // The oldest has waited longest for a note that never came.
            self.pending_tech.rotate_left(1);
            self.pending_tech[TECH_QUEUE - 1] = stored;
        }
    }

    fn remove_tech(&mut self, index: usize) -> StoredTech {
        let taken = self.pending_tech[index];
        self.pending_tech[index..].rotate_left(1);
        self.pending_tech[TECH_QUEUE - 1] = StoredTech::default();
        taken
    }

    /// The oldest technique waiting for a note of `player` alone.
    fn take_player_tech(&mut self, player: usize) -> Option<StoredTech> {
        let index = self
            .pending_tech
            .iter()
            .position(|t| t.present && usize::from(t.player) == player)?;
        Some(self.remove_tech(index))
    }

    /// Pairs the techniques sent to no player in particular with the
    /// `notes` notes of this frame: the first technique sent is the first
    /// note's, the second the second's. Techniques left over from earlier
    /// frames give way to this frame's; with none from this frame the newest
    /// of them is the first note's. Notes beyond the techniques are played
    /// the way of the last one, on whatever string suits them.
    fn take_shared_techs(&mut self, notes: usize) -> [Option<StoredTech>; MAX_VOICES] {
        let mut out = [None; MAX_VOICES];
        let now = self.current_frame;
        let shared = |t: &StoredTech| t.present && t.player == u16::MAX;
        let fresh = self.pending_tech.iter().any(|t| shared(t) && t.frame == now);
        let mut given = 0;
        let mut index = 0;
        while index < TECH_QUEUE && self.pending_tech[index].present {
            if !shared(&self.pending_tech[index]) {
                index += 1;
                continue;
            }
            let tech = self.remove_tech(index);
            if !fresh {
                out[0] = Some(tech);
                given = 1;
            } else if tech.frame == now && given < notes.min(MAX_VOICES) {
                out[given] = Some(tech);
                given += 1;
            }
        }
        if given > 0
            && let Some(mut last) = out[given - 1]
        {
            last.string_idx = None;
            last.tech.string_constraint = StringConstraint::Auto;
            for slot in &mut out[given..notes.min(MAX_VOICES)] {
                *slot = Some(last);
            }
        }
        out
    }

    /// The stroke of a note that `lead` was sent ahead of.
    fn stroke_for(&self, lead: Option<StoredTech>, keyswitch: Option<Stroke>) -> Stroke {
        lead.and_then(|t| t.tech.stroke)
            .map_or(keyswitch.unwrap_or(self.latched_stroke), map_stroke)
    }

    /// Hands a player everything a technique says about the note to come,
    /// short of the stroke itself.
    fn prepare_player(&mut self, player: usize, tuned: f64, stored: StoredTech) {
        let tech = stored.tech;
        self.note_shade[player] = NoteShade::of(&tech);
        let string = self.resolve_string_for_constraint(player, tuned, tech.string_constraint, stored.string_idx);
        self.unit.dispatch_to(player, StringEvent::StringConstraint(string));
        let harmonic = match tech.harmonic {
            StringHarmonic::None => Harmonic::None,
            StringHarmonic::Natural(n) => Harmonic::Natural(n),
            StringHarmonic::Artificial(_) => Harmonic::Artificial,
        };
        self.unit.dispatch_to(player, StringEvent::Harmonic(harmonic));
        let mute = match tech.mute {
            StringMuteState::Inherit => Mute::Inherit,
            StringMuteState::Off => Mute::Off,
            StringMuteState::On => Mute::On,
        };
        self.unit.dispatch_to(player, StringEvent::Mute(mute));
    }

    /// A finger of `player`'s stopping hand plucks a note beside whatever
    /// the bow is playing.
    fn pluck_beside(&mut self, player: usize, tuned: f64, stored: Option<StoredTech>, dynamic: f64) {
        let string = stored.and_then(|st| {
            self.resolve_string_for_constraint(player, tuned, st.tech.string_constraint, st.string_idx)
        });
        // The mute is the instrument's, whichever note asks for it.
        match stored.map(|st| st.tech.mute) {
            Some(StringMuteState::On) => self.unit.dispatch_to(player, StringEvent::Mute(Mute::On)),
            Some(StringMuteState::Off) => self.unit.dispatch_to(player, StringEvent::Mute(Mute::Off)),
            Some(StringMuteState::Inherit) | None => {}
        }
        self.unit
            .dispatch_to(player, StringEvent::LeftHandPluck { midi: tuned, string, dynamic });
    }

    fn resolve_string_for_constraint(
        &mut self,
        player: usize,
        midi: f64,
        constraint: StringConstraint,
        explicit_string: Option<u8>,
    ) -> Option<u8> {
        let instr = self.unit.player(player);
        let n_strings = instr.string_count();
        match constraint {
            StringConstraint::Required(s) | StringConstraint::Prefer(s) => {
                Some(s.min(n_strings.saturating_sub(1) as u8))
            }
            StringConstraint::Open => {
                let hz = 440.0 * 2f64.powf((midi - 69.0) / 12.0);
                let cal = instr.calibration();
                for (i, spec) in cal.strings.iter().enumerate() {
                    if (hz / spec.f0_hz - 1.0).abs() < 0.015 {
                        return Some(i as u8);
                    }
                }
                explicit_string
            }
            StringConstraint::Stopped => {
                let hz = 440.0 * 2f64.powf((midi - 69.0) / 12.0);
                let cal = instr.calibration();
                let (default_s, _) = instr.fingering(midi, explicit_string.map(usize::from));
                if (hz / cal.strings[default_s].f0_hz - 1.0).abs() < 0.015 && default_s > 0 {
                    Some((default_s - 1) as u8)
                } else {
                    explicit_string.or(Some(default_s as u8))
                }
            }
            StringConstraint::Auto => explicit_string,
        }
    }

    fn flush_pending(&mut self, params: &[f32]) {
        let count = self.pending_notes.iter().flatten().count();
        // If a keyswitch arrived on an earlier frame with no NoteOn, latch it now.
        if count == 0 {
            if let Some(stroke) = self.pending_ks_stroke
                && self.current_frame > self.pending_ks_frame
            {
                self.latched_stroke = stroke;
                self.pending_ks_stroke = None;
            }
            return;
        }

        // Pull pending notes out so we can borrow `&mut self` freely.
        let notes = self.pending_notes;
        self.pending_notes = [None; MAX_VOICES];
        let ks_for_frame = self.pending_ks_stroke.take();

        // Each note takes the technique that was sent in its place in line,
        // glides and new notes alike.
        let shared = self.take_shared_techs(count);
        let own = self.pending_tech[0].present.then_some(self.pending_tech[0]);
        let mut plan = [(None::<StoredTech>, false); MAX_VOICES];
        let mut bowed_ons = 0usize;
        for (order, (i, n)) in notes.iter().enumerate().filter_map(|(i, n)| Some((i, (*n)?))).enumerate() {
            let tech = shared[order];
            let plucked = self.stroke_for(tech.or(own), ks_for_frame) == Stroke::LeftHandPizzicato;
            plan[i] = (tech, plucked);
            if !n.is_glide && !plucked {
                bowed_ons += 1;
            }
        }

        // First process NoteGlides (slurs/portamento on existing voices).
        for (i, n) in notes.iter().enumerate() {
            if let Some(n) = n
                && n.is_glide
            {
                self.glide_note(params, *n, plan[i].0, ks_for_frame, plan[i].1);
            }
        }

        // Now process all NoteOns at this sample offset (with divisi when
        // players > 1). A note plucked by the stopping hand takes no player
        // from the bowed ones.
        let mut ord = 0;
        for (i, n) in notes.iter().enumerate() {
            if let Some(n) = n
                && !n.is_glide
            {
                let (tech, plucked) = plan[i];
                if plucked {
                    self.start_note_on(*n, tech, ks_for_frame, true, 0, 1);
                } else {
                    self.start_note_on(*n, tech, ks_for_frame, false, ord, bowed_ons);
                    ord += 1;
                }
            }
        }
        self.update_output_gain_and_pan();
    }

    /// Carries a sounding voice on to another note: the fingers move, the
    /// bow crosses to the string the note is asked on, and turns where the
    /// technique of the note begins a new bow.
    fn glide_note(
        &mut self,
        params: &[f32],
        n: PendingNote,
        shared: Option<StoredTech>,
        ks_for_frame: Option<Stroke>,
        plucked: bool,
    ) {
        let v_idx = self.alloc_voice_index(n.voice_slot);
        let existing = self.voices[v_idx];
        let sounding = existing.active
            && existing.voice_slot == n.voice_slot
            && existing.player_mask != 0
            && existing.stroke != Stroke::LeftHandPizzicato;
        if !sounding || plucked {
            // Nothing bowed to glide from, or nothing bowed to glide to.
            return self.start_note_on(n, shared, ks_for_frame, plucked, 0, 1);
        }
        let pending_l = self.take_pending_lanes(n.voice_slot);
        let v = &mut self.voices[v_idx];
        v.pitch_midi = n.pitch_midi;
        v.velocity = n.velocity;
        if let Some(pl) = pending_l {
            for (dst, src) in v.lanes.iter_mut().zip(pl) {
                if src.set {
                    *dst = src;
                }
            }
        }
        let glide_frames = if n.glide_frames > 0 {
            n.glide_frames
        } else {
            let ms = params[p::GLIDE_MS].clamp(0.0, 500.0);
            if ms > 0.0 {
                (f64::from(ms) * 1e-3 * f64::from(self.sample_rate)).round() as u32
            } else {
                0
            }
        };
        let tuned = n.pitch_midi
            + f64::from(self.voices[v_idx].lanes[LANE_TUNING].value)
            + f64::from(self.pitch_bend);
        let mask = existing.player_mask;
        for player in 0..self.unit.players() {
            if (mask & (1u16 << player)) == 0 {
                continue;
            }
            let Some(stored) = self.take_player_tech(player).or(shared) else {
                // Nobody said how: the same bow goes on, on whatever string
                // reaches the note.
                self.unit.dispatch_to(player, StringEvent::StringConstraint(None));
                self.unit
                    .dispatch_to(player, StringEvent::SlurTo { midi: tuned, glide_frames });
                continue;
            };
            let tech = stored.tech;
            let stroke = tech.stroke.map(map_stroke);
            // A stroke that is struck, thrown or plucked cannot be slurred
            // into, nor can a bow that is taken off the string and back.
            let again = tech.bow_dir == BowDirection::Retake
                || stroke.is_some_and(|s| !matches!(s, Stroke::Legato | Stroke::Loure | Stroke::Detache));
            let new_bow = tech.bow_span_id != 0 && tech.bow_span_id != self.active_bow_span[player];
            self.active_bow_span[player] = tech.bow_span_id;
            self.voices[v_idx].bow_span_id = tech.bow_span_id;
            if let Some(stroke) = stroke {
                self.voices[v_idx].stroke = stroke;
            }
            if tech.bow_dir == BowDirection::Retake {
                self.unit.dispatch_to(player, StringEvent::NoteOff);
            }
            self.prepare_player(player, tuned, stored);
            let direction = match tech.bow_dir {
                BowDirection::Down | BowDirection::Retake => Some(BowDir::Down),
                BowDirection::Up => Some(BowDir::Up),
                BowDirection::Auto => None,
            };
            if again {
                if let Some(direction) = direction {
                    self.unit.dispatch_to(player, StringEvent::BowDir(direction));
                }
                let stroke = self.voices[v_idx].stroke;
                self.unit
                    .dispatch_to(player, StringEvent::NoteOn { midi: tuned, stroke });
                continue;
            }
            if new_bow {
                // A new bow is a turn of the bow, whichever way it was going.
                self.unit.dispatch_to(player, StringEvent::Rebow);
            } else if let Some(direction) = direction {
                self.unit.dispatch_to(player, StringEvent::TurnTo(direction));
            }
            self.unit
                .dispatch_to(player, StringEvent::SlurTo { midi: tuned, glide_frames });
        }
        let ramp = (GLIDE_DYNAMIC_RAMP_S * f64::from(self.sample_rate)).round() as u32;
        self.apply_voice_lanes_to_players(v_idx, Some(ramp));
        self.glide_voice_tuning(v_idx);
    }

    fn start_note_on(
        &mut self,
        n: PendingNote,
        shared: Option<StoredTech>,
        ks_for_frame: Option<Stroke>,
        plucked: bool,
        simultaneous_ord: usize,
        simultaneous_count: usize,
    ) {
        let players = self.unit.players();
        let v_idx = self.alloc_voice_index(n.voice_slot);
        // Any lanes staged specifically for this voice_slot on this frame belong to this note;
        // lanes from any previous note on the same slot do NOT carry over.
        let lanes = self.take_pending_lanes(n.voice_slot).unwrap_or_else(default_lanes);
        let bowed = |v: &VoiceState| v.active && v.player_mask != 0 && v.stroke != Stroke::LeftHandPizzicato;

        // Assign player bitmask:
        // - a note plucked by the stopping hand: every player plucks it, and
        //   goes on bowing whatever they were bowing.
        // - `players == 1`: always player 0 (mask = 1).
        // - `players > 1`: if multiple simultaneous notes arrive together, split players
        //   round-robin (`p % simultaneous_count == simultaneous_ord`); if a 2nd note arrives
        //   while another voice is already active, split off half of the held players so both
        //   pitches sound simultaneously (divisi!).
        let player_mask: u16 = if plucked {
            (1u32 << players).saturating_sub(1) as u16
        } else if players == 1 {
            1
        } else if simultaneous_count > 1 {
            let mut m = 0u16;
            for p_idx in 0..players {
                if p_idx % simultaneous_count == simultaneous_ord {
                    m |= 1u16 << p_idx;
                }
            }
            if m == 0 { 1u16 << (simultaneous_ord % players) } else { m }
        } else {
            // Check if any other voice is currently bowed.
            let mut active_others = 0usize;
            for (idx, v) in self.voices.iter().enumerate() {
                if idx != v_idx && bowed(v) {
                    active_others += 1;
                }
            }
            if active_others == 0 {
                (1u32 << players).saturating_sub(1) as u16
            } else {
                // Take players matching this new voice's divisi slice from existing voices.
                let slice = active_others % players;
                let mut m = 0u16;
                for p_idx in 0..players {
                    if p_idx % (active_others + 1) == slice {
                        m |= 1u16 << p_idx;
                    }
                }
                if m == 0 {
                    m = 1u16 << slice;
                }
                for (idx, v) in self.voices.iter_mut().enumerate() {
                    if idx != v_idx && bowed(v) {
                        v.player_mask &= !m;
                    }
                }
                m
            }
        };

        self.onset_counter += 1;
        let base_stroke = if plucked {
            Stroke::LeftHandPizzicato
        } else {
            ks_for_frame.unwrap_or(self.latched_stroke)
        };
        self.voices[v_idx] = VoiceState {
            active: true,
            voice_slot: n.voice_slot,
            pitch_midi: n.pitch_midi,
            velocity: n.velocity,
            player_mask,
            stroke: base_stroke,
            bow_span_id: 0,
            onset_order: self.onset_counter,
            lanes,
        };

        let tuned = n.pitch_midi
            + f64::from(lanes[LANE_TUNING].value)
            + f64::from(self.pitch_bend);

        let mut all_same_span = true;
        // Dispatch to each assigned player, incorporating any pending StringTechniqueSet.
        let seed_base = onset_seed(n.pitch_midi, n.frame);
        for player in 0..players {
            if (player_mask & (1u16 << player)) == 0 {
                continue;
            }
            let stored = self.take_player_tech(player).or(shared);
            if plucked {
                let dynamic = self.dynamic_scale(&self.voices[v_idx]);
                self.pluck_beside(player, tuned, stored, dynamic);
                continue;
            }

            let mut stroke = base_stroke;
            let mut bow_span_id = 0u32;
            let mut retake = false;
            if let Some(st) = stored {
                let tech = st.tech;
                if let Some(s) = tech.stroke {
                    stroke = map_stroke(s);
                }
                bow_span_id = tech.bow_span_id;
                match tech.bow_dir {
                    BowDirection::Down => {
                        self.unit.dispatch_to(player, StringEvent::BowDir(BowDir::Down));
                    }
                    BowDirection::Up => {
                        self.unit.dispatch_to(player, StringEvent::BowDir(BowDir::Up));
                    }
                    BowDirection::Retake => {
                        retake = true;
                        self.unit.dispatch_to(player, StringEvent::NoteOff);
                        self.unit.dispatch_to(player, StringEvent::BowDir(BowDir::Down));
                    }
                    BowDirection::Auto => {}
                }
                self.prepare_player(player, tuned, st);
            } else {
                // Reset transient per-note string constraint, harmonic and shading.
                self.note_shade[player] = NoteShade::default();
                self.unit.dispatch_to(player, StringEvent::StringConstraint(None));
                self.unit.dispatch_to(player, StringEvent::Harmonic(Harmonic::None));
            }

            // Mix onset-frame seed (independent of tone_id, varies with onset frame & player).
            let p_seed = seed_base ^ (u64::from(player as u16).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            self.unit.reseed_player(player, p_seed);

            let same_span = !retake
                && bow_span_id != 0
                && bow_span_id == self.active_bow_span[player]
                && matches!(stroke, Stroke::Legato | Stroke::Loure);
            if !same_span {
                all_same_span = false;
            }
            self.active_bow_span[player] = bow_span_id;
            self.voices[v_idx].stroke = stroke;
            self.voices[v_idx].bow_span_id = bow_span_id;

            if same_span {
                self.unit.dispatch_to(
                    player,
                    StringEvent::SlurTo {
                        midi: tuned,
                        glide_frames: 0,
                    },
                );
            } else {
                self.unit
                    .dispatch_to(player, StringEvent::NoteOn { midi: tuned, stroke });
            }
        }

        // The lanes of the voice shade its players' own, in place before any
        // of them acts on the note. Fresh attacks snap immediately; slurred
        // same-span continuations ramp smoothly over 35 ms.
        let dyn_ramp = if all_same_span && !plucked {
            (GLIDE_DYNAMIC_RAMP_S * f64::from(self.sample_rate)).round() as u32
        } else {
            0
        };
        self.apply_voice_lanes_to_players(v_idx, Some(dyn_ramp));
        // A tuning lane already on its way takes the fingers along.
        self.glide_voice_tuning(v_idx);
    }

    fn advance_voice_ramps(&mut self) {
        let mut any_changed = false;
        let mut expr_changed = [false; MAX_VOICES];
        for (idx, v) in self.voices.iter_mut().enumerate() {
            if !v.active {
                continue;
            }
            for (l_idx, lane) in v.lanes.iter_mut().enumerate() {
                if lane.advance() {
                    any_changed = true;
                    // A tuning lane on its way needs nothing here: the
                    // fingers were sent after it when it set out.
                    if matches!(
                        l_idx,
                        LANE_EXPRESSION | LANE_VIBRATO | LANE_BRIGHTNESS | LANE_PRESSURE
                    ) {
                        expr_changed[idx] = true;
                    }
                }
            }
        }
        if !any_changed {
            return;
        }
        for (idx, changed) in expr_changed.into_iter().enumerate() {
            if changed {
                self.apply_voice_lanes_to_players(idx, None);
            }
        }
        self.update_output_gain_and_pan();
    }

    fn has_pending_work(&self) -> bool {
        self.pending_notes.iter().any(Option::is_some)
            || self.pending_ks_stroke.is_some()
            || self.voices.iter().any(VoiceState::has_active_ramp)
    }
}

impl State for StringInstrumentUnitAdapter {
    const SIZE: usize = 0;

    fn bytes(&self) -> usize {
        self.unit.bytes()
            + self.voices.bytes()
            + self.pending_notes.bytes()
            + self.pending_lanes.bytes()
            + 4 * 2 // latched_stroke, pending_ks_stroke
            + 8 // pending_ks_frame
            + self.pending_tech.bytes()
            + self.note_shade.bytes()
            + self.active_bow_span.bytes()
            + 4 * 4 // cc_mod, cc_expr, cc_bright, pitch_bend
            + self.last_params.bytes()
            + 4 // params_initialized
            + 8 * 2 // onset_counter, current_frame
            + 4 * 2 // voice_gain_l, voice_gain_r
    }

    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        self.unit.encode(w)?;
        self.voices.encode(w)?;
        self.pending_notes.encode(w)?;
        self.pending_lanes.encode(w)?;
        w.write_u32(encode_stroke(self.latched_stroke))?;
        w.write_u32(self.pending_ks_stroke.map_or(u32::MAX, encode_stroke))?;
        w.write_u64(self.pending_ks_frame)?;
        self.pending_tech.encode(w)?;
        self.note_shade.encode(w)?;
        self.active_bow_span.encode(w)?;
        w.write_f32(self.cc_mod)?;
        w.write_f32(self.cc_expr)?;
        w.write_f32(self.cc_bright)?;
        w.write_f32(self.pitch_bend)?;
        self.last_params.encode(w)?;
        w.write_u32(u32::from(self.params_initialized))?;
        w.write_u64(self.onset_counter)?;
        w.write_u64(self.current_frame)?;
        w.write_f32(self.voice_gain_l)?;
        w.write_f32(self.voice_gain_r)
    }

    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.unit.decode(r)?;
        self.voices.decode(r)?;
        self.pending_notes.decode(r)?;
        self.pending_lanes.decode(r)?;
        self.latched_stroke = decode_stroke(r.read_u32()?)?;
        let ks_code = r.read_u32()?;
        self.pending_ks_stroke = if ks_code == u32::MAX {
            None
        } else {
            Some(decode_stroke(ks_code)?)
        };
        self.pending_ks_frame = r.read_u64()?;
        self.pending_tech.decode(r)?;
        self.note_shade.decode(r)?;
        self.active_bow_span.decode(r)?;
        self.cc_mod = r.read_f32()?;
        self.cc_expr = r.read_f32()?;
        self.cc_bright = r.read_f32()?;
        self.pitch_bend = r.read_f32()?;
        self.last_params.decode(r)?;
        self.params_initialized = r.read_u32()? != 0;
        self.onset_counter = r.read_u64()?;
        self.current_frame = r.read_u64()?;
        self.voice_gain_l = r.read_f32()?;
        self.voice_gain_r = r.read_f32()?;
        Ok(())
    }
}

impl Unit for StringInstrumentUnitAdapter {
    const MAGIC: u32 = KERNEL_MAGIC;

    fn reset(&mut self, rate: u32) {
        if rate != self.sample_rate {
            self.sample_rate = rate;
            self.unit = StringInstrumentUnit::new(self.initial_unit_params, rate);
        } else {
            self.unit.reset();
        }
        self.voices = [VoiceState::default(); MAX_VOICES];
        self.pending_notes = [None; MAX_VOICES];
        self.pending_lanes = [PendingSlotLanes::default(); MAX_VOICES];
        self.latched_stroke = Stroke::Legato;
        self.pending_ks_stroke = None;
        self.pending_ks_frame = 0;
        self.pending_tech = [StoredTech::default(); TECH_QUEUE];
        self.note_shade = [NoteShade::default(); MAX_PLAYERS];
        self.active_bow_span = [0; MAX_PLAYERS];
        self.cc_mod = -1.0;
        self.cc_expr = 1.0;
        self.cc_bright = -1.0;
        self.pitch_bend = 0.0;
        self.onset_counter = 0;
        self.current_frame = 0;
        self.voice_gain_l = 1.0;
        self.voice_gain_r = 1.0;
        self.apply_params_to_unit(&self.initial_param_slice.clone(), true);
    }

    fn event(&mut self, event: GestureKind, frame: u64, _rate: u32) {
        self.current_frame = frame;
        match event {
            GestureKind::NoteOn {
                voice_slot,
                pitch_midi,
                velocity,
                ..
            } => {
                if let Some(slot) = self.pending_notes.iter_mut().find(|s| s.is_none()) {
                    *slot = Some(PendingNote {
                        voice_slot,
                        pitch_midi,
                        velocity,
                        frame,
                        is_glide: false,
                        glide_frames: 0,
                    });
                }
            }
            GestureKind::NoteGlide {
                voice_slot,
                target_pitch_midi,
                glide_frames,
                velocity,
                ..
            } => {
                if let Some(slot) = self.pending_notes.iter_mut().find(|s| s.is_none()) {
                    *slot = Some(PendingNote {
                        voice_slot,
                        pitch_midi: target_pitch_midi,
                        velocity,
                        frame,
                        is_glide: true,
                        glide_frames,
                    });
                }
            }
            GestureKind::NoteOff { voice_slot, .. } => {
                // Cancel any unflushed pending note on this slot if it arrived on the same frame.
                for pslot in &mut self.pending_notes {
                    if pslot.is_some_and(|n| n.voice_slot == voice_slot) {
                        *pslot = None;
                    }
                }
                if let Some(idx) = self.active_voice_index_for_slot(voice_slot) {
                    let ended = self.voices[idx];
                    self.voices[idx].active = false;
                    self.voices[idx].player_mask = 0;
                    // A note the stopping hand plucked rings on, and the bow
                    // that played beside it has its own note to end.
                    let plucked = |v: &VoiceState| v.stroke == Stroke::LeftHandPizzicato;
                    if !plucked(&ended) {
                        // Check if any other bowed voice still owns players.
                        for player in 0..self.unit.players() {
                            if (ended.player_mask & (1u16 << player)) != 0 {
                                let still_used = self.voices.iter().any(|v| {
                                    v.active && !plucked(v) && (v.player_mask & (1u16 << player)) != 0
                                });
                                if !still_used {
                                    self.unit.dispatch_to(player, StringEvent::NoteOff);
                                    self.active_bow_span[player] = 0;
                                }
                            }
                        }
                    }
                    self.update_output_gain_and_pan();
                }
            }
            GestureKind::VoiceExpression {
                voice_slot,
                param,
                value,
            } => {
                let l_idx = param.0 as usize;
                if l_idx >= LANE_COUNT || !value.is_finite() {
                    return;
                }
                let has_pending = self
                    .pending_notes
                    .iter()
                    .any(|s| s.is_some_and(|n| n.voice_slot == voice_slot));
                if has_pending {
                    if let Some(pl) = self.find_or_alloc_pending_lanes(voice_slot) {
                        pl.lanes[l_idx].set_immediate(value);
                    }
                    return;
                }
                if let Some(v_idx) = self.active_voice_index_for_slot(voice_slot) {
                    self.voices[v_idx].lanes[l_idx].set_immediate(value);
                    self.apply_voice_lanes_to_players(v_idx, None);
                    if l_idx == LANE_TUNING {
                        self.retune_voice(v_idx);
                    }
                } else if let Some(pl) = self.find_or_alloc_pending_lanes(voice_slot) {
                    pl.lanes[l_idx].set_immediate(value);
                }
            }
            GestureKind::VoiceExpressionRamp {
                voice_slot,
                param,
                target,
                duration_frames,
            } => {
                let l_idx = param.0 as usize;
                if l_idx >= LANE_COUNT || !target.is_finite() {
                    return;
                }
                let has_pending = self
                    .pending_notes
                    .iter()
                    .any(|s| s.is_some_and(|n| n.voice_slot == voice_slot));
                if has_pending {
                    if let Some(pl) = self.find_or_alloc_pending_lanes(voice_slot) {
                        pl.lanes[l_idx].set_ramp(target, duration_frames);
                    }
                    return;
                }
                if let Some(v_idx) = self.active_voice_index_for_slot(voice_slot) {
                    self.voices[v_idx].lanes[l_idx].set_ramp(target, duration_frames);
                    if duration_frames == 0 {
                        self.apply_voice_lanes_to_players(v_idx, None);
                        if l_idx == LANE_TUNING {
                            self.retune_voice(v_idx);
                        }
                    } else if l_idx == LANE_TUNING {
                        // The place the fingers end on is found once, here.
                        self.glide_voice_tuning(v_idx);
                    }
                } else if let Some(pl) = self.find_or_alloc_pending_lanes(voice_slot) {
                    pl.lanes[l_idx].set_ramp(target, duration_frames);
                }
            }
            GestureKind::StringTechniqueSet {
                player_id,
                string_idx,
                technique,
            } => {
                let shared = player_id == u16::MAX || usize::from(player_id) >= self.unit.players();
                self.push_tech(StoredTech {
                    present: true,
                    player: if shared { u16::MAX } else { player_id },
                    frame,
                    string_idx,
                    tech: technique,
                });
            }
            GestureKind::StringLaneRamp {
                target,
                param,
                value,
                duration_frames,
            } => {
                if !value.is_finite() {
                    return;
                }
                let idx = param.0 as usize;
                let v = f64::from(value);
                let player_lane = |unit: &mut StringInstrumentUnit, range: Option<std::ops::Range<usize>>, lane, v| {
                    match range {
                        None => unit.set_all_player_lanes(lane, v, duration_frames),
                        Some(range) => {
                            for player in range {
                                unit.set_player_lane(player, lane, v, duration_frames);
                            }
                        }
                    }
                };
                // A lane of one string of one player is that string's and
                // that player's alone.
                let string_lane = |adapter: &mut Self, lane, v| match target {
                    StringLaneTarget::AllPlayers => adapter.unit.set_all_string_lanes(lane, v, duration_frames),
                    StringLaneTarget::Player(pid) => {
                        for player in adapter.players_for(pid) {
                            adapter.unit.set_player_string_lanes(player, lane, v, duration_frames);
                        }
                    }
                    StringLaneTarget::String { player: pid, string } => {
                        for player in adapter.players_for(pid) {
                            adapter
                                .unit
                                .set_player_string_lane(player, usize::from(string), lane, v, duration_frames);
                        }
                    }
                };
                let range = match target {
                    StringLaneTarget::AllPlayers => None,
                    StringLaneTarget::Player(pid) | StringLaneTarget::String { player: pid, .. } => {
                        Some(self.players_for(pid))
                    }
                };
                match idx {
                    p::DYNAMIC => player_lane(&mut self.unit, range, PlayerLane::Dynamic, v.clamp(0.0, 1.0)),
                    p::COLOR => player_lane(&mut self.unit, range, PlayerLane::Color, v.clamp(0.0, 1.0)),
                    p::CONTACT => player_lane(&mut self.unit, range, PlayerLane::Contact, v.clamp(0.0, 1.0)),
                    p::VIBRATO_DEPTH => string_lane(self, StringLane::VibratoDepth, v.clamp(0.0, 60.0)),
                    p::VIBRATO_RATE => string_lane(self, StringLane::VibratoRate, v.clamp(2.0, 9.0)),
                    p::MUTE_GRAMS => {
                        let mut sp = *self.unit.params();
                        sp.mute_grams = value.clamp(0.0, 15.0);
                        self.unit.set_params(sp);
                    }
                    _ => {}
                }
            }
            GestureKind::ControlChange { cc, value } => {
                if !value.is_finite() {
                    return;
                }
                let v = value.clamp(0.0, 1.0);
                match cc {
                    1 => self.cc_mod = v,
                    11 => self.cc_expr = v,
                    74 => self.cc_bright = v,
                    _ => return,
                }
                for idx in 0..MAX_VOICES {
                    self.apply_voice_lanes_to_players(idx, None);
                }
            }
            GestureKind::PitchBend { semitones } => {
                if !semitones.is_finite() {
                    return;
                }
                self.pitch_bend = semitones;
                for idx in 0..MAX_VOICES {
                    self.retune_voice(idx);
                }
            }
            GestureKind::Keyswitch { key } => {
                if let Some(stroke) = keyswitch_to_stroke(key) {
                    self.pending_ks_stroke = Some(stroke);
                    self.pending_ks_frame = frame;
                }
            }
            GestureKind::ParamSet { .. } | GestureKind::ParamLinearRamp { .. } => {}
        }
    }

    fn process_span(
        &mut self,
        params: &[f32],
        ramps: &mut [Ramp],
        _rate: f32,
        audio: &mut AudioBlock<'_>,
    ) -> bool {
        if ramps.iter().any(|r| r.remaining > 0) || self.has_pending_work() {
            return false;
        }
        if !self.params_initialized {
            self.apply_params_to_unit(params, true);
        } else {
            self.apply_params_to_unit(params, false);
        }
        let frames = audio.frames;
        let gl = self.voice_gain_l;
        let gr = self.voice_gain_r;
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(64);
            let [sl, sr] = &mut self.span_scratch;
            self.unit.process(&mut sl[..n], &mut sr[..n]);
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                if ch % 2 == 0 {
                    for i in 0..n {
                        out[done + i] = sl[i] * gl;
                    }
                } else {
                    for i in 0..n {
                        out[done + i] = sr[i] * gr;
                    }
                }
            }
            done += n;
        }
        self.current_frame += frames as u64;
        true
    }

    fn tick(&mut self, params: &[f32], _rate: f32, _input: [f32; 2]) -> [f32; 2] {
        if !self.params_initialized {
            self.apply_params_to_unit(params, true);
        } else {
            self.apply_params_to_unit(params, false);
        }
        self.flush_pending(params);
        self.advance_voice_ramps();
        let mut l = [0.0f32; 1];
        let mut r = [0.0f32; 1];
        self.unit.process(&mut l, &mut r);
        self.current_frame += 1;
        [l[0] * self.voice_gain_l, r[0] * self.voice_gain_r]
    }
}
