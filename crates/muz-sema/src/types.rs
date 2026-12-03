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
        (DimType::Signal, DimType::Scalar)
        | (DimType::Scalar, DimType::Signal)
        | (DimType::Signal, DimType::Ratio)
        | (DimType::Ratio, DimType::Signal) => Ok(DimType::Signal),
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
        (DimType::Hz, DimType::Seconds) | (DimType::Seconds, DimType::Hz) => Ok(DimType::Scalar),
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
        (DimType::Scalar, DimType::Hz) | (DimType::Signal, DimType::Hz) => Ok(DimType::Seconds),
        (DimType::Scalar, DimType::Seconds) | (DimType::Signal, DimType::Seconds) => Ok(DimType::Hz),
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
        // Existing 19 canonical devices (exact ParamIdx order preserved + parity params appended)
        mk("synth.studio", DeviceCategory::Instrument, 0, studio_params(0.0, 0.006, 0.12, 0.65, 3200.0, 0.707, 0.0, 0.06)),
        mk("synth.drums", DeviceCategory::Instrument, 0, vec![param(0, "gain_db", "gain_db", DB, -6.0)]),
        mk("sampler.clean_strat", DeviceCategory::Instrument, 0, studio_params(3.0, 0.001, 0.32, 0.03, 3200.0, 0.707, 0.0, 0.0)),
        mk("vocal.synth", DeviceCategory::VocalSynth, 0, studio_params(4.0, 0.006, 0.12, 0.65, 750.0, 4.0, 2.0, 0.06)),
        mk("fx.gain", DeviceCategory::InsertFx, 0, vec![
            param(0, "gain_db", "gain_db", DB, 0.0),
            param(1, "invert", "invert", ParamScale::Boolean, 0.0),
        ]),
        mk("fx.hp", DeviceCategory::InsertFx, 0, vec![
            param(0, "cutoff_hz", "cutoff_hz", HZ, 1200.0),
            param(1, "q", "q", lin(0.1, 30.0), 0.707),
        ]),
        mk("fx.lp", DeviceCategory::InsertFx, 0, vec![
            param(0, "cutoff_hz", "cutoff_hz", HZ, 1200.0),
            param(1, "q", "q", lin(0.1, 30.0), 0.707),
        ]),
        mk("fx.bp", DeviceCategory::InsertFx, 0, vec![
            param(0, "cutoff_hz", "cutoff_hz", HZ, 1200.0),
            param(1, "q", "q", lin(0.1, 30.0), 0.707),
        ]),
        mk("fx.comp", DeviceCategory::InsertFx, 2, vec![
            param(0, "threshold_db", "threshold_db", DB, -18.0),
            param(1, "ratio", "ratio", lin(1.0, 40.0), 4.0),
            param(2, "attack_ms", "attack_ms", lin(0.01, 500.0), 5.0),
            param(3, "release_ms", "release_ms", lin(0.01, 5000.0), 80.0),
            param(4, "makeup_db", "makeup_db", DB, 0.0),
            param(5, "upward", "upward", ParamScale::Boolean, 0.0),
            param(6, "upward_threshold_db", "upward_threshold_db", DB, -36.0),
            param(7, "upward_ratio", "upward_ratio", lin(1.0, 20.0), 4.0),
            param(8, "knee_db", "knee_db", lin(0.0, 24.0), 0.0),
            param(9, "mix", "mix", lin(0.0, 1.0), 1.0),
            param(10, "max_up_db", "max_up_db", lin(0.0, 36.0), 18.0),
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
        mk("sampler.sfz", DeviceCategory::Instrument, 0, vec![
            param(0, "gain_db", "gain_db", DB, 0.0),
            param(1, "pan", "pan", lin(-1.0, 1.0), 0.0),
        ]),
        mk("sampler.dir", DeviceCategory::Instrument, 0, vec![param(0, "gain_db", "gain_db", DB, 0.0)]),
        mk("synth.waveguide", DeviceCategory::Instrument, 0, vec![
            param(0, "gain_db", "gain_db", DB, -12.0),
            param(1, "feedback", "feedback", lin(0.0, 1.0), 0.995),
            param(2, "damping", "damping", lin(0.0, 1.0), 0.18),
            param(3, "excitation", "excitation", ParamScale::Stepped { steps: 3 }, 0.0),
        ]),
        mk("synth.bowed_string", DeviceCategory::Instrument, 0, vec![
            param(0, "gain_db", "gain_db", DB, 0.0),
            param(1, "family", "family", ParamScale::Stepped { steps: 4 }, 0.0),
            param(2, "articulation", "articulation", ParamScale::Stepped { steps: 6 }, 0.0),
            param(3, "bow_force", "bow_force", lin(0.0, 2.0), 1.0),
            param(4, "bow_speed", "bow_speed", lin(0.0, 2.0), 1.0),
            param(5, "bow_pos", "bow_pos", lin(0.04, 0.28), 0.125),
            param(6, "rosin", "rosin", lin(0.0, 1.0), 0.28),
            param(7, "brightness", "brightness", HZ, 4800.0),
            param(8, "vibrato_depth", "vibrato_depth", lin(0.0, 1.2), 0.45),
            param(9, "vibrato_rate", "vibrato_rate", lin(2.0, 9.0), 5.4),
            param(10, "mute", "mute", lin(0.0, 1.0), 0.0),
            param(11, "ensemble_size", "ensemble_size", lin(1.0, 16.0), 1.0),
            param(12, "ensemble_spread", "ensemble_spread", lin(0.0, 1.0), 0.55),
            param(13, "ensemble_detune", "ensemble_detune", lin(0.0, 30.0), 6.5),
            param(14, "ensemble_timing_ms", "ensemble_timing_ms", lin(0.0, 50.0), 12.0),
            param(15, "body_mix", "body_mix", lin(0.0, 1.0), 0.85),
            param(16, "seed", "seed", lin(0.0, 10000.0), 1.0),
            param(17, "glide_ms", "glide_ms", lin(0.0, 500.0), 55.0),
        ]),
        mk("fx.convolution", DeviceCategory::InsertFx, 0, vec![
            param(0, "mix", "mix", lin(0.0, 1.0), 1.0),
            param(1, "gain_db", "gain_db", DB, 0.0),
        ]),
        mk("fx.reverb", DeviceCategory::InsertFx, 0, vec![
            param(0, "feedback", "feedback", lin(0.0, 1.0), 0.82),
            param(1, "damping", "damping", lin(0.0, 1.0), 0.35),
            param(2, "mix", "mix", lin(0.0, 1.0), 0.18),
            param(3, "size", "size", lin(0.25, 2.5), 1.0),
            param(4, "pre_delay_ms", "pre_delay_ms", lin(0.0, 500.0), 0.0),
            param(5, "early", "early", lin(0.0, 1.0), 0.0),
            param(6, "early_ms", "early_ms", lin(1.0, 100.0), 40.0),
        ]),
        mk("fx.stage", DeviceCategory::InsertFx, 0, vec![
            param(0, "stage_x", "stage_x", lin(-1.0, 1.0), 0.0),
            param(1, "stage_y", "stage_y", lin(0.0, 1.0), 0.30),
            param(2, "room_size", "room_size", lin(0.5, 2.0), 1.0),
            param(3, "spot_mix", "spot_mix", lin(0.0, 1.0), 0.42),
            param(4, "tree_mix", "tree_mix", lin(0.0, 1.0), 0.62),
            param(5, "outrigger_mix", "outrigger_mix", lin(0.0, 1.0), 0.38),
            param(6, "early_mix", "early_mix", lin(0.0, 1.0), 0.36),
            param(7, "hall_mix", "hall_mix", lin(0.0, 1.0), 0.0),
            param(8, "rt60_s", "rt60_s", lin(0.4, 6.0), 2.2),
            param(9, "damping", "damping", lin(0.0, 1.0), 0.45),
            param(10, "width", "width", lin(0.0, 1.5), 1.0),
            param(11, "gain_db", "gain_db", DB, 0.0),
        ]),
        mk("fx.delay", DeviceCategory::InsertFx, 0, vec![
            param(0, "time_s", "time_s", lin(0.0, 2.0), 0.25),
            param(1, "feedback", "feedback", lin(-1.0, 1.0), 0.35),
            param(2, "mix", "mix", lin(0.0, 1.0), 0.3),
            param(3, "ping_pong", "ping_pong", ParamScale::Boolean, 0.0),
            param(4, "damping", "damping", lin(0.0, 1.0), 0.0),
        ]),
        mk("fx.eq", DeviceCategory::InsertFx, 0, vec![
            param(0, "frequency_hz", "frequency_hz", HZ, 1000.0),
            param(1, "q", "q", lin(0.1, 32.0), 0.707),
            param(2, "gain_db", "gain_db", DB, 0.0),
            param(3, "mode", "mode", ParamScale::Stepped { steps: 4 }, 0.0),
        ]),
        mk("fx.rack", DeviceCategory::InsertFx, 0, vec![
            param(0, "mix", "mix", lin(0.0, 1.0), 1.0),
            param(1, "gain_db", "gain_db", DB, 0.0),
        ]),
        // 21 parity canonical devices (synchronized 1:1 with #50)
        mk("sampler.zones", DeviceCategory::Instrument, 0, vec![
            param(0, "gain_db", "gain_db", DB, 0.0),
            param(1, "pan", "pan", lin(-1.0, 1.0), 0.0),
            param(2, "release_s", "release_s", lin(0.0, 20.0), 0.035),
            param(3, "velocity_track", "velocity_track", lin(0.0, 2.0), 1.0),
            param(4, "attack_ms", "attack_ms", lin(0.0, 500.0), 2.0),
        ]),
        mk("synth.kit", DeviceCategory::Instrument, 0, vec![
            param(0, "gain_db", "gain_db", DB, 0.0),
            param(1, "pan", "pan", lin(-1.0, 1.0), 0.0),
        ]),
        mk("fx.limiter", DeviceCategory::InsertFx, 0, vec![
            param(0, "ceiling_db", "ceiling_db", DB, -1.0),
            param(1, "release_ms", "release_ms", lin(1.0, 2000.0), 60.0),
            param(2, "lookahead_ms", "lookahead_ms", lin(0.0, 20.0), 2.0),
            param(3, "gain_db", "gain_db", DB, 0.0),
        ]),
        mk("fx.chorus", DeviceCategory::InsertFx, 0, vec![
            param(0, "rate_hz", "rate_hz", lin(0.01, 20.0), 0.4),
            param(1, "depth_ms", "depth_ms", lin(0.0, 40.0), 5.0),
            param(2, "delay_ms", "delay_ms", lin(0.0, 60.0), 18.0),
            param(3, "feedback", "feedback", lin(-0.95, 0.95), 0.0),
            param(4, "voices", "voices", ParamScale::Stepped { steps: 8 }, 1.0),
            param(5, "spread", "spread", lin(0.0, 1.0), 0.5),
            param(6, "mix", "mix", lin(0.0, 1.0), 0.3),
        ]),
        mk("fx.allpass", DeviceCategory::InsertFx, 0, vec![
            param(0, "frequency_hz", "frequency_hz", HZ, 800.0),
            param(1, "stages", "stages", lin(1.0, 32.0), 4.0),
            param(2, "feedback", "feedback", lin(-0.98, 0.98), 0.5),
            param(3, "mix", "mix", lin(0.0, 1.0), 0.5),
            param(4, "pinch", "pinch", lin(-4.0, 4.0), 0.0),
        ]),
        mk("fx.pitch_shift", DeviceCategory::InsertFx, 0, vec![
            param(0, "semitones", "semitones", lin(-24.0, 24.0), 0.0),
            param(1, "cents", "cents", lin(-100.0, 100.0), 0.0),
            param(2, "window_ms", "window_ms", lin(5.0, 200.0), 40.0),
            param(3, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.sympathetic", DeviceCategory::InsertFx, 0, vec![
            param(0, "decay_s", "decay_s", lin(0.05, 12.0), 1.5),
            param(1, "damping", "damping", lin(0.0, 1.0), 0.35),
            param(2, "mix", "mix", lin(0.0, 1.0), 0.25),
            param(3, "gain_db", "gain_db", DB, 0.0),
        ]),
        mk("fx.granular", DeviceCategory::InsertFx, 0, vec![
            param(0, "grain_ms", "grain_ms", lin(5.0, 500.0), 80.0),
            param(1, "density", "density", lin(1.0, 64.0), 12.0),
            param(2, "pitch_st", "pitch_st", lin(-24.0, 24.0), 0.0),
            param(3, "spray", "spray", lin(0.0, 1.0), 0.25),
            param(4, "freeze", "freeze", ParamScale::Boolean, 0.0),
            param(5, "mix", "mix", lin(0.0, 1.0), 0.5),
        ]),
        mk("fx.stereo", DeviceCategory::InsertFx, 0, vec![
            param(0, "width", "width", lin(0.0, 2.0), 1.0),
            param(1, "haas_ms", "haas_ms", lin(0.0, 30.0), 0.0),
            param(2, "mono_below_hz", "mono_below_hz", lin(0.0, 500.0), 0.0),
            param(3, "pan", "pan", lin(-1.0, 1.0), 0.0),
        ]),
        mk("fx.drive", DeviceCategory::InsertFx, 0, vec![
            param(0, "drive", "drive", lin(0.0, 36.0), 3.0),
            param(1, "mode", "mode", ParamScale::Stepped { steps: 4 }, 0.0),
            param(2, "tone_hz", "tone_hz", HZ, 6000.0),
            param(3, "asymmetry", "asymmetry", lin(-1.0, 1.0), 0.0),
            param(4, "mix", "mix", lin(0.0, 1.0), 1.0),
            param(5, "output_db", "output_db", DB, 0.0),
            ParamSpec { automatable: false, ..param(6, "oversample", "oversample", lin(1.0, 4.0), 2.0) },
        ]),
        mk("fx.tape", DeviceCategory::InsertFx, 0, vec![
            param(0, "drive", "drive", lin(0.0, 1.0), 0.35),
            param(1, "wow_hz", "wow_hz", lin(0.05, 4.0), 0.6),
            param(2, "wow_depth", "wow_depth", lin(0.0, 1.0), 0.15),
            param(3, "flutter_hz", "flutter_hz", lin(2.0, 20.0), 6.0),
            param(4, "flutter_depth", "flutter_depth", lin(0.0, 1.0), 0.08),
            param(5, "hiss_db", "hiss_db", DB, -60.0),
            param(6, "tone_hz", "tone_hz", HZ, 12000.0),
            param(7, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.spring", DeviceCategory::InsertFx, 0, vec![
            param(0, "decay", "decay", lin(0.0, 1.0), 0.65),
            param(1, "boing", "boing", lin(0.0, 1.0), 0.3),
            param(2, "damping", "damping", lin(0.0, 1.0), 0.4),
            param(3, "mix", "mix", lin(0.0, 1.0), 0.25),
        ]),
        mk("fx.rotary", DeviceCategory::InsertFx, 0, vec![
            param(0, "speed_hz", "speed_hz", lin(0.1, 15.0), 6.0),
            param(1, "horn_depth", "horn_depth", lin(0.0, 1.0), 0.7),
            param(2, "drum_depth", "drum_depth", lin(0.0, 1.0), 0.5),
            param(3, "drive", "drive", lin(0.0, 1.0), 0.2),
            param(4, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.envelope_filter", DeviceCategory::InsertFx, 0, vec![
            param(0, "base_hz", "base_hz", HZ, 300.0),
            param(1, "range_hz", "range_hz", lin(0.0, 16000.0), 2400.0),
            param(2, "q", "q", lin(0.2, 20.0), 2.5),
            param(3, "attack_ms", "attack_ms", lin(0.5, 250.0), 8.0),
            param(4, "release_ms", "release_ms", lin(5.0, 2000.0), 120.0),
            param(5, "sensitivity", "sensitivity", lin(0.0, 4.0), 0.7),
            param(6, "mode", "mode", ParamScale::Stepped { steps: 3 }, 0.0),
            param(7, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.bitcrusher", DeviceCategory::InsertFx, 0, vec![
            param(0, "bits", "bits", lin(1.0, 24.0), 12.0),
            param(1, "downsample", "downsample", lin(1.0, 64.0), 1.0),
            param(2, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.dynamic_eq", DeviceCategory::InsertFx, 2, vec![
            param(0, "frequency_hz", "frequency_hz", HZ, 1000.0),
            param(1, "q", "q", lin(0.1, 24.0), 1.5),
            param(2, "threshold_db", "threshold_db", DB, -18.0),
            param(3, "ratio", "ratio", lin(1.0, 20.0), 3.0),
            param(4, "max_cut_db", "max_cut_db", lin(-24.0, 24.0), -6.0),
            param(5, "attack_ms", "attack_ms", lin(0.5, 250.0), 10.0),
            param(6, "release_ms", "release_ms", lin(5.0, 2000.0), 100.0),
            param(7, "mode", "mode", ParamScale::Stepped { steps: 3 }, 0.0),
        ]),
        mk("fx.transient", DeviceCategory::InsertFx, 0, vec![
            param(0, "attack", "attack", ParamScale::Decibel { min_db: -36.0, max_db: 36.0 }, 0.0),
            param(1, "sustain", "sustain", ParamScale::Decibel { min_db: -36.0, max_db: 36.0 }, 0.0),
            param(2, "fast_ms", "fast_ms", lin(0.5, 50.0), 4.0),
            param(3, "slow_ms", "slow_ms", lin(10.0, 300.0), 120.0),
            param(4, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.morph_filter", DeviceCategory::InsertFx, 0, vec![
            param(0, "cutoff_hz", "cutoff_hz", HZ, 1200.0),
            param(1, "q", "q", lin(0.2, 20.0), 1.2),
            param(2, "morph", "morph", lin(0.0, 1.0), 0.0),
            param(3, "drive", "drive", lin(0.0, 32.0), 0.0),
            param(4, "mix", "mix", lin(0.0, 1.0), 1.0),
            param(5, "preset", "preset", ParamScale::Stepped { steps: 7 }, 6.0),
            param(6, "stereo_offset", "stereo_offset", lin(-0.5, 0.5), 0.0),
        ]),
        mk("fx.freq_shift", DeviceCategory::InsertFx, 0, vec![
            param(0, "shift_hz", "shift_hz", lin(-2000.0, 2000.0), 0.0),
            param(1, "stereo_offset_hz", "stereo_offset_hz", lin(-500.0, 500.0), 0.0),
            param(2, "feedback", "feedback", lin(-0.95, 0.95), 0.0),
            param(3, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.stutter", DeviceCategory::InsertFx, 0, vec![
            param(0, "active", "active", ParamScale::Boolean, 0.0),
            param(1, "slice_s", "slice_s", lin(0.01, 2.0), 0.125),
            param(2, "rate", "rate", lin(-2.0, 4.0), 1.0),
            param(3, "reverse", "reverse", ParamScale::Boolean, 0.0),
            param(4, "tape_stop", "tape_stop", lin(0.0, 1.0), 0.0),
            param(5, "feedback", "feedback", lin(0.0, 0.95), 0.0),
            param(6, "mix", "mix", lin(0.0, 1.0), 1.0),
        ]),
        mk("fx.gate", DeviceCategory::InsertFx, 0, vec![
            param(0, "threshold_db", "threshold_db", DB, -40.0),
            param(1, "ratio", "ratio", lin(1.0, 40.0), 10.0),
            param(2, "attack_ms", "attack_ms", lin(0.1, 100.0), 2.0),
            param(3, "hold_ms", "hold_ms", lin(0.0, 500.0), 20.0),
            param(4, "release_ms", "release_ms", lin(5.0, 2000.0), 80.0),
            param(5, "range_db", "range_db", DB, -80.0),
        ]),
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
        "sampler.zones" => Some("sampler.zones"),
        "synth.kit" | "kit" => Some("synth.kit"),
        "synth.waveguide" | "waveguide" => Some("synth.waveguide"),
        "synth.bowed_string" | "bowed_string" => Some("synth.bowed_string"),
        "vocal.synth" => Some("vocal.synth"),
        "gain" | "fx.gain" => Some("fx.gain"),
        "hp" | "fx.hp" | "filter.hp" => Some("fx.hp"),
        "lp" | "fx.lp" | "filter.lp" => Some("fx.lp"),
        "bp" | "fx.bp" | "filter.bp" => Some("fx.bp"),
        "comp" | "fx.comp" => Some("fx.comp"),
        "amp.crunch" | "fx.amp_crunch" | "amp" => Some("fx.amp_crunch"),
        "conv" | "convolution" | "fx.convolution" => Some("fx.convolution"),
        "reverb" | "fx.reverb" => Some("fx.reverb"),
        "stage" | "fx.stage" => Some("fx.stage"),
        "delay" | "fx.delay" => Some("fx.delay"),
        "eq" | "fx.eq" => Some("fx.eq"),
        "rack" | "fx.rack" => Some("fx.rack"),
        "limiter" | "fx.limiter" => Some("fx.limiter"),
        "chorus" | "fx.chorus" | "flanger" => Some("fx.chorus"),
        "allpass" | "fx.allpass" => Some("fx.allpass"),
        "pitch_shift" | "fx.pitch_shift" => Some("fx.pitch_shift"),
        "sympathetic" | "fx.sympathetic" => Some("fx.sympathetic"),
        "granular" | "fx.granular" => Some("fx.granular"),
        "stereo" | "fx.stereo" => Some("fx.stereo"),
        "drive" | "fx.drive" => Some("fx.drive"),
        "tape" | "fx.tape" => Some("fx.tape"),
        "spring" | "fx.spring" => Some("fx.spring"),
        "rotary" | "fx.rotary" => Some("fx.rotary"),
        "envelope_filter" | "fx.envelope_filter" => Some("fx.envelope_filter"),
        "bitcrusher" | "fx.bitcrusher" => Some("fx.bitcrusher"),
        "dynamic_eq" | "fx.dynamic_eq" => Some("fx.dynamic_eq"),
        "transient" | "fx.transient" => Some("fx.transient"),
        "morph_filter" | "fx.morph_filter" => Some("fx.morph_filter"),
        "freq_shift" | "fx.freq_shift" => Some("fx.freq_shift"),
        "stutter" | "fx.stutter" => Some("fx.stutter"),
        "fx.gate" | "noise_gate" => Some("fx.gate"),
        "bus.stereo" => Some("bus.stereo"),
        _ => None,
    }
}
