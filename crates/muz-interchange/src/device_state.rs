//! Raw `Muz2.clap` state stream. A DAWproject preset wraps this chunk in
//! a separate envelope with the CLAP device ID.
//!
//! Binary chunk layout (little-endian):
//!
//! ```text
//! u32 magic "MZDS" | u16 version | u16 reserved (0)
//! str type_id
//! u32 param_count | param_count * (u16 index, str name, u32 f32_bits)
//! u32 tail_len | tail_len bytes of JSON (voice_mode, patch, asset_path,
//!                 param_specs)
//! str = u32 byte_len + UTF-8
//! ```

use base64::{Engine as _, engine::general_purpose::STANDARD};
use muz_types::{
    BUILTIN_DEVICES, DeviceCategory, DeviceInstanceSpec, DeviceSpec, ParamIdx, ParamScale,
    ParamSpec, PatchProgram, VoiceMode,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub const DEVICE_STATE_MAGIC: u32 = u32::from_le_bytes(*b"MZDS");
pub const DEVICE_STATE_VERSION: u16 = 2;

/// Must equal `muz_clap::MUZ2_CLAP_INSTRUMENT_ID` (asserted by `muz-clap`).
pub const MUZ2_INSTRUMENT_PLUGIN_ID: &str = "com.plausiblyreliable.muz2.instrument";
/// Must equal `muz_clap::MUZ2_CLAP_FX_ID` (asserted by `muz-clap`).
pub const MUZ2_FX_PLUGIN_ID: &str = "com.plausiblyreliable.muz2.fx";

pub(crate) fn scale_bounds(scale: ParamScale) -> (f32, f32) {
    match scale {
        ParamScale::Linear { min, max } => (min, max),
        ParamScale::LogHz { min_hz, max_hz } => (min_hz, max_hz),
        ParamScale::Decibel { min_db, max_db } => (min_db, max_db),
        ParamScale::Stepped { steps } => (0.0, f32::from(steps.saturating_sub(1))),
        ParamScale::Boolean => (0.0, 1.0),
    }
}

/// Bounds advertised by `Muz2.clap` for a loaded parameter. Include both
/// the default and the saved value so neither is clamped on restore.
pub fn clap_parameter_range(spec: &ParamSpec, loaded: f32) -> (f64, f64) {
    let (min, max) = scale_bounds(spec.scale);
    (
        f64::from(min.min(loaded).min(spec.default_value)),
        f64::from(max.max(loaded).max(spec.default_value)),
    )
}

/// Device types with a native `muz-kernels` implementation: exactly the
/// built-in catalogue in `muz-types`, in catalogue order. Derived at compile
/// time, so it cannot drift from the catalogue.
pub const NATIVE_DEVICE_TYPE_IDS: [&str; BUILTIN_DEVICES.len()] = {
    let mut ids = [""; BUILTIN_DEVICES.len()];
    let mut i = 0;
    while i < ids.len() {
        ids[i] = BUILTIN_DEVICES[i].type_id;
        i += 1;
    }
    ids
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceStateError {
    BadMagic {
        found: u32,
    },
    UnsupportedVersion {
        found: u16,
    },
    Truncated,
    TrailingBytes,
    InvalidUtf8,
    InvalidBase64,
    Json {
        line: usize,
        column: usize,
    },
    NonFiniteParam {
        index: u16,
    },
    DuplicateParam {
        index: u16,
    },
    TooLarge,
    TypeMismatch {
        expected: String,
        found: String,
    },
    /// A parameter of a device type outside the built-in catalogue has no
    /// schema in [`DeviceState::param_specs`].
    MissingParamSpec {
        index: u16,
    },
    /// A built-in schema differs from the catalogue beyond a beat binding.
    BuiltinParamSpecs {
        type_id: String,
    },
}

impl fmt::Display for DeviceStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic { found } => {
                write!(f, "invalid device state header (found 0x{found:08x})")
            }
            Self::UnsupportedVersion { found } => {
                write!(f, "unsupported device state version {found}")
            }
            Self::Truncated => f.write_str("device state is truncated"),
            Self::TrailingBytes => f.write_str("device state has unexpected trailing bytes"),
            Self::InvalidUtf8 => f.write_str("device state contains invalid UTF-8"),
            Self::InvalidBase64 => f.write_str("device state contains invalid base64"),
            Self::Json { line, column } => {
                write!(
                    f,
                    "invalid JSON in device state at line {line}, column {column}"
                )
            }
            Self::NonFiniteParam { index } => {
                write!(f, "device state parameter {index} has a non-finite value")
            }
            Self::DuplicateParam { index } => {
                write!(f, "device state lists parameter {index} more than once")
            }
            Self::TooLarge => f.write_str("device state exceeds maximum size"),
            Self::TypeMismatch { expected, found } => {
                write!(
                    f,
                    "device state type mismatch: expected `{expected}`, found `{found}`"
                )
            }
            Self::MissingParamSpec { index } => {
                write!(
                    f,
                    "device state is missing parameter schema for index {index}"
                )
            }
            Self::BuiltinParamSpecs { type_id } => {
                write!(
                    f,
                    "built-in device `{type_id}` must not include custom parameter schemas"
                )
            }
        }
    }
}

impl std::error::Error for DeviceStateError {}

impl From<serde_json::Error> for DeviceStateError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json {
            line: e.line(),
            column: e.column(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceState {
    pub magic: u32,
    pub version: u16,
    pub type_id: String,
    /// `(parameter index, parameter id, value)`, ascending by index.
    pub params: Vec<(u16, String, f32)>,
    pub voice_mode: VoiceMode,
    pub patch: Option<PatchProgram>,
    pub asset_path: Option<String>,
    /// The parameter schemas (scale, automatable, default) of a device type
    /// outside the built-in catalogue, such as a patch, which `Muz2.clap`
    /// cannot look up. A built-in carries only its beat-bound controls.
    pub param_specs: Vec<ParamSpec>,
}

#[derive(Serialize, Deserialize)]
struct Tail {
    voice_mode: VoiceMode,
    patch: Option<PatchProgram>,
    asset_path: Option<String>,
    param_specs: Vec<ParamSpec>,
}

impl DeviceState {
    /// Captures the effective state of an instance: schema defaults overlaid
    /// with `param_values` (last write wins, as in `instantiate_kernel`).
    /// Non-finite values are ignored, matching kernel configuration.
    pub fn from_instance(instance: &DeviceInstanceSpec) -> Self {
        let mut params: BTreeMap<u16, (String, f32)> = instance
            .spec
            .params
            .iter()
            .filter(|p| p.default_value.is_finite())
            .map(|p| (p.index.0, (p.id.clone(), p.default_value)))
            .collect();
        for &(index, value) in &instance.param_values {
            if value.is_finite() {
                params.entry(index.0).or_default().1 = value;
            }
        }
        Self {
            magic: DEVICE_STATE_MAGIC,
            version: DEVICE_STATE_VERSION,
            type_id: instance.spec.type_id.clone(),
            params: params
                .into_iter()
                .map(|(index, (name, value))| (index, name, value))
                .collect(),
            voice_mode: instance.voice_mode.clone(),
            patch: instance.patch.clone(),
            asset_path: instance.asset_path.clone(),
            param_specs: if muz_types::builtin_device_spec(&instance.spec.type_id).is_some() {
                instance
                    .spec
                    .params
                    .iter()
                    .filter(|p| {
                        p.domain.time == muz_types::TimePolicy::Tempo
                            && p.domain.storage == muz_types::ParamUnit::Beats
                    })
                    .cloned()
                    .collect()
            } else {
                instance.spec.params.clone()
            },
        }
    }

    /// Applies this state to an instance of the same device type. `ParamIdx`
    /// is the parameter identity (as in `muz-rt` and `instantiate_kernel`);
    /// parameter ids in the state are descriptive only. The instance is
    /// untouched on error.
    pub fn apply_to_instance(
        &self,
        instance: &mut DeviceInstanceSpec,
    ) -> Result<(), DeviceStateError> {
        self.validate()?;
        if instance.spec.type_id != self.type_id {
            return Err(DeviceStateError::TypeMismatch {
                expected: instance.spec.type_id.clone(),
                found: self.type_id.clone(),
            });
        }
        if muz_types::builtin_device_spec(&self.type_id).is_some() {
            instance.spec = self.host_spec(false);
        }
        instance.param_values = self
            .params
            .iter()
            .map(|&(index, _, value)| (ParamIdx(index), value))
            .collect();
        instance.voice_mode = self.voice_mode.clone();
        instance.patch = self.patch.clone();
        instance.asset_path = self.asset_path.clone();
        Ok(())
    }

    pub fn validate(&self) -> Result<(), DeviceStateError> {
        if self.magic != DEVICE_STATE_MAGIC {
            return Err(DeviceStateError::BadMagic { found: self.magic });
        }
        if self.version != DEVICE_STATE_VERSION {
            return Err(DeviceStateError::UnsupportedVersion {
                found: self.version,
            });
        }
        let mut seen = BTreeSet::new();
        for &(index, _, value) in &self.params {
            if !value.is_finite() {
                return Err(DeviceStateError::NonFiniteParam { index });
            }
            if !seen.insert(index) {
                return Err(DeviceStateError::DuplicateParam { index });
            }
        }
        if let Some(base) = muz_types::builtin_device_spec(&self.type_id) {
            // Validate against the canonical slot, including identity, scale,
            // default and flags. A state file cannot invent a built-in schema.
            let mut bound = BTreeSet::new();
            if !self.param_specs.iter().all(|p| {
                bound.insert(p.index)
                    && base
                        .params
                        .iter()
                        .find(|s| s.index == p.index)
                        .and_then(|slot| slot.in_beats(p.default_value / slot.default_value))
                        .as_ref()
                        == Some(p)
            }) {
                return Err(DeviceStateError::BuiltinParamSpecs {
                    type_id: self.type_id.clone(),
                });
            }
            return Ok(());
        }
        let mut specified = BTreeSet::new();
        for spec in &self.param_specs {
            if !spec.default_value.is_finite() {
                return Err(DeviceStateError::NonFiniteParam {
                    index: spec.index.0,
                });
            }
            if !specified.insert(spec.index.0) {
                return Err(DeviceStateError::DuplicateParam {
                    index: spec.index.0,
                });
            }
        }
        if let Some(&index) = seen.difference(&specified).next() {
            return Err(DeviceStateError::MissingParamSpec { index });
        }
        Ok(())
    }

    pub fn to_json(&self) -> Result<String, DeviceStateError> {
        self.validate()?;
        Ok(serde_json::to_string(self)?)
    }

    pub fn from_json(json: &str) -> Result<Self, DeviceStateError> {
        let state: Self = serde_json::from_str(json)?;
        state.validate()?;
        Ok(state)
    }

    pub fn to_chunk(&self) -> Result<Vec<u8>, DeviceStateError> {
        self.validate()?;
        let mut out = Vec::new();
        out.extend_from_slice(&self.magic.to_le_bytes());
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        put_bytes(&mut out, self.type_id.as_bytes())?;
        put_len(&mut out, self.params.len())?;
        for (index, name, value) in &self.params {
            out.extend_from_slice(&index.to_le_bytes());
            put_bytes(&mut out, name.as_bytes())?;
            out.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        let tail = serde_json::to_vec(&Tail {
            voice_mode: self.voice_mode.clone(),
            patch: self.patch.clone(),
            asset_path: self.asset_path.clone(),
            param_specs: self.param_specs.clone(),
        })?;
        put_bytes(&mut out, &tail)?;
        Ok(out)
    }

    /// Decodes a chunk at the start of `bytes`, returning the consumed length so
    /// callers may append further sections (e.g. a DSP snapshot).
    pub fn from_chunk_prefix(bytes: &[u8]) -> Result<(Self, usize), DeviceStateError> {
        let mut r = Reader { bytes, pos: 0 };
        let magic = r.u32()?;
        if magic != DEVICE_STATE_MAGIC {
            return Err(DeviceStateError::BadMagic { found: magic });
        }
        let version = r.u16()?;
        if version != DEVICE_STATE_VERSION {
            return Err(DeviceStateError::UnsupportedVersion { found: version });
        }
        r.u16()?;
        let type_id = r.string()?;
        let count = r.u32()?;
        // Grow incrementally: `count` is untrusted until the bytes are present.
        let mut params = Vec::new();
        for _ in 0..count {
            let index = r.u16()?;
            let name = r.string()?;
            params.push((index, name, f32::from_bits(r.u32()?)));
        }
        let tail_len = r.u32()? as usize;
        let tail: Tail = serde_json::from_slice(r.take(tail_len)?)?;
        let state = Self {
            magic,
            version,
            type_id,
            params,
            voice_mode: tail.voice_mode,
            patch: tail.patch,
            asset_path: tail.asset_path,
            param_specs: tail.param_specs,
        };
        state.validate()?;
        Ok((state, r.pos))
    }

    pub fn from_chunk(bytes: &[u8]) -> Result<Self, DeviceStateError> {
        let (state, used) = Self::from_chunk_prefix(bytes)?;
        if used != bytes.len() {
            return Err(DeviceStateError::TrailingBytes);
        }
        Ok(state)
    }

    pub fn to_base64(&self) -> Result<String, DeviceStateError> {
        Ok(STANDARD.encode(self.to_chunk()?))
    }

    pub fn from_base64(text: &str) -> Result<Self, DeviceStateError> {
        let bytes = STANDARD
            .decode(text.trim())
            .map_err(|_| DeviceStateError::InvalidBase64)?;
        Self::from_chunk(&bytes)
    }

    /// See [`muz2_tuning_is_lane`].
    pub fn tuning_is_lane(&self) -> bool {
        muz2_tuning_is_lane(&self.type_id, self.patch.as_ref())
    }

    /// The device schema `Muz2.clap` hosts this state with: the catalogue
    /// schema of a built-in type; otherwise the state's own parameter
    /// schemas, which only a patch device can instantiate, with `instrument`
    /// picking the plugin kind's category. One definition for the plugin and
    /// the exporter, which reports host automation the plugin smooths.
    pub fn host_spec(&self, instrument: bool) -> DeviceSpec {
        if let Some(mut spec) = muz_types::builtin_device_spec(&self.type_id) {
            for binding in &self.param_specs {
                if let Some(slot) = spec.params.iter_mut().find(|s| s.index == binding.index) {
                    *slot = binding.clone();
                }
            }
            return spec;
        }
        let (category, audio_in_channels) = if instrument {
            (DeviceCategory::Instrument, 0)
        } else {
            (DeviceCategory::InsertFx, 2)
        };
        DeviceSpec {
            type_id: self.type_id.clone(),
            category,
            audio_in_channels,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: self.param_specs.clone(),
            supports_exact_checkpoint: false,
        }
    }
}

/// Pitch-wheel travel, in semitones each way, with which `Muz2.clap` reads
/// MIDI pitch bend until a host sets another with RPN 0 (the MIDI default).
/// A `DAWProject` bend beyond it on a native device is reported.
pub const MUZ2_PITCH_BEND_RANGE_SEMITONES: f32 = 2.0;

/// Controllers `Muz2.clap` reads as the registered-parameter protocol (RPN 0
/// sets its pitch-wheel range) instead of passing them to the device: data
/// entry, increment/decrement and the (N)RPN selectors.
pub const MUZ2_RESERVED_CONTROLLERS: [u8; 8] = [6, 38, 96, 97, 98, 99, 100, 101];

/// How `Muz2.clap` hands a CLAP tuning note expression to a native device:
/// as the `tuning` per-note expression lane when the device consumes that
/// lane (the samplers, the bowed string, patches that read it), otherwise as
/// an instant glide of the note's pitch, which is how the renderer plays tied
/// pitch changes. One definition for the plugin and the exporter.
pub fn muz2_tuning_is_lane(type_id: &str, patch: Option<&PatchProgram>) -> bool {
    let Some(tuning) = muz_score::expression_lane_slot("tuning") else {
        return false;
    };
    match patch {
        Some(program) => muz_kernels::patch_expression_lanes(program).contains(&tuning),
        None => muz_kernels::consumed_expression_lanes(type_id)
            .is_some_and(|lanes| lanes.contains(&tuning)),
    }
}

fn put_len(out: &mut Vec<u8>, len: usize) -> Result<(), DeviceStateError> {
    let len = u32::try_from(len).map_err(|_| DeviceStateError::TooLarge)?;
    out.extend_from_slice(&len.to_le_bytes());
    Ok(())
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), DeviceStateError> {
    put_len(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], DeviceStateError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(DeviceStateError::Truncated)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(DeviceStateError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DeviceStateError> {
        self.take(N)?
            .try_into()
            .map_err(|_| DeviceStateError::Truncated)
    }

    fn u16(&mut self) -> Result<u16, DeviceStateError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, DeviceStateError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn string(&mut self) -> Result<String, DeviceStateError> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| DeviceStateError::InvalidUtf8)
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "E_registry_tests.rs"]
mod E_registry_tests;
