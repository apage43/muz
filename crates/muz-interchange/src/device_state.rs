//! Single-source device state shared by `DAWProject` `<ClapPlugin>` state files
//! and the `Muz2.clap` `clap_plugin_state` stream.
//!
//! Binary chunk layout (little-endian):
//!
//! ```text
//! u32 magic "MZDS" | u16 version | u16 reserved (0)
//! str type_id
//! u32 param_count | param_count * (u16 index, str name, u32 f32_bits)
//! u32 tail_len | tail_len bytes of JSON (voice_mode, patch, asset_path)
//! str = u32 byte_len + UTF-8
//! ```

use base64::{Engine as _, engine::general_purpose::STANDARD};
use muz_types::{DeviceInstanceSpec, ParamIdx, PatchProgram, VoiceMode};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub const DEVICE_STATE_MAGIC: u32 = u32::from_le_bytes(*b"MZDS");
pub const DEVICE_STATE_VERSION: u16 = 1;

/// Must equal `muz_clap::MUZ2_CLAP_INSTRUMENT_ID` (asserted by `muz-clap`).
pub const MUZ2_INSTRUMENT_PLUGIN_ID: &str = "com.plausiblyreliable.muz2.instrument";
/// Must equal `muz_clap::MUZ2_CLAP_FX_ID` (asserted by `muz-clap`).
pub const MUZ2_FX_PLUGIN_ID: &str = "com.plausiblyreliable.muz2.fx";

/// Device types with a native `muz-kernels` implementation. `muz-clap` asserts
/// this list matches `muz_kernels::builtin_device_specs()`.
pub const NATIVE_DEVICE_TYPE_IDS: [&str; 40] = [
    "synth.studio",
    "synth.drums",
    "sampler.clean_strat",
    "vocal.synth",
    "fx.gain",
    "fx.hp",
    "fx.lp",
    "fx.bp",
    "fx.comp",
    "fx.amp_crunch",
    "bus.stereo",
    "sampler.sfz",
    "sampler.dir",
    "synth.waveguide",
    "fx.convolution",
    "fx.reverb",
    "fx.delay",
    "fx.eq",
    "fx.rack",
    "synth.kit",
    "sampler.zones",
    "fx.limiter",
    "fx.chorus",
    "fx.allpass",
    "fx.pitch_shift",
    "fx.sympathetic",
    "fx.granular",
    "fx.stereo",
    "fx.drive",
    "fx.tape",
    "fx.spring",
    "fx.rotary",
    "fx.envelope_filter",
    "fx.bitcrusher",
    "fx.dynamic_eq",
    "fx.transient",
    "fx.morph_filter",
    "fx.freq_shift",
    "fx.stutter",
    "fx.gate",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceStateError {
    BadMagic { found: u32 },
    UnsupportedVersion { found: u16 },
    Truncated,
    TrailingBytes,
    InvalidUtf8,
    InvalidBase64,
    Json { line: usize, column: usize },
    NonFiniteParam { index: u16 },
    DuplicateParam { index: u16 },
    TooLarge,
    TypeMismatch { expected: String, found: String },
}

impl fmt::Display for DeviceStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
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
}

#[derive(Serialize, Deserialize)]
struct Tail {
    voice_mode: VoiceMode,
    patch: Option<PatchProgram>,
    asset_path: Option<String>,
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
