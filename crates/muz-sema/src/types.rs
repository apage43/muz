//! Static dimensional types, effect sets, and built-in `DeviceSpec` schemas.

use muz_syntax::{TypeRef, UnitSuffix};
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
    Record,
    Pattern,
    Curve,
    Fn,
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
            Self::Record => write!(f, "Record"),
            Self::Pattern => write!(f, "Pattern"),
            Self::Curve => write!(f, "Curve"),
            Self::Fn => write!(f, "Fn"),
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
            "FxChain" | "List" | "Array" => Self::List,
            "Record" | "Map" => Self::Record,
            "Pattern" => Self::Pattern,
            "Curve" => Self::Curve,
            "Fn" => Self::Fn,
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
            Self::ScoreTick | Self::Seconds | Self::Hz | Self::Db | Self::Bpm | Self::Semitones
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
    match (lhs, rhs) {
        // An interval transposes a pitch; otherwise a pitch used as a number is its
        // MIDI note number, a plain number (`c4 - 45`, `a4 - c4`).
        (DimType::Pitch, DimType::Semitones) | (DimType::Semitones, DimType::Pitch) => {
            return Ok(DimType::Pitch);
        }
        (DimType::Pitch, DimType::Pitch)
        | (DimType::Pitch, DimType::Scalar)
        | (DimType::Scalar, DimType::Pitch) => return Ok(DimType::Scalar),
        _ => {}
    }
    if lhs == rhs {
        return Ok(lhs);
    }
    match (lhs, rhs) {
        (DimType::Scalar, DimType::Ratio) | (DimType::Ratio, DimType::Scalar) => {
            Ok(DimType::Scalar)
        }
        (DimType::Signal, DimType::Scalar)
        | (DimType::Scalar, DimType::Signal)
        | (DimType::Signal, DimType::Ratio)
        | (DimType::Ratio, DimType::Signal) => Ok(DimType::Signal),
        _ => Err(format!(
            "cannot add or subtract incompatible dimensions `{lhs}` and `{rhs}`"
        )),
    }
}

/// A pitch read as a number (its MIDI note number) by `*` and `/`.
const fn pitch_as_number(d: DimType) -> DimType {
    match d {
        DimType::Pitch => DimType::Scalar,
        other => other,
    }
}

/// Checks dimensional validity of `*`.
pub fn check_mul(lhs: DimType, rhs: DimType) -> Result<DimType, String> {
    let (lhs, rhs) = (pitch_as_number(lhs), pitch_as_number(rhs));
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
        (DimType::Hz, DimType::Seconds) | (DimType::Seconds, DimType::Hz) => Ok(DimType::Scalar),
        (DimType::Stereo, DimType::Stereo) => Ok(DimType::Stereo),
        _ => Err(format!(
            "cannot multiply incompatible dimensions `{lhs}` and `{rhs}`"
        )),
    }
}

/// Checks dimensional validity of `/`.
pub fn check_div(lhs: DimType, rhs: DimType) -> Result<DimType, String> {
    let (lhs, rhs) = (pitch_as_number(lhs), pitch_as_number(rhs));
    if lhs == DimType::Any || rhs == DimType::Any {
        return Ok(DimType::Any);
    }
    if lhs == rhs && lhs.is_physical_dimension() {
        return Ok(DimType::Scalar);
    }
    match (lhs, rhs) {
        (d, DimType::Scalar) | (d, DimType::Ratio) => Ok(d),
        (DimType::Scalar, DimType::Hz) | (DimType::Signal, DimType::Hz) => Ok(DimType::Seconds),
        (DimType::Scalar, DimType::Seconds) | (DimType::Signal, DimType::Seconds) => {
            Ok(DimType::Hz)
        }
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

/// The built-in device catalogue lives in `muz-types`; re-exported here so the
/// compiler and type checker read the same table as the runtime.
pub use muz_types::builtin_device_specs;

/// Short `.mz` surface names for built-in devices, as `(alias, type_id)`.
/// Every canonical `type_id` in the catalogue is also accepted as written.
pub const DEVICE_ALIASES: &[(&str, &str)] = &[
    ("studio_synth", "synth.studio"),
    ("synth", "synth.studio"),
    ("drums.kit", "synth.drums"),
    ("drum_synth", "synth.drums"),
    ("kit", "synth.kit"),
    ("waveguide", "synth.waveguide"),
    ("string_instrument", "synth.string_instrument"),
    ("gain", "fx.gain"),
    ("hp", "fx.hp"),
    ("filter.hp", "fx.hp"),
    ("lp", "fx.lp"),
    ("filter.lp", "fx.lp"),
    ("bp", "fx.bp"),
    ("filter.bp", "fx.bp"),
    ("comp", "fx.comp"),
    ("amp.crunch", "fx.amp_crunch"),
    ("amp", "fx.amp_crunch"),
    ("conv", "fx.convolution"),
    ("convolution", "fx.convolution"),
    ("reverb", "fx.reverb"),
    ("stage", "fx.stage"),
    ("delay", "fx.delay"),
    ("eq", "fx.eq"),
    ("rack", "fx.rack"),
    ("limiter", "fx.limiter"),
    ("chorus", "fx.chorus"),
    ("flanger", "fx.chorus"),
    ("allpass", "fx.allpass"),
    ("pitch_shift", "fx.pitch_shift"),
    ("sympathetic", "fx.sympathetic"),
    ("granular", "fx.granular"),
    ("stereo", "fx.stereo"),
    ("drive", "fx.drive"),
    ("tape", "fx.tape"),
    ("spring", "fx.spring"),
    ("rotary", "fx.rotary"),
    ("envelope_filter", "fx.envelope_filter"),
    ("bitcrusher", "fx.bitcrusher"),
    ("dynamic_eq", "fx.dynamic_eq"),
    ("transient", "fx.transient"),
    ("morph_filter", "fx.morph_filter"),
    ("freq_shift", "fx.freq_shift"),
    ("stutter", "fx.stutter"),
    ("noise_gate", "fx.gate"),
];

/// Maps `.mz` surface device call names to canonical `DeviceSpec.type_id`.
pub fn resolve_builtin_type_id(surface_name: &str) -> Option<&'static str> {
    if let Some(device) = muz_types::builtin_device(surface_name) {
        return Some(device.type_id);
    }
    DEVICE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == surface_name)
        .map(|&(_, type_id)| type_id)
}

#[cfg(test)]
#[allow(non_snake_case)]
mod E_registry_tests {
    use super::*;

    #[test]
    fn every_canonical_id_resolves_to_itself() {
        for id in muz_types::builtin_device_type_ids() {
            assert_eq!(resolve_builtin_type_id(id), Some(id));
        }
        assert_eq!(resolve_builtin_type_id("fx.nonexistent"), None);
    }

    #[test]
    fn every_alias_names_a_catalogue_device_and_shadows_none() {
        for &(alias, type_id) in DEVICE_ALIASES {
            assert!(
                muz_types::is_builtin_device(type_id),
                "alias `{alias}` points at unknown device `{type_id}`"
            );
            assert!(
                !muz_types::is_builtin_device(alias),
                "alias `{alias}` shadows a canonical id"
            );
            assert_eq!(resolve_builtin_type_id(alias), Some(type_id));
        }
    }

    #[test]
    fn compiler_catalogue_is_the_shared_catalogue() {
        assert_eq!(builtin_device_specs(), muz_types::builtin_device_specs());
    }
}
