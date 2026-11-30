//! Static dimensional types, effect sets, and built-in `DeviceSpec` schemas.

use muz_syntax::{TypeRef, UnitSuffix};
use muz_types::{DeviceCategory, DeviceSpec, ParamIdx, ParamScale, ParamSpec};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DimType {
    ScoreTick,
    Seconds,
    Hz,
    Db,
    Ratio,
    Bpm,
    Semitones,
    Scalar,
    Signal,
    Stereo,
    Bool,
    String,
    Pitch,
    Device,
    List,
    Any,
}

impl fmt::Display for DimType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScoreTick => write!(f, "ScoreTick"),
            Self::Seconds => write!(f, "Seconds"),
            Self::Hz => write!(f, "Hz"),
            Self::Db => write!(f, "Db"),
            Self::Ratio => write!(f, "Ratio"),
            Self::Bpm => write!(f, "Bpm"),
            Self::Semitones => write!(f, "Semitones"),
            Self::Scalar => write!(f, "Scalar"),
            Self::Signal => write!(f, "Signal"),
            Self::Stereo => write!(f, "Stereo"),
            Self::Bool => write!(f, "Bool"),
            Self::String => write!(f, "String"),
            Self::Pitch => write!(f, "Pitch"),
            Self::Device => write!(f, "Device"),
            Self::List => write!(f, "List"),
            Self::Any => write!(f, "Any"),
        }
    }
}

impl DimType {
    pub fn from_unit(unit: UnitSuffix) -> Self {
        match unit {
            UnitSuffix::None => Self::Scalar,
            UnitSuffix::Hz | UnitSuffix::KHz => Self::Hz,
            UnitSuffix::Seconds | UnitSuffix::Millis => Self::Seconds,
            UnitSuffix::Db | UnitSuffix::DbTp | UnitSuffix::Lufs | UnitSuffix::Lu => Self::Db,
            UnitSuffix::Percent => Self::Ratio,
            UnitSuffix::Bpm => Self::Bpm,
            UnitSuffix::Semitones | UnitSuffix::Cents => Self::Semitones,
            UnitSuffix::Ticks | UnitSuffix::Beats => Self::ScoreTick,
        }
    }

    pub fn from_type_ref(tr: &TypeRef) -> Self {
        match tr.name.as_str() {
            "ScoreTick" | "Ticks" | "Beats" => Self::ScoreTick,
            "Seconds" | "Time" | "Duration" => Self::Seconds,
            "Freq" | "Hz" => Self::Hz,
            "Db" | "Gain" | "Level" => Self::Db,
            "Ratio" | "Percent" => Self::Ratio,
            "Bpm" | "Tempo" => Self::Bpm,
            "Semitones" | "Cents" | "Interval" => Self::Semitones,
            "Float" | "Int" | "Number" | "Scalar" => Self::Scalar,
            "Signal" | "Audio" => Self::Signal,
            "Stereo" => Self::Stereo,
            "Bool" => Self::Bool,
            "String" => Self::String,
            "Pitch" => Self::Pitch,
            "Instrument" | "Fx" | "Device" | "Modifier" => Self::Device,
            "FxChain" | "List" => Self::List,
            _ => Self::Any,
        }
    }

    /// True if `actual` can be assigned where `expected` is required (strictly no cross-dimension coercion).
    pub fn is_compatible_with(self, expected: Self) -> bool {
        if self == expected || expected == Self::Any || self == Self::Any {
            return true;
        }
        // Ratio (e.g. `65%`) and Scalar (`0.65`) are both dimensionless ratios.
        matches!(
            (self, expected),
            (Self::Ratio, Self::Scalar)
                | (Self::Scalar, Self::Ratio)
                | (Self::Signal, Self::Stereo)
        )
    }

    /// True if this is a physical dimension that never implicitly mixes with `Scalar` in addition.
    pub const fn is_physical_dimension(self) -> bool {
        matches!(
            self,
            Self::ScoreTick
                | Self::Seconds
                | Self::Hz
                | Self::Db
                | Self::Bpm
                | Self::Semitones
        )
    }
}

/// Converts a raw numeric literal with a `UnitSuffix` into its canonical base unit value:
/// - `Hz`: Hz (`kHz` * 1000)
/// - `Seconds`: seconds (`ms` / 1000)
/// - `Ratio`: `[0..1]` (`%` / 100)
/// - `Semitones`: semitones (`c` / 100)
/// - `ScoreTick`: ticks (`beats` * `CANONICAL_PPQ`)
/// - `Db`, `Bpm`, `Scalar`: unchanged
pub fn normalize_unit_value(value: f64, unit: UnitSuffix) -> f64 {
    match unit {
        UnitSuffix::KHz => value * 1000.0,
        UnitSuffix::Millis => value * 0.001,
        UnitSuffix::Percent => value * 0.01,
        UnitSuffix::Cents => value * 0.01,
        UnitSuffix::Beats => value * (muz_types::CANONICAL_PPQ as f64),
        _ => value,
    }
}

/// Checks dimensional validity of `+` / `-`. Never coerces across dimensions.
pub fn check_add_sub(lhs: DimType, rhs: DimType) -> Result<DimType, String> {
    if lhs == DimType::Any {
        return Ok(rhs);
    }
    if rhs == DimType::Any {
        return Ok(lhs);
    }
    if lhs == rhs {
        return Ok(lhs);
    }
    match (lhs, rhs) {
        (DimType::Scalar, DimType::Ratio) | (DimType::Ratio, DimType::Scalar) => Ok(DimType::Scalar),
        (DimType::Signal, DimType::Scalar) | (DimType::Scalar, DimType::Signal) => Ok(DimType::Signal),
        _ => Err(format!(
            "cannot add or subtract incompatible dimensions `{lhs}` and `{rhs}`"
        )),
    }
}

/// Checks dimensional validity of `*`.
pub fn check_mul(lhs: DimType, rhs: DimType) -> Result<DimType, String> {
    if lhs == DimType::Any {
        return Ok(rhs);
    }
    if rhs == DimType::Any {
        return Ok(lhs);
    }
    match (lhs, rhs) {
        (DimType::Scalar, d) | (d, DimType::Scalar) => Ok(d),
        (DimType::Ratio, d) | (d, DimType::Ratio) => Ok(d),
        // Audio/LFO signal modulating a physical parameter (e.g. `lfo * 180Hz`)
        (DimType::Signal, d) | (d, DimType::Signal) => Ok(d),
        (DimType::Stereo, DimType::Stereo) => Ok(DimType::Stereo),
        _ => Err(format!(
            "cannot multiply incompatible dimensions `{lhs}` and `{rhs}`"
        )),
    }
}

/// Checks dimensional validity of `/`.
pub fn check_div(lhs: DimType, rhs: DimType) -> Result<DimType, String> {
    if lhs == DimType::Any || rhs == DimType::Any {
        return Ok(DimType::Any);
    }
    if lhs == rhs && lhs.is_physical_dimension() {
        return Ok(DimType::Scalar);
    }
    match (lhs, rhs) {
        (d, DimType::Scalar) | (d, DimType::Ratio) => Ok(d),
        (DimType::Signal, DimType::Signal) => Ok(DimType::Signal),
        _ => Err(format!(
            "cannot divide incompatible dimensions `{lhs}` by `{rhs}`"
        )),
    }
}

/// Static effect set inferred for declarations and functions (`pure`, `asset`, `seed`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EffectSet {
    pub uses_asset: bool,
    pub uses_seed: bool,
}

impl EffectSet {
    pub const PURE: Self = Self {
        uses_asset: false,
        uses_seed: false,
    };

    pub const fn is_pure(self) -> bool {
        !self.uses_asset && !self.uses_seed
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            uses_asset: self.uses_asset || other.uses_asset,
            uses_seed: self.uses_seed || other.uses_seed,
        }
    }
}

/// Canonical built-in `DeviceSpec` catalog aligned with `muz-kernels` Stream 1B.
pub fn builtin_device_specs() -> Vec<DeviceSpec> {
    vec![
        DeviceSpec {
            type_id: "synth.studio".to_owned(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "cutoff", "Cutoff", ParamScale::LogHz { min_hz: 20.0, max_hz: 20_000.0 }, 2400.0),
                param(1, "q", "Resonance", ParamScale::Linear { min: 0.1, max: 10.0 }, 0.7),
                param(2, "attack", "Attack", ParamScale::Linear { min: 0.001, max: 5.0 }, 0.01),
                param(3, "decay", "Decay", ParamScale::Linear { min: 0.001, max: 5.0 }, 0.2),
                param(4, "sustain", "Sustain", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.7),
                param(5, "release", "Release", ParamScale::Linear { min: 0.001, max: 5.0 }, 0.25),
                param(6, "gain", "Gain", ParamScale::Decibel { min_db: -60.0, max_db: 12.0 }, 0.0),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "synth.drums".to_owned(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "gain", "Gain", ParamScale::Decibel { min_db: -60.0, max_db: 12.0 }, 0.0),
                param(1, "tone", "Tone", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.5),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "sampler.clean_strat".to_owned(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "gain", "Gain", ParamScale::Decibel { min_db: -60.0, max_db: 12.0 }, 0.0),
                param(1, "tone", "Tone", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.65),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "sampler.sfz".to_owned(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "gain", "Gain", ParamScale::Decibel { min_db: -60.0, max_db: 12.0 }, 0.0),
                param(1, "cutoff", "Cutoff", ParamScale::LogHz { min_hz: 20.0, max_hz: 20_000.0 }, 18_000.0),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "vocal.synth".to_owned(),
            category: DeviceCategory::VocalSynth,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "gain", "Gain", ParamScale::Decibel { min_db: -60.0, max_db: 12.0 }, 0.0),
                param(1, "breathiness", "Breathiness", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.2),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "fx.gain".to_owned(),
            category: DeviceCategory::InsertFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "gain", "Gain", ParamScale::Decibel { min_db: -60.0, max_db: 24.0 }, 0.0),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "fx.hp".to_owned(),
            category: DeviceCategory::InsertFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "cutoff", "Cutoff", ParamScale::LogHz { min_hz: 20.0, max_hz: 20_000.0 }, 80.0),
                param(1, "q", "Q", ParamScale::Linear { min: 0.1, max: 10.0 }, 0.707),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "fx.lp".to_owned(),
            category: DeviceCategory::InsertFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "cutoff", "Cutoff", ParamScale::LogHz { min_hz: 20.0, max_hz: 20_000.0 }, 8000.0),
                param(1, "q", "Q", ParamScale::Linear { min: 0.1, max: 10.0 }, 0.707),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "fx.bp".to_owned(),
            category: DeviceCategory::InsertFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "cutoff", "Cutoff", ParamScale::LogHz { min_hz: 20.0, max_hz: 20_000.0 }, 1000.0),
                param(1, "q", "Q", ParamScale::Linear { min: 0.1, max: 10.0 }, 1.0),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "fx.comp".to_owned(),
            category: DeviceCategory::InsertFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 2,
            params: vec![
                param(0, "thresh", "Threshold", ParamScale::Decibel { min_db: -60.0, max_db: 0.0 }, -18.0),
                param(1, "ratio", "Ratio", ParamScale::Linear { min: 1.0, max: 20.0 }, 3.0),
                param(2, "attack", "Attack", ParamScale::Linear { min: 0.0005, max: 0.2 }, 0.01),
                param(3, "release", "Release", ParamScale::Linear { min: 0.01, max: 1.0 }, 0.12),
                param(4, "makeup", "Makeup", ParamScale::Decibel { min_db: -12.0, max_db: 24.0 }, 0.0),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "fx.amp_crunch".to_owned(),
            category: DeviceCategory::InsertFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "gain", "Gain", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.4),
                param(1, "tone", "Tone", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.55),
                param(2, "level", "Level", ParamScale::Decibel { min_db: -24.0, max_db: 12.0 }, 0.0),
            ],
            supports_exact_checkpoint: true,
        },
        DeviceSpec {
            type_id: "bus.stereo".to_owned(),
            category: DeviceCategory::BusFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![
                param(0, "gain", "Gain", ParamScale::Decibel { min_db: -60.0, max_db: 12.0 }, 0.0),
            ],
            supports_exact_checkpoint: true,
        },
    ]
}

fn param(index: u16, id: &str, label: &str, scale: ParamScale, default_value: f32) -> ParamSpec {
    ParamSpec {
        index: ParamIdx(index),
        id: id.to_owned(),
        label: label.to_owned(),
        scale,
        default_value,
        automatable: true,
        per_voice: false,
    }
}

/// Maps `.mz` surface device call names to canonical `DeviceSpec.type_id`.
pub fn resolve_builtin_type_id(surface_name: &str) -> Option<&'static str> {
    match surface_name {
        "synth.studio" | "studio_synth" | "synth" => Some("synth.studio"),
        "synth.drums" | "drums.kit" | "drum_synth" => Some("synth.drums"),
        "sampler.clean_strat" => Some("sampler.clean_strat"),
        "sampler.sfz" | "sampler.dir" => Some("sampler.sfz"),
        "vocal.synth" => Some("vocal.synth"),
        "gain" | "fx.gain" => Some("fx.gain"),
        "hp" | "fx.hp" | "filter.hp" => Some("fx.hp"),
        "lp" | "fx.lp" | "filter.lp" => Some("fx.lp"),
        "bp" | "fx.bp" | "filter.bp" => Some("fx.bp"),
        "comp" | "fx.comp" | "limiter" => Some("fx.comp"),
        "amp.crunch" | "fx.amp_crunch" | "amp" => Some("fx.amp_crunch"),
        "bus.stereo" => Some("bus.stereo"),
        _ => None,
    }
}
