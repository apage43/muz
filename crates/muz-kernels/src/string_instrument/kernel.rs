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
    BowDirection, DefId, GestureKind, NodeId, StringConstraint, StringContactZone, StringHarmonic,
    StringLaneTarget, StringMuteState, StringStroke, StringTechnique, StringVibratoMode,
};

use super::player_instrument::ResolvedPose;
use super::unit::{
    MAX_PLAYERS, PlayerLane, Shading, StringInstrumentUnit, StringLane, StringParamValues, Stroke,
    ToneVibrato,
};
use crate::engine::{Engine, Unit, onset_seed};
use crate::expression_lanes::pan_gains;
use crate::processor::Ramp;
use crate::state::State;

const MAX_VOICES: usize = 32;

const LANE_VOLUME: usize = 0;
const LANE_PAN: usize = 1;
const LANE_EXPRESSION: usize = 2;
const LANE_TUNING: usize = 3;
const LANE_LEVEL: usize = 4;
const LANE_VIBRATO: usize = 5;
const LANE_BRIGHTNESS: usize = 6;
const LANE_PRESSURE: usize = 7;
const LANE_DYNAMIC: usize = 8;
const LANE_COLOR: usize = 9;
const LANE_CONTACT: usize = 10;
const LANE_VIBRATO_DEPTH: usize = 11;
const LANE_VIBRATO_RATE: usize = 12;
const LANE_MUTE: usize = 13;
const LANE_COUNT: usize = 14;

const KERNEL_MAGIC: u32 = 0x5354_524C;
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

    fn advance(&mut self, frames: u32) -> bool {
        if self.remaining == 0 {
            return false;
        }
        self.remaining = self.remaining.saturating_sub(frames);
        self.value = self.target - self.step * self.remaining as f32;
        true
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
    tone_id: DefId,
    pitch_midi: f64,
    velocity: f32,
    player_mask: u16,
    started_mask: u16,
    poses: [ResolvedPose; MAX_PLAYERS],
    stroke: Stroke,
    technique: StoredTech,
    direction: BowDirection,
    frame: u64,
    lanes: [ExprLane; LANE_COUNT],
}

impl Default for VoiceState {
    fn default() -> Self {
        Self {
            active: false,
            voice_slot: 0,
            tone_id: DefId(0),
            pitch_midi: 60.0,
            velocity: 0.8,
            player_mask: 0,
            started_mask: 0,
            poses: [ResolvedPose::default(); MAX_PLAYERS],
            stroke: Stroke::Legato,
            technique: StoredTech::default(),
            direction: BowDirection::Auto,
            frame: 0,
            lanes: default_lanes(),
        }
    }
}

impl VoiceState {
    fn has_pending_work(&self) -> bool {
        self.active
            && (self.player_mask != self.started_mask
                || self
                    .lanes
                    .iter()
                    .enumerate()
                    .any(|(i, l)| i != LANE_TUNING && l.remaining > 0))
    }

    fn lane(&self, lane: usize) -> Option<f32> {
        self.lanes[lane].set.then_some(self.lanes[lane].value)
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
    const SIZE: usize = 4 * 6
        + 8 * 3
        + <[ResolvedPose; MAX_PLAYERS]>::SIZE
        + StoredTech::SIZE
        + <[ExprLane; LANE_COUNT]>::SIZE;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_u32(u32::from(self.active))?;
        w.write_u32(u32::from(self.voice_slot))?;
        w.write_u32((u32::from(self.started_mask) << 16) | u32::from(self.player_mask))?;
        w.write_u64(self.tone_id.0)?;
        w.write_f32(self.velocity)?;
        w.write_u32(encode_stroke(self.stroke))?;
        w.write_u32(direction_code(self.direction))?;
        w.write_f64(self.pitch_midi)?;
        w.write_u64(self.frame)?;
        self.poses.encode(w)?;
        self.technique.encode(w)?;
        self.lanes.encode(w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.active = r.read_u32()? != 0;
        self.voice_slot = r.read_u32()? as u16;
        let packed = r.read_u32()?;
        self.started_mask = (packed >> 16) as u16;
        self.player_mask = packed as u16;
        self.tone_id = DefId(r.read_u64()?);
        self.velocity = r.read_f32()?;
        self.stroke = decode_stroke(r.read_u32()?)?;
        self.direction = decode_direction(r.read_u32()?)?;
        self.pitch_midi = r.read_f64()?;
        self.frame = r.read_u64()?;
        self.poses.decode(r)?;
        self.technique.decode(r)?;
        self.lanes.decode(r)
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingNote {
    voice_slot: u16,
    tone_id: DefId,
    pitch_midi: f64,
    velocity: f32,
    frame: u64,
    predecessor: Option<DefId>,
    glide_frames: u32,
}

impl State for Option<PendingNote> {
    const SIZE: usize = 4 * 3 + 8 * 4;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        match *self {
            None => {
                w.write_u32(0)?;
                w.write_u32(0)?;
                w.write_u32(0)?;
                w.write_f64(0.0)?;
                w.write_u64(0)?;
                w.write_u64(0)?;
                w.write_u64(0)
            }
            Some(n) => {
                let flags = 1u32
                    | (u32::from(n.predecessor.is_some()) << 1)
                    | (u32::from(n.voice_slot) << 16);
                w.write_u32(flags)?;
                w.write_f32(n.velocity)?;
                w.write_u32(n.glide_frames)?;
                w.write_f64(n.pitch_midi)?;
                w.write_u64(n.tone_id.0)?;
                w.write_u64(n.predecessor.map_or(0, |id| id.0))?;
                w.write_u64(n.frame)
            }
        }
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        let flags = r.read_u32()?;
        let velocity = r.read_f32()?;
        let glide_frames = r.read_u32()?;
        let pitch_midi = r.read_f64()?;
        let tone_id = DefId(r.read_u64()?);
        let predecessor = DefId(r.read_u64()?);
        let frame = r.read_u64()?;
        if (flags & 1) == 0 {
            *self = None;
        } else {
            *self = Some(PendingNote {
                voice_slot: (flags >> 16) as u16,
                tone_id,
                pitch_midi,
                velocity,
                frame,
                predecessor: ((flags & 2) != 0).then_some(predecessor),
                glide_frames,
            });
        }
        Ok(())
    }
}

/// Same-frame messages can precede their onset, including chased lanes.
/// An unmatched message never outlives the frame; an old ramp therefore
/// cannot become the initial expression of a new occupant.
#[derive(Clone, Copy, Debug)]
struct StagedTone {
    occupied: bool,
    tone_id: DefId,
    legacy_slot: u16,
    technique: StoredTech,
    has_technique: bool,
    direction: BowDirection,
    lanes: [ExprLane; LANE_COUNT],
}

impl Default for StagedTone {
    fn default() -> Self {
        Self {
            occupied: false,
            tone_id: DefId(0),
            legacy_slot: u16::MAX,
            technique: StoredTech::default(),
            has_technique: false,
            direction: BowDirection::Auto,
            lanes: default_lanes(),
        }
    }
}

impl State for StagedTone {
    const SIZE: usize = 4 * 2 + 8 + StoredTech::SIZE + <[ExprLane; LANE_COUNT]>::SIZE;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_u32(
            u32::from(self.occupied)
                | (u32::from(self.has_technique) << 1)
                | (u32::from(self.legacy_slot) << 16),
        )?;
        w.write_u64(self.tone_id.0)?;
        w.write_u32(direction_code(self.direction))?;
        self.technique.encode(w)?;
        self.lanes.encode(w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        let packed = r.read_u32()?;
        self.occupied = (packed & 1) != 0;
        self.has_technique = (packed & 2) != 0;
        self.legacy_slot = (packed >> 16) as u16;
        self.tone_id = DefId(r.read_u64()?);
        self.direction = decode_direction(r.read_u32()?)?;
        self.technique.decode(r)?;
        self.lanes.decode(r)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct StoredTech {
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
        Self {
            contact: None,
            color: None,
            vibrato: 1.0,
        }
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
        Self {
            contact,
            color,
            vibrato,
        }
    }
}

fn encode_stored_tech(t: &StoredTech, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
    let flags = (direction_code(t.tech.bow_dir) << 16)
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
    let stroke_code = t
        .tech
        .stroke
        .map_or(u32::MAX, |s| encode_stroke(map_stroke(s)));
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
    Ok(())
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
    let direction = decode_direction((flags >> 16) & 0xF)?;
    let constraint_code = ch & 0xFFFF;
    let harm_code = (ch >> 16) & 0xFFFF;
    *t = StoredTech {
        tech: StringTechnique {
            stroke: decode_string_stroke(stroke_code)?,
            bow_dir: direction,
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
    const SIZE: usize = 16;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        encode_stored_tech(self, w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        decode_stored_tech(self, r)
    }
}

fn direction_code(direction: BowDirection) -> u32 {
    match direction {
        BowDirection::Auto => 0,
        BowDirection::Down => 1,
        BowDirection::Up => 2,
        BowDirection::Retake => 3,
    }
}

fn decode_direction(code: u32) -> Result<BowDirection, SnapshotError> {
    match code {
        0 => Ok(BowDirection::Auto),
        1 => Ok(BowDirection::Down),
        2 => Ok(BowDirection::Up),
        3 => Ok(BowDirection::Retake),
        _ => Err(SnapshotError::CorruptPayload),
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
    staged: [StagedTone; MAX_VOICES],
    latched_stroke: Stroke,
    pending_ks_stroke: Option<Stroke>,
    pending_ks_frame: u64,
    cc_mod: f32,
    cc_expr: f32,
    cc_bright: f32,
    pitch_bend: f32,
    last_params: [f32; p::COUNT],
    params_initialized: bool,
    regroup: bool,
    current_frame: u64,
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
            staged: [StagedTone::default(); MAX_VOICES],
            latched_stroke: Stroke::Legato,
            pending_ks_stroke: None,
            pending_ks_frame: 0,
            cc_mod: -1.0,
            cc_expr: 1.0,
            cc_bright: -1.0,
            pitch_bend: 0.0,
            last_params: initial_slice,
            params_initialized: false,
            regroup: false,
            current_frame: 0,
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
            self.unit
                .set_all_string_lanes(StringLane::VibratoDepth, v, 0);
        }
        if force || params[p::VIBRATO_RATE] != self.last_params[p::VIBRATO_RATE] {
            let v = f64::from(params[p::VIBRATO_RATE].clamp(2.0, 9.0));
            self.unit
                .set_all_string_lanes(StringLane::VibratoRate, v, 0);
        }
        for (dst, &src) in self.last_params.iter_mut().zip(params) {
            *dst = src;
        }
        self.params_initialized = true;
    }

    fn stage(&mut self, tone_id: DefId, legacy_slot: u16) -> Option<&mut StagedTone> {
        let index = self
            .staged
            .iter()
            .position(|s| s.occupied && s.tone_id == tone_id && s.legacy_slot == legacy_slot)
            .or_else(|| self.staged.iter().position(|s| !s.occupied))?;
        let staged = &mut self.staged[index];
        if !staged.occupied {
            *staged = StagedTone {
                occupied: true,
                tone_id,
                legacy_slot,
                ..StagedTone::default()
            };
        }
        Some(staged)
    }

    fn stage_index(&self, note: PendingNote) -> Option<usize> {
        self.staged.iter().position(|s| {
            s.occupied
                && s.tone_id == note.tone_id
                && (s.legacy_slot == u16::MAX || s.legacy_slot == note.voice_slot)
        })
    }

    fn legacy_stage_index(&self, note: PendingNote) -> Option<usize> {
        self.staged
            .iter()
            .position(|s| s.occupied && s.tone_id == DefId(0) && s.legacy_slot == note.voice_slot)
    }

    fn active_slot(&self, slot: u16) -> Option<usize> {
        self.voices
            .iter()
            .position(|v| v.active && v.voice_slot == slot)
    }

    fn addressed(&self, tone_id: DefId, legacy_slot: u16) -> Option<usize> {
        self.voices.iter().position(|v| {
            v.active
                && (tone_id == DefId(0) || v.tone_id == tone_id)
                && (legacy_slot == u16::MAX || v.voice_slot == legacy_slot)
        })
    }

    fn dynamic_scale(&self, voice: &VoiceState) -> f64 {
        let velocity = (f64::from(voice.velocity) / 0.8).clamp(0.15, 1.35);
        let expression = f64::from(voice.lanes[LANE_EXPRESSION].value.max(0.0));
        let modulation = if self.cc_mod >= 0.0 {
            0.3 + 0.9 * f64::from(self.cc_mod)
        } else {
            1.0
        };
        velocity * expression * modulation * f64::from(self.cc_expr)
    }

    /// An instrument has one bridge and one bow arm. String controls are
    /// independent; where two notes share the arm, the first bowed string
    /// takes the arm's intent until its owner releases it.
    fn sync_seat(&mut self, seat: usize, ramp: Option<u32>) {
        let bit = 1u16 << seat;
        let primary = self.unit.natively_bowed_string(seat);
        let mut driving = None;
        let mut contact = None;
        for (index, v) in self.voices.iter().enumerate() {
            if v.started_mask & bit == 0 {
                continue;
            }
            let string = v.poses[seat].string();
            let note = NoteShade::of(&v.technique.tech);
            if !v.stroke.is_plucked() {
                contact = contact.or(note.contact);
            }
            let depth = v
                .lane(LANE_VIBRATO_DEPTH)
                .or_else(|| v.lane(LANE_VIBRATO).map(|d| 60.0 * d.clamp(0.0, 2.0)));
            self.unit.set_tone_vibrato(
                seat,
                string,
                ToneVibrato {
                    depth: depth.unwrap_or(f32::NAN),
                    rate: v.lane(LANE_VIBRATO_RATE).unwrap_or(f32::NAN),
                    scale: note.vibrato,
                },
            );
            if primary == Some(string)
                || driving.is_none()
                || primary.is_none() && v.stroke != Stroke::LeftHandPizzicato
            {
                driving = Some(index);
            }
        }
        let Some(index) = driving else {
            self.unit
                .shade_native(seat, Shading::default(), f32::NAN, Some(0));
            if !self.unit.is_pluck_ringing(seat) {
                self.unit.set_note_gain(seat, [1.0; 2]);
                self.unit
                    .set_note_mute(seat, StringMuteState::Inherit, None);
            }
            return;
        };
        let v = &self.voices[index];
        let note = NoteShade::of(&v.technique.tech);
        let dynamic = self.dynamic_scale(v);
        let color = v.lane(LANE_COLOR).or(note.color).or_else(|| {
            v.lane(LANE_PRESSURE).map(|pressure| {
                let base = self.unit.player_lane_value(seat, PlayerLane::Color) as f32;
                let is_marcato = matches!(v.stroke, Stroke::Marcato | Stroke::Martele);
                let scale = if is_marcato { 0.35 } else { 0.50 };
                let hi = if is_marcato { 0.68 } else { 1.0 };
                (base + scale * (pressure - 0.5)).clamp(0.0, hi)
            })
        });
        let contact = v
            .lane(LANE_CONTACT)
            .or(contact)
            .or(v.lane(LANE_BRIGHTNESS))
            .or((self.cc_bright >= 0.0).then_some(self.cc_bright));
        let shade = Shading {
            dynamic,
            color: color.map(|v| f64::from(v.clamp(0.0, 1.0))),
            contact: contact.map(|v| f64::from(v.clamp(0.0, 1.0))),
            ..Shading::default()
        };
        self.unit
            .shade_native(seat, shade, v.lane(LANE_DYNAMIC).unwrap_or(f32::NAN), ramp);
        let volume = v.lanes[LANE_VOLUME].value.max(0.0) * v.lanes[LANE_LEVEL].value.max(0.0);
        let [left, right] = pan_gains(v.lanes[LANE_PAN].value);
        self.unit
            .set_note_gain(seat, [volume * left, volume * right]);
        self.unit
            .set_note_mute(seat, v.technique.tech.mute, v.lane(LANE_MUTE));
    }

    fn sync_mask(&mut self, mask: u16, ramp: Option<u32>) {
        for seat in seats(mask) {
            self.sync_seat(seat, ramp);
        }
    }

    fn drop_seat(&mut self, index: usize, seat: usize) {
        let bit = 1 << seat;
        let v = &mut self.voices[index];
        v.player_mask &= !bit;
        if v.started_mask & bit != 0 {
            v.started_mask &= !bit;
            let promoted = self.unit.native_off(seat, v.poses[seat].string(), v.stroke);
            self.sync_seat(seat, Some(0));
            if promoted
                && let Some(string) = self.unit.natively_bowed_string(seat)
                && let Some(voice) = self.voices.iter().find(|v| {
                    v.started_mask & bit != 0
                        && !v.stroke.is_plucked()
                        && v.poses[seat].string() == string
                })
            {
                self.unit.reschedule_native(seat, voice.stroke);
            }
        }
    }

    fn end_voice(&mut self, index: usize) {
        let mask = self.voices[index].player_mask;
        let section =
            self.unit.players() > 1 && self.voices[index].stroke != Stroke::LeftHandPizzicato;
        self.voices[index].active = false;
        for seat in seats(mask) {
            self.drop_seat(index, seat);
        }
        self.regroup |= section;
    }

    fn tuning(&self, voice: &VoiceState, target: bool) -> f64 {
        let lane = voice.lanes[LANE_TUNING];
        f64::from(self.pitch_bend) + f64::from(if target { lane.target } else { lane.value })
    }

    /// Resolves only against other owners of this seat. Excluding the
    /// predecessor allows a slur to keep or cross its own position.
    fn pose_for(
        &self,
        voice: &VoiceState,
        seat: usize,
        exclude: Option<usize>,
        stay: Option<usize>,
    ) -> Option<ResolvedPose> {
        self.pose_excluding(voice, seat, exclude, stay, 0)
    }

    fn pose_excluding(
        &self,
        voice: &VoiceState,
        seat: usize,
        exclude: Option<usize>,
        stay: Option<usize>,
        mut occupied: u8,
    ) -> Option<ResolvedPose> {
        let mut beside = None;
        for (index, other) in self.voices.iter().enumerate() {
            if Some(index) == exclude || other.player_mask & (1 << seat) == 0 {
                continue;
            }
            let pose = other.poses[seat];
            let string = pose.string();
            occupied |= 1 << string;
            if voice.stroke == Stroke::LeftHandPizzicato
                || other.stroke == Stroke::LeftHandPizzicato
            {
                continue;
            }
            if self.unit.players() > 1 || beside.is_some() || !compatible_bow(voice, other) {
                return None;
            }
            beside = Some(pose);
        }
        let tech = voice.technique.tech;
        let pose = self.unit.resolve(
            seat,
            voice.pitch_midi,
            self.tuning(voice, false),
            tech.string_constraint,
            tech.harmonic,
            occupied,
            beside.map(ResolvedPose::string),
            stay,
        )?;
        beside
            .is_none_or(|other| self.unit.can_share_contact(seat, pose, other))
            .then_some(pose)
    }

    fn grant(&mut self, index: usize, seat: usize, pose: ResolvedPose) {
        self.voices[index].poses[seat] = pose;
        self.voices[index].player_mask |= 1 << seat;
    }

    /// Find both stops before committing the first of two new bowed notes.
    /// An already-held note cannot be re-fingered to accommodate a newcomer.
    fn try_pair(&mut self, index: usize, mate: &VoiceState) -> Option<ResolvedPose> {
        let voice = &self.voices[index];
        if !compatible_bow(voice, mate) {
            return None;
        }
        let mut tried = 0;
        while let Some(first) = self.pose_excluding(&self.voices[index], 0, None, None, tried) {
            self.grant(index, 0, first);
            if let Some(second) = self.pose_for(mate, 0, None, None) {
                return Some(second);
            }
            self.voices[index].player_mask = 0;
            tried |= 1 << first.string;
        }
        None
    }

    fn seat_owner(&self, seat: usize) -> Option<usize> {
        self.voices
            .iter()
            .position(|v| v.player_mask & (1 << seat) != 0 && v.stroke != Stroke::LeftHandPizzicato)
    }

    /// Divisi: consume a free seat first. If all are occupied, only a
    /// desk with more than one player may donate. At saturation keep all
    /// already admitted notes rather than zeroing an arbitrary held voice.
    fn admit(&mut self, index: usize) {
        let voice = &self.voices[index];
        let players = self.unit.players();
        if players == 1 || voice.stroke == Stroke::LeftHandPizzicato {
            for seat in 0..players {
                if let Some(pose) = self.pose_for(&self.voices[index], seat, None, None) {
                    self.grant(index, seat, pose);
                }
            }
            return;
        }
        let mut free = [None; MAX_PLAYERS];
        let mut count = 0;
        for seat in 0..players {
            let donor = self.seat_owner(seat);
            let size = donor.map_or(0, |d| self.voices[d].player_mask.count_ones());
            if donor != Some(index) && size != 1 {
                free[count] = Some((seat, donor, size));
                count += 1;
            }
        }
        free[..count].sort_unstable_by_key(|entry| {
            let (seat, _, size) = entry.unwrap();
            (
                size != 0,
                std::cmp::Reverse(size),
                if size == 0 { seat } else { MAX_PLAYERS - seat },
            )
        });
        for (seat, donor, _) in free.into_iter().take(count).flatten() {
            if let Some(pose) = self.pose_for(&self.voices[index], seat, donor, None) {
                if let Some(donor) = donor {
                    self.drop_seat(donor, seat);
                }
                self.grant(index, seat, pose);
                self.regroup = true;
                break;
            }
        }
    }

    fn rebalance_section(&mut self) {
        // A free seat costs nothing; a transferred seat must reduce the
        // size difference. At most this fixed number of transfers is
        // needed to balance a section of MAX_PLAYERS seats.
        for _ in 0..MAX_PLAYERS {
            let mut changed = false;
            for seat in (0..self.unit.players()).rev() {
                let donor = self.seat_owner(seat);
                let size = donor.map_or(u32::MAX, |d| self.voices[d].player_mask.count_ones());
                let mut best = None;
                for (i, v) in self.voices.iter().enumerate() {
                    let count = v.player_mask.count_ones();
                    if v.active
                        && v.stroke != Stroke::LeftHandPizzicato
                        && Some(i) != donor
                        && count + 1 < size
                        && best.as_ref().is_none_or(|&(best_key, _, _)| {
                            (count, v.voice_slot, v.tone_id.0) < best_key
                        })
                        && let Some(pose) = self.pose_for(v, seat, donor, None)
                    {
                        best = Some(((count, v.voice_slot, v.tone_id.0), i, pose));
                    }
                }
                if let Some((_, i, pose)) = best {
                    if let Some(donor) = donor {
                        self.drop_seat(donor, seat);
                    }
                    self.grant(i, seat, pose);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        self.regroup = false;
    }

    fn start_due(&mut self) {
        for index in 0..MAX_VOICES {
            self.start_due_voice(index);
        }
    }

    fn start_due_voice(&mut self, index: usize) {
        let waiting = self.voices[index].player_mask & !self.voices[index].started_mask;
        for seat in seats(waiting) {
            let v = &self.voices[index];
            if self.current_frame < v.frame + self.unit.seat_delay_for(seat, v.frame) {
                continue;
            }
            let mut pose = v.poses[seat];
            let lane = v.lanes[LANE_TUNING];
            if lane.set
                && self.current_frame != v.frame
                && let Some(current) = self.tuning_pose(index, seat, false)
            {
                pose = current;
            }
            let stroke = v.stroke;
            let direction = v.direction;
            let dynamic = self.dynamic_scale(v);
            if stroke != Stroke::LeftHandPizzicato
                && self.unit.natively_bowed_string(seat).is_none()
            {
                let seed = onset_seed(v.pitch_midi, v.frame)
                    ^ (seat as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                self.unit.reseed_player(seat, seed);
            }
            self.voices[index].started_mask |= 1 << seat;
            self.sync_seat(seat, Some(0));
            self.unit
                .set_auto_bow(seat, direction == BowDirection::Auto);
            if !stroke.is_plucked() {
                turn(self.unit.player(seat), direction);
            }
            self.unit.native_on(seat, pose, stroke, dynamic);
            if lane.remaining != 0 && !stroke.is_plucked() {
                self.retune_seat(index, seat);
            }
        }
    }

    fn glide(&mut self, index: usize, mut next: VoiceState, frames: u32) {
        let previous = &self.voices[index];
        let old_span = previous.technique.tech.bow_span_id;
        let old_stroke = previous.stroke;
        let span = next.technique.tech.bow_span_id;
        let restart = next.direction == BowDirection::Retake || !next.stroke.shares_bow();
        let mut old_strings = [0; MAX_PLAYERS];
        for seat in seats(previous.player_mask) {
            let from = previous.poses[seat].string();
            if let Some(pose) = self.pose_for(&next, seat, Some(index), Some(from)) {
                old_strings[seat] = from;
                next.poses[seat] = pose;
                next.player_mask |= 1 << seat;
                next.started_mask |= previous.started_mask & (1 << seat);
            }
        }
        let lost_seats = previous.player_mask & !next.player_mask;
        self.regroup |= lost_seats != 0 && self.unit.players() > 1;
        for seat in seats(lost_seats) {
            self.drop_seat(index, seat);
        }
        if next.player_mask == 0 {
            self.voices[index] = next;
            self.admit(index);
            self.voices[index].active = self.voices[index].player_mask != 0;
            self.regroup |= self.unit.players() > 1;
            return;
        }
        self.voices[index] = next;
        let ramp = (GLIDE_DYNAMIC_RAMP_S * f64::from(self.sample_rate)).round() as u32;
        for seat in seats(next.started_mask) {
            let pose = next.poses[seat];
            let from = old_strings[seat];
            self.unit
                .set_auto_bow(seat, next.direction == BowDirection::Auto);
            if next.direction == BowDirection::Retake {
                self.unit.native_off(seat, from, old_stroke);
                self.unit.player(seat).set_next_bow(true);
            } else if next.direction != BowDirection::Auto {
                turn(self.unit.player(seat), next.direction);
            } else if span != 0 && span != old_span {
                self.unit.player(seat).rebow();
            }
            self.unit
                .native_glide(seat, from, pose, next.stroke, frames, restart);
            if next.lanes[LANE_TUNING].remaining != 0 {
                self.retune_seat(index, seat);
            }
            self.sync_seat(seat, Some(ramp));
        }
    }

    fn tuning_pose(&self, index: usize, seat: usize, target: bool) -> Option<ResolvedPose> {
        let v = &self.voices[index];
        let tech = v.technique.tech;
        let string = v.poses[seat].string as u8;
        let constraint = if tech.string_constraint == StringConstraint::Open {
            StringConstraint::Open
        } else {
            StringConstraint::Required(string)
        };
        self.unit.resolve(
            seat,
            v.pitch_midi,
            self.tuning(v, target),
            constraint,
            tech.harmonic,
            0,
            None,
            Some(usize::from(string)),
        )
    }

    fn retune_seat(&mut self, index: usize, seat: usize) {
        if let Some(pose) = self.tuning_pose(index, seat, true) {
            let frames = self.voices[index].lanes[LANE_TUNING].remaining;
            self.unit.player(seat).retune_pose(pose, frames);
        }
    }

    fn retune_voice(&mut self, index: usize) {
        if !self.voices[index].active || self.voices[index].stroke.is_plucked() {
            return;
        }
        for seat in seats(self.voices[index].started_mask) {
            self.retune_seat(index, seat);
        }
        let waiting = self.voices[index].player_mask & !self.voices[index].started_mask;
        for seat in seats(waiting) {
            if let Some(pose) = self.tuning_pose(index, seat, false) {
                self.voices[index].poses[seat] = pose;
            }
        }
    }

    fn lane_event(
        &mut self,
        tone_id: DefId,
        legacy_slot: u16,
        lane: usize,
        value: f32,
        frames: u32,
    ) {
        if !value.is_finite() {
            return;
        }
        let pending_for_slot = tone_id == DefId(0)
            && legacy_slot != u16::MAX
            && self
                .pending_notes
                .iter()
                .any(|n| n.is_some_and(|n| n.voice_slot == legacy_slot));
        if !pending_for_slot && let Some(index) = self.addressed(tone_id, legacy_slot) {
            self.voices[index].lanes[lane].set_ramp(value, frames);
            if lane == LANE_TUNING {
                self.retune_voice(index);
            } else {
                self.sync_mask(self.voices[index].started_mask, None);
            }
        } else if let Some(staged) = self.stage(tone_id, legacy_slot) {
            staged.lanes[lane].set_ramp(value, frames);
        }
    }

    fn prepare(&self, n: PendingNote, fallback: Stroke) -> VoiceState {
        let stage_idx = self.stage_index(n);
        let staged = stage_idx.map_or_else(StagedTone::default, |i| self.staged[i]);
        let continuing = (n.predecessor == Some(n.tone_id))
            .then(|| self.addressed(n.tone_id, n.voice_slot))
            .flatten()
            .map(|i| &self.voices[i]);
        let inherited = continuing.and_then(|v| (!staged.has_technique).then_some(v.technique));
        let technique = inherited.unwrap_or(staged.technique);
        let tech = technique.tech;
        let stroke = tech
            .stroke
            .map_or_else(|| continuing.map_or(fallback, |v| v.stroke), map_stroke);
        let direction = if staged.direction != BowDirection::Auto {
            staged.direction
        } else if let Some(v) = continuing.filter(|_| inherited.is_some()) {
            v.direction
        } else {
            tech.bow_dir
        };
        let mut lanes = staged.lanes;
        if let Some(li) = self.legacy_stage_index(n)
            && Some(li) != stage_idx
        {
            for (lane, legacy) in lanes.iter_mut().zip(&self.staged[li].lanes) {
                if !lane.set && legacy.set {
                    *lane = *legacy;
                }
            }
        }
        if let Some(v) = continuing {
            for (lane, previous) in lanes.iter_mut().zip(&v.lanes) {
                if !lane.set {
                    *lane = *previous;
                }
            }
        }
        VoiceState {
            active: true,
            voice_slot: n.voice_slot,
            tone_id: n.tone_id,
            pitch_midi: n.pitch_midi,
            velocity: n.velocity,
            stroke,
            technique,
            direction,
            frame: n.frame,
            lanes,
            ..VoiceState::default()
        }
    }

    fn flush_pending(&mut self, params: &[f32]) {
        if self.pending_notes.iter().any(Option::is_some) {
            let mut original = std::mem::replace(&mut self.pending_notes, [None; MAX_VOICES]);
            for i in 0..original.len() {
                if let Some(n) = original[i]
                    && let Some(predecessor) = n.predecessor
                {
                    let owner = original[..i]
                        .iter()
                        .rev()
                        .flatten()
                        .find(|prior| prior.voice_slot == n.voice_slot)
                        .map(|prior| prior.tone_id)
                        .or_else(|| {
                            self.active_slot(n.voice_slot)
                                .map(|owner| self.voices[owner].tone_id)
                        });
                    if owner != Some(predecessor) {
                        original[i] = None;
                    }
                }
            }
            let fallback = if original.iter().any(Option::is_some) {
                self.pending_ks_stroke.take().unwrap_or(self.latched_stroke)
            } else {
                self.latched_stroke
            };
            // A chase can put the predecessor's NoteOn and its transition on
            // the same frame. Order slots canonically but retain each slot's
            // exact event order, including multi-step ties within one frame.
            let mut ordered = [(None, (true, true, true, true, u16::MAX, usize::MAX)); MAX_VOICES];
            for (i, n) in original
                .iter()
                .enumerate()
                .filter_map(|(i, n)| Some((i, (*n)?)))
            {
                let head = original[..i]
                    .iter()
                    .flatten()
                    .find(|first| first.voice_slot == n.voice_slot)
                    .copied();
                let first = head.unwrap_or(n);
                let technique = self
                    .stage_index(first)
                    .map_or(StringTechnique::default(), |i| {
                        self.staged[i].technique.tech
                    });
                let stroke = technique.stroke.map_or(fallback, map_stroke);
                let flexible = !matches!(
                    technique.string_constraint,
                    StringConstraint::Required(_) | StringConstraint::Open
                );
                ordered[i] = (
                    Some(n),
                    (
                        false,
                        first.predecessor.is_none(),
                        stroke == Stroke::LeftHandPizzicato,
                        flexible,
                        n.voice_slot,
                        i,
                    ),
                );
            }
            ordered.sort_unstable_by_key(|(_, key)| *key);
            let notes = ordered.map(|(note, _)| note);
            let mut reserved = 0u32;
            for (order, note) in notes.iter().enumerate() {
                let Some(n) = *note else { break };
                if reserved & (1 << order) != 0 {
                    continue;
                }
                let next = self.prepare(n, fallback);
                let stroke = next.stroke;
                let previous = self.active_slot(n.voice_slot);
                if let Some(predecessor) = n.predecessor
                    && previous.is_none_or(|i| self.voices[i].tone_id != predecessor)
                {
                    continue;
                }
                if let Some(index) = previous {
                    if n.predecessor.is_some()
                        && !stroke.is_plucked()
                        && !self.voices[index].stroke.is_plucked()
                    {
                        let frames = if n.glide_frames > 0 {
                            n.glide_frames
                        } else {
                            (f64::from(params[p::GLIDE_MS].clamp(0.0, 500.0))
                                * 1e-3
                                * f64::from(self.sample_rate))
                            .round() as u32
                        };
                        if self.voices[index].started_mask != self.voices[index].player_mask {
                            self.start_due_voice(index);
                        }
                        self.glide(index, next, frames);
                        continue;
                    }
                    self.end_voice(index);
                }
                if let Some(index) = self.voices.iter().position(|v| !v.active) {
                    self.voices[index] = next;
                    if self.unit.players() == 1
                        && stroke.shares_bow()
                        && self.seat_owner(0).is_none()
                        && let Some(mate_index) = self.voices.iter().position(|v| !v.active)
                    {
                        for (mate_order, other) in notes.iter().enumerate().skip(order + 1) {
                            let Some(other) = *other else { break };
                            if other.predecessor.is_some()
                                || other.voice_slot == n.voice_slot
                                || self.active_slot(other.voice_slot).is_some()
                            {
                                continue;
                            }
                            let mate = self.prepare(other, fallback);
                            if let Some(pose) = self.try_pair(index, &mate) {
                                // Reserve both physical positions before
                                // moving either slot through its chase/ties.
                                self.voices[mate_index] = mate;
                                self.grant(mate_index, 0, pose);
                                reserved |= 1 << mate_order;
                                break;
                            }
                        }
                    }
                    if self.voices[index].player_mask == 0 {
                        self.admit(index);
                    }
                    self.voices[index].active = self.voices[index].player_mask != 0;
                }
            }
        }
        if self.current_frame > self.pending_ks_frame
            && let Some(stroke) = self.pending_ks_stroke.take()
        {
            self.latched_stroke = stroke;
        }
        for stage in &mut self.staged {
            stage.occupied = false;
        }
        if self.regroup {
            self.rebalance_section();
        }
        self.start_due();
    }

    fn advance_voice_ramps(&mut self) {
        let mut changed = 0u16;
        for v in self.voices.iter_mut().filter(|v| v.active) {
            for (index, lane) in v.lanes.iter_mut().enumerate() {
                if lane.advance(1) && index != LANE_TUNING {
                    changed |= v.started_mask;
                }
            }
        }
        self.sync_mask(changed, None);
    }

    fn has_pending_work(&self) -> bool {
        self.regroup
            || self.pending_ks_stroke.is_some()
            || self.pending_notes.iter().any(Option::is_some)
            || self.staged.iter().any(|s| s.occupied)
            || self.voices.iter().any(VoiceState::has_pending_work)
    }
}

fn seats(mut mask: u16) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let seat = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(seat)
    })
}

fn compatible_bow(a: &VoiceState, b: &VoiceState) -> bool {
    let (a_contact, b_contact) = (a.technique.tech.contact_zone, b.technique.tech.contact_zone);
    a.stroke.shares_bow()
        && b.stroke.shares_bow()
        && a.direction != BowDirection::Retake
        && b.direction != BowDirection::Retake
        && (a.direction == BowDirection::Auto
            || b.direction == BowDirection::Auto
            || a.direction == b.direction)
        && (a_contact == StringContactZone::Auto
            || b_contact == StringContactZone::Auto
            || a_contact == b_contact)
}

fn turn(player: &mut super::player_instrument::PlayerInstrument, direction: BowDirection) {
    match direction {
        BowDirection::Auto => {}
        BowDirection::Down | BowDirection::Retake => player.turn_bow_to(true),
        BowDirection::Up => player.turn_bow_to(false),
    }
}

fn tone_lane(param: usize, value: f32) -> Option<(usize, f32)> {
    Some(match param {
        p::DYNAMIC => (LANE_DYNAMIC, value.clamp(0.0, 1.0)),
        p::COLOR => (LANE_COLOR, value.clamp(0.0, 1.0)),
        p::CONTACT => (LANE_CONTACT, value.clamp(0.0, 1.0)),
        p::VIBRATO_DEPTH => (LANE_VIBRATO_DEPTH, value.clamp(0.0, 60.0)),
        p::VIBRATO_RATE => (LANE_VIBRATO_RATE, value.clamp(2.0, 9.0)),
        p::MUTE_GRAMS => (LANE_MUTE, value.clamp(0.0, 15.0)),
        _ => return None,
    })
}

impl StringInstrumentUnitAdapter {
    fn physical_lane(&mut self, target: StringLaneTarget, lane: usize, value: f32, frames: u32) {
        let (seat, string) = match target {
            StringLaneTarget::AllPlayers => (None, None),
            StringLaneTarget::Player(seat) => {
                ((seat != u16::MAX).then_some(usize::from(seat)), None)
            }
            StringLaneTarget::String { player, string } => (
                (player != u16::MAX).then_some(usize::from(player)),
                Some(usize::from(string)),
            ),
            _ => return,
        };
        let v = f64::from(value);
        let player_lane = match lane {
            LANE_DYNAMIC => Some(PlayerLane::Dynamic),
            LANE_COLOR => Some(PlayerLane::Color),
            LANE_CONTACT => Some(PlayerLane::Contact),
            _ => None,
        };
        let string_lane = match lane {
            LANE_VIBRATO_DEPTH => Some(StringLane::VibratoDepth),
            LANE_VIBRATO_RATE => Some(StringLane::VibratoRate),
            _ => None,
        };
        if let Some(lane) = player_lane {
            if let Some(seat) = seat {
                self.unit.set_player_lane(seat, lane, v, frames);
            } else {
                self.unit.set_all_player_lanes(lane, v, frames);
            }
        } else if let Some(lane) = string_lane {
            match (seat, string) {
                (Some(seat), Some(string)) => self
                    .unit
                    .set_player_string_lane(seat, string, lane, v, frames),
                (Some(seat), None) => self.unit.set_player_string_lanes(seat, lane, v, frames),
                (None, Some(string)) => self.unit.set_string_lane(string, lane, v, frames),
                _ => self.unit.set_all_string_lanes(lane, v, frames),
            }
        } else if lane == LANE_MUTE {
            if let Some(seat) = seat {
                self.unit.set_physical_mute(seat, value);
            } else {
                let mut params = *self.unit.params();
                params.mute_grams = value;
                self.unit.set_params(params);
            }
        }
    }
}

impl State for StringInstrumentUnitAdapter {
    const SIZE: usize = 0;

    fn bytes(&self) -> usize {
        self.unit.bytes()
            + self.voices.bytes()
            + self.pending_notes.bytes()
            + self.staged.bytes()
            + 4 * 2 // latched_stroke, pending_ks_stroke
            + 8 // pending_ks_frame
            + 4 * 4 // cc_mod, cc_expr, cc_bright, pitch_bend
            + self.last_params.bytes()
            + 4 * 2 // params_initialized, regroup
            + 8 // current_frame
    }

    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        self.unit.encode(w)?;
        self.voices.encode(w)?;
        self.pending_notes.encode(w)?;
        self.staged.encode(w)?;
        w.write_u32(encode_stroke(self.latched_stroke))?;
        w.write_u32(self.pending_ks_stroke.map_or(u32::MAX, encode_stroke))?;
        w.write_u64(self.pending_ks_frame)?;
        w.write_f32(self.cc_mod)?;
        w.write_f32(self.cc_expr)?;
        w.write_f32(self.cc_bright)?;
        w.write_f32(self.pitch_bend)?;
        self.last_params.encode(w)?;
        w.write_u32(u32::from(self.params_initialized))?;
        w.write_u32(u32::from(self.regroup))?;
        w.write_u64(self.current_frame)
    }

    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.unit.decode(r)?;
        self.voices.decode(r)?;
        self.pending_notes.decode(r)?;
        self.staged.decode(r)?;
        self.latched_stroke = decode_stroke(r.read_u32()?)?;
        let ks_code = r.read_u32()?;
        self.pending_ks_stroke = if ks_code == u32::MAX {
            None
        } else {
            Some(decode_stroke(ks_code)?)
        };
        self.pending_ks_frame = r.read_u64()?;
        self.cc_mod = r.read_f32()?;
        self.cc_expr = r.read_f32()?;
        self.cc_bright = r.read_f32()?;
        self.pitch_bend = r.read_f32()?;
        self.last_params.decode(r)?;
        self.params_initialized = r.read_u32()? != 0;
        self.regroup = r.read_u32()? != 0;
        self.current_frame = r.read_u64()?;
        Ok(())
    }
}

impl Unit for StringInstrumentUnitAdapter {
    const MAGIC: u32 = KERNEL_MAGIC;
    const SNAPSHOT_VERSION: u16 = super::CALIBRATION_VERSION;

    fn reset(&mut self, rate: u32) {
        if rate != self.sample_rate {
            self.sample_rate = rate;
            self.unit = StringInstrumentUnit::new(self.initial_unit_params, rate);
        } else {
            self.unit.reset();
        }
        self.voices = [VoiceState::default(); MAX_VOICES];
        self.pending_notes = [None; MAX_VOICES];
        self.staged = [StagedTone::default(); MAX_VOICES];
        self.latched_stroke = Stroke::Legato;
        self.pending_ks_stroke = None;
        self.pending_ks_frame = 0;
        self.cc_mod = -1.0;
        self.cc_expr = 1.0;
        self.cc_bright = -1.0;
        self.pitch_bend = 0.0;
        self.regroup = false;
        self.current_frame = 0;
        self.apply_params_to_unit(&self.initial_param_slice.clone(), true);
    }

    fn event(&mut self, event: GestureKind, frame: u64, _rate: u32) {
        self.current_frame = frame;
        match event {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            } => {
                if pitch_midi.is_finite()
                    && velocity.is_finite()
                    && let Some(slot) = self.pending_notes.iter_mut().find(|s| s.is_none())
                {
                    *slot = Some(PendingNote {
                        voice_slot,
                        tone_id,
                        pitch_midi,
                        velocity,
                        frame,
                        predecessor: None,
                        glide_frames: 0,
                    });
                }
            }
            GestureKind::NoteGlide {
                voice_slot,
                predecessor_tone_id,
                tone_id,
                target_pitch_midi,
                glide_frames,
                velocity,
                ..
            } => {
                if target_pitch_midi.is_finite()
                    && velocity.is_finite()
                    && let Some(slot) = self.pending_notes.iter_mut().find(|s| s.is_none())
                {
                    *slot = Some(PendingNote {
                        voice_slot,
                        tone_id,
                        pitch_midi: target_pitch_midi,
                        velocity,
                        frame,
                        predecessor: Some(predecessor_tone_id),
                        glide_frames,
                    });
                }
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                for entry in &mut self.pending_notes {
                    if entry.is_some_and(|n| n.voice_slot == voice_slot && n.tone_id == tone_id) {
                        *entry = None;
                    }
                }
                if let Some(index) = self.addressed(tone_id, voice_slot) {
                    self.end_voice(index);
                }
            }
            GestureKind::VoiceExpression {
                voice_slot,
                param,
                value,
            } => {
                if usize::from(param.0) <= LANE_PRESSURE {
                    self.lane_event(DefId(0), voice_slot, usize::from(param.0), value, 0);
                }
            }
            GestureKind::VoiceExpressionRamp {
                voice_slot,
                param,
                target,
                duration_frames,
            } => {
                if usize::from(param.0) <= LANE_PRESSURE {
                    self.lane_event(
                        DefId(0),
                        voice_slot,
                        usize::from(param.0),
                        target,
                        duration_frames,
                    );
                }
            }
            GestureKind::StringTechniqueSet { tone_id, technique } => {
                if let Some(stage) = self.stage(tone_id, u16::MAX) {
                    stage.technique = StoredTech { tech: technique };
                    stage.has_technique = true;
                }
            }
            GestureKind::StringBowTurn { tone_id, direction } => {
                if let Some(index) = self.addressed(tone_id, u16::MAX) {
                    self.voices[index].direction = direction;
                    for seat in seats(self.voices[index].started_mask) {
                        self.unit
                            .set_auto_bow(seat, direction == BowDirection::Auto);
                        turn(self.unit.player(seat), direction);
                    }
                } else if let Some(stage) = self.stage(tone_id, u16::MAX) {
                    stage.direction = direction;
                }
            }
            GestureKind::StringLaneRamp {
                target,
                param,
                value,
                duration_frames,
            } if value.is_finite() => {
                let param = usize::from(param.0);
                match target {
                    StringLaneTarget::ToneExpression(tone_id) if param <= LANE_PRESSURE => {
                        self.lane_event(tone_id, u16::MAX, param, value, duration_frames);
                    }
                    StringLaneTarget::ToneExpression(_) => {}
                    StringLaneTarget::Tone(tone_id) => {
                        if let Some((lane, value)) = tone_lane(param, value) {
                            self.lane_event(tone_id, u16::MAX, lane, value, duration_frames);
                        }
                    }
                    physical => {
                        if let Some((lane, value)) = tone_lane(param, value) {
                            self.physical_lane(physical, lane, value, duration_frames);
                        }
                    }
                }
            }
            GestureKind::StringLaneRamp { .. } => {}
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
                let mask = self.voices.iter().fold(0, |mask, v| mask | v.started_mask);
                self.sync_mask(mask, None);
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
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(64);
            let [sl, sr] = &mut self.span_scratch;
            self.unit.process(&mut sl[..n], &mut sr[..n]);
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                let source = if ch % 2 == 0 { &sl[..n] } else { &sr[..n] };
                let available = n.min(out.len().saturating_sub(done));
                if available > 0 {
                    out[done..done + available].copy_from_slice(&source[..available]);
                }
            }
            done += n;
        }
        for v in self.voices.iter_mut().filter(|v| v.active) {
            v.lanes[LANE_TUNING].advance(frames as u32);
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
        [l[0], r[0]]
    }
}
