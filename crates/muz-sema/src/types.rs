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

/// Canonical built-in `DeviceSpec` catalog aligned 1:1 with `muz-kernels::builtin_device_specs()`.
pub fn builtin_device_specs() -> Vec<DeviceSpec> {
    const DB: ParamScale = ParamScale::Decibel {
        min_db: -96.0,
        max_db: 24.0,
    };
    const HZ: ParamScale = ParamScale::LogHz {
        min_hz: 20.0,
        max_hz: 20_000.0,
    };
    let lin = |min: f32, max: f32| ParamScale::Linear { min, max };

    let studio_params = |waveform: f32, attack_s: f32, decay_s: f32, sustain: f32, cutoff_hz: f32, q: f32, fmode: f32, vib_st: f32| {
        vec![
            param(0, "gain_db", "gain_db", DB, -12.0),
            param(1, "cutoff_hz", "cutoff_hz", HZ, cutoff_hz),
            param(2, "resonance", "resonance", lin(0.1, 30.0), q),
            param(3, "waveform", "waveform", ParamScale::Stepped { steps: 5 }, waveform),
            param(4, "attack_s", "attack_s", lin(0.0, 10.0), attack_s),
            param(5, "decay_s", "decay_s", lin(0.0, 10.0), decay_s),
            param(6, "sustain", "sustain", lin(0.0, 1.0), sustain),
            param(7, "release_s", "release_s", lin(0.0, 20.0), 0.18),
            param(8, "drive", "drive", lin(0.0, 32.0), 1.0),
            param(9, "filter_mode", "filter_mode", ParamScale::Stepped { steps: 3 }, fmode),
            param(10, "vibrato_hz", "vibrato_hz", lin(0.0, 30.0), 5.0),
            param(11, "vibrato_semitones", "vibrato_semitones", lin(0.0, 2.0), vib_st),
        ]
    };

    let mk = |type_id: &str, category: DeviceCategory, sidechain: u8, params: Vec<ParamSpec>| DeviceSpec {
        type_id: type_id.to_owned(),
        category,
        audio_in_channels: if matches!(category, DeviceCategory::Instrument | DeviceCategory::VocalSynth) {
            0
        } else {
            2
        },
        audio_out_channels: 2,
        sidechain_in_channels: sidechain,
        params,
        supports_exact_checkpoint: true,
    };

    vec![
        mk("synth.studio", DeviceCategory::Instrument, 0, studio_params(0.0, 0.006, 0.12, 0.65, 3200.0, 0.707, 0.0, 0.06)),
        mk("synth.drums", DeviceCategory::Instrument, 0, vec![param(0, "gain_db", "gain_db", DB, -6.0)]),
        mk("sampler.clean_strat", DeviceCategory::Instrument, 0, studio_params(3.0, 0.001, 0.32, 0.03, 3200.0, 0.707, 0.0, 0.0)),
        mk("vocal.synth", DeviceCategory::VocalSynth, 0, studio_params(4.0, 0.006, 0.12, 0.65, 750.0, 4.0, 2.0, 0.06)),
        mk("fx.gain", DeviceCategory::InsertFx, 0, vec![param(0, "gain_db", "gain_db", DB, 0.0)]),
        mk("fx.hp", DeviceCategory::InsertFx, 0, vec![param(0, "cutoff_hz", "cutoff_hz", HZ, 1200.0), param(1, "q", "q", lin(0.1, 30.0), 0.707)]),
        mk("fx.lp", DeviceCategory::InsertFx, 0, vec![param(0, "cutoff_hz", "cutoff_hz", HZ, 1200.0), param(1, "q", "q", lin(0.1, 30.0), 0.707)]),
        mk("fx.bp", DeviceCategory::InsertFx, 0, vec![param(0, "cutoff_hz", "cutoff_hz", HZ, 1200.0), param(1, "q", "q", lin(0.1, 30.0), 0.707)]),
        mk("fx.comp", DeviceCategory::InsertFx, 2, vec![
            param(0, "threshold_db", "threshold_db", DB, -18.0),
            param(1, "ratio", "ratio", lin(1.0, 40.0), 4.0),
            param(2, "attack_ms", "attack_ms", lin(0.01, 500.0), 5.0),
            param(3, "release_ms", "release_ms", lin(0.01, 5000.0), 80.0),
            param(4, "makeup_db", "makeup_db", DB, 0.0),
        ]),
        mk("fx.amp_crunch", DeviceCategory::InsertFx, 0, vec![
            param(0, "drive", "drive", lin(0.0, 32.0), 3.0),
            param(1, "tone_hz", "tone_hz", HZ, 4500.0),
            param(2, "output_db", "output_db", DB, -6.0),
        ]),
        mk("bus.stereo", DeviceCategory::BusFx, 0, vec![
            param(0, "gain_db", "gain_db", DB, 0.0),
            param(1, "pan", "pan", lin(-1.0, 1.0), 0.0),
        ]),
        mk("sampler.sfz", DeviceCategory::Instrument, 0, vec![param(0, "gain_db", "gain_db", DB, 0.0)]),
        mk("sampler.dir", DeviceCategory::Instrument, 0, vec![param(0, "gain_db", "gain_db", DB, 0.0)]),
        mk("synth.waveguide", DeviceCategory::Instrument, 0, vec![
            param(0, "gain_db", "gain_db", DB, -12.0),
            param(1, "feedback", "feedback", lin(0.0, 1.0), 0.995),
            param(2, "damping", "damping", lin(0.0, 1.0), 0.18),
            param(3, "excitation", "excitation", ParamScale::Stepped { steps: 3 }, 0.0),
        ]),
        mk("fx.convolution", DeviceCategory::InsertFx, 0, vec![param(0, "mix", "mix", lin(0.0, 1.0), 1.0)]),
        mk("fx.reverb", DeviceCategory::InsertFx, 0, vec![
            param(0, "feedback", "feedback", lin(0.0, 1.0), 0.82),
            param(1, "damping", "damping", lin(0.0, 1.0), 0.35),
            param(2, "mix", "mix", lin(0.0, 1.0), 0.18),
        ]),
        mk("fx.delay", DeviceCategory::InsertFx, 0, vec![
            param(0, "time_s", "time_s", lin(0.0, 2.0), 0.25),
            param(1, "feedback", "feedback", lin(-1.0, 1.0), 0.35),
            param(2, "mix", "mix", lin(0.0, 1.0), 0.3),
        ]),
        mk("fx.eq", DeviceCategory::InsertFx, 0, vec![
            param(0, "frequency_hz", "frequency_hz", HZ, 1000.0),
            param(1, "q", "q", lin(0.1, 32.0), 0.707),
            param(2, "gain_db", "gain_db", DB, 0.0),
        ]),
        mk("fx.rack", DeviceCategory::InsertFx, 0, vec![param(0, "mix", "mix", lin(0.0, 1.0), 1.0)]),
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
        "sampler.sfz" => Some("sampler.sfz"),
        "sampler.dir" => Some("sampler.dir"),
        "synth.waveguide" | "waveguide" => Some("synth.waveguide"),
        "vocal.synth" => Some("vocal.synth"),
        "gain" | "fx.gain" => Some("fx.gain"),
        "hp" | "fx.hp" | "filter.hp" => Some("fx.hp"),
        "lp" | "fx.lp" | "filter.lp" => Some("fx.lp"),
        "bp" | "fx.bp" | "filter.bp" => Some("fx.bp"),
        "comp" | "fx.comp" | "limiter" => Some("fx.comp"),
        "amp.crunch" | "fx.amp_crunch" | "amp" => Some("fx.amp_crunch"),
        "conv" | "convolution" | "fx.convolution" => Some("fx.convolution"),
        "reverb" | "fx.reverb" => Some("fx.reverb"),
        "delay" | "fx.delay" => Some("fx.delay"),
        "eq" | "fx.eq" => Some("fx.eq"),
        "rack" | "fx.rack" => Some("fx.rack"),
        "bus.stereo" => Some("bus.stereo"),
        _ => None,
    }
}
