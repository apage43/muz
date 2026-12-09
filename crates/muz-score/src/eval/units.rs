//! Units and enumerations where a value reaches the engine: device and patch
//! parameters and modifier arguments.
//!
//! A parameter's unit comes from its id (`_hz`, `_ms`, `_s`, `_db`, `_st`,
//! `semitones`, `cents`), its scale (`LogHz`, `Decibel`) or, for a patch, its
//! declared type. A plain number is read in the parameter's native unit; a
//! value of another dimension is an error, so beats never reach the engine as
//! raw ticks and a percentage never becomes a level in dB.

use super::DimHint;
use muz_types::{DeviceSpec, ParamScale, ParamSpec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamUnit {
    Hz,
    /// Native milliseconds; a time in seconds is converted.
    Millis,
    Seconds,
    Db,
    Semitones,
    /// Native cents; an interval in semitones is converted.
    Cents,
    /// A plain number or a ratio (`50%`).
    Scalar,
    /// A patch parameter of another declared dimension: that dimension or a
    /// plain number.
    Other(DimHint),
}

impl ParamUnit {
    /// What the parameter accepts, for diagnostics.
    pub fn expected(self) -> &'static str {
        match self {
            Self::Hz => "a frequency (`Hz`, `kHz`) or a plain number of Hz",
            Self::Millis => "a time (`ms`, `s`) or a plain number of milliseconds",
            Self::Seconds => "a time (`ms`, `s`) or a plain number of seconds",
            Self::Db => "a level in `dB` or a plain number of dB",
            Self::Semitones => "an interval (`st`, `c`) or a plain number of semitones",
            Self::Cents => "an interval (`c`, `st`) or a plain number of cents",
            Self::Scalar => "a plain number or a ratio (`%`)",
            Self::Other(DimHint::Ticks) => "score time (`beats`) or a plain number of beats",
            Self::Other(DimHint::Bpm) => "a tempo (`bpm`) or a plain number",
            Self::Other(DimHint::Pitch) => "a pitch or a plain MIDI note number",
            Self::Other(_) => "a plain number",
        }
    }

    /// The value in the parameter's native unit, or `None` when `dim` does
    /// not fit it.
    pub fn convert(self, value: f64, dim: DimHint) -> Option<f64> {
        use DimHint as D;
        match (self, dim) {
            (Self::Hz, D::None | D::Hz)
            | (Self::Seconds, D::None | D::Seconds)
            | (Self::Db, D::None | D::Db)
            | (Self::Semitones, D::None | D::Semitones)
            | (Self::Millis | Self::Cents, D::None)
            | (Self::Scalar, D::None | D::Ratio) => Some(value),
            (Self::Millis, D::Seconds) => Some(value * 1000.0),
            (Self::Cents, D::Semitones) => Some(value * 100.0),
            (Self::Other(want), got) if got == D::None || got == want => Some(value),
            _ => None,
        }
    }

    /// The unit of a value declared with type dimension `dim`.
    pub fn from_dim(dim: DimHint) -> Self {
        match dim {
            DimHint::Hz => Self::Hz,
            DimHint::Seconds => Self::Seconds,
            DimHint::Db => Self::Db,
            DimHint::Semitones => Self::Semitones,
            DimHint::None | DimHint::Ratio => Self::Scalar,
            other => Self::Other(other),
        }
    }
}

/// Parameters whose id does not carry their unit.
const UNIT_OVERRIDES: &[(&str, &str, ParamUnit)] = &[
    // The morph filter's pre-drive is a gain in dB.
    ("fx.morph_filter", "drive", ParamUnit::Db),
    ("synth.string_instrument", "vibrato_rate", ParamUnit::Hz),
    ("synth.string_instrument", "vibrato_depth", ParamUnit::Cents),
    ("synth.string_instrument", "ensemble_detune", ParamUnit::Cents),
];

/// The unit of a catalogue parameter, or of a patch parameter when its
/// declared type is not known.
pub fn param_unit(spec: &DeviceSpec, param: &ParamSpec) -> ParamUnit {
    if let Some((_, _, unit)) = UNIT_OVERRIDES
        .iter()
        .find(|(device, id, _)| *device == spec.type_id && *id == param.id)
    {
        return *unit;
    }
    let id = param.id.as_str();
    if id.ends_with("_hz") || matches!(param.scale, ParamScale::LogHz { .. }) {
        ParamUnit::Hz
    } else if id.ends_with("_ms") {
        ParamUnit::Millis
    } else if id.ends_with("_s") {
        ParamUnit::Seconds
    } else if id.ends_with("_db") || matches!(param.scale, ParamScale::Decibel { .. }) {
        ParamUnit::Db
    } else if id.ends_with("_st") || id.ends_with("semitones") {
        ParamUnit::Semitones
    } else if id == "cents" || id.ends_with("_cents") {
        ParamUnit::Cents
    } else if spec.type_id.starts_with("patch.")
        && param.scale
            == (ParamScale::Linear {
                min: 0.0005,
                max: 10.0,
            })
    {
        // `muz_sema::compile_patch` gives a `: Time` parameter this scale.
        ParamUnit::Seconds
    } else {
        ParamUnit::Scalar
    }
}

/// Named values of an enumerated catalogue parameter, case-insensitive.
pub fn param_names(type_id: &str, param: &str) -> &'static [(&'static str, f32)] {
    const WAVEFORM: &[(&str, f32)] = &[
        ("saw", 0.0),
        ("sawtooth", 0.0),
        ("square", 1.0),
        ("sine", 2.0),
        ("triangle", 3.0),
    ];
    const FILTER: &[(&str, f32)] = &[
        ("lowpass", 0.0),
        ("lp", 0.0),
        ("highpass", 1.0),
        ("hp", 1.0),
        ("bandpass", 2.0),
        ("bp", 2.0),
    ];
    const EQ: &[(&str, f32)] = &[
        ("bell", 0.0),
        ("peak", 0.0),
        ("low_shelf", 1.0),
        ("ls", 1.0),
        ("high_shelf", 2.0),
        ("hs", 2.0),
        ("notch", 3.0),
    ];
    const DRIVE: &[(&str, f32)] = &[
        ("soft", 0.0),
        ("tanh", 0.0),
        ("tube", 1.0),
        ("asym", 1.0),
        ("asymmetric", 1.0),
        ("hard", 2.0),
        ("clip", 2.0),
        ("fold", 3.0),
    ];
    const MORPH: &[(&str, f32)] = &[
        ("neuro_talk", 0.0),
        ("dual_notch", 1.0),
        ("vowel_morph", 2.0),
        ("liquid_sweep", 3.0),
        ("acid_comb", 4.0),
        ("band_sculpt", 5.0),
        ("svf", 6.0),
    ];
    const STRING_FAMILY: &[(&str, f32)] = &[
        ("violin", 0.0),
        ("viola", 1.0),
        ("cello", 2.0),
        ("contrabass", 3.0),
        ("bass", 3.0),
    ];
    const STRING_TIER: &[(&str, f32)] = &[
        ("monitor", 0.0),
        ("standard", 1.0),
        ("hq", 2.0),
    ];
    const DETECT_MODE: &[(&str, f32)] = &[("band", 0.0), ("broadband", 1.0)];
    match (type_id, param) {
        ("synth.studio" | "sampler.clean_strat" | "vocal.synth", "waveform") => WAVEFORM,
        ("synth.studio" | "sampler.clean_strat" | "vocal.synth", "filter_mode") => FILTER,
        ("synth.string_instrument", "family") => STRING_FAMILY,
        ("synth.string_instrument", "tier") => STRING_TIER,
        ("fx.envelope_filter", "mode") => FILTER,
        ("fx.eq", "mode") => EQ,
        // The dynamic EQ has no notch.
        ("fx.dynamic_eq", "mode") => &EQ[..6],
        ("fx.dynamic_eq", "detect_mode") => DETECT_MODE,
        ("fx.drive", "mode") => DRIVE,
        ("fx.morph_filter", "preset") => MORPH,
        _ => &[],
    }
}

/// The index a name selects, if it names a value of the parameter.
pub fn named_value(type_id: &str, param: &str, name: &str) -> Option<f32> {
    param_names(type_id, param)
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| *v)
}

/// Accepted spellings of an enumerated parameter, for diagnostics: each name
/// with the index it selects.
pub fn valid_values(type_id: &str, param: &str, scale: &ParamScale) -> Vec<String> {
    let names = param_names(type_id, param);
    if !names.is_empty() {
        return names.iter().map(|(n, v)| format!("{n} ({v})")).collect();
    }
    match scale {
        ParamScale::Boolean => vec!["true".to_owned(), "false".to_owned()],
        ParamScale::Stepped { steps } => (0..*steps).map(|s| s.to_string()).collect(),
        _ => Vec::new(),
    }
}

/// True when `value` selects one of the parameter's discrete values.
/// Enumerated parameters take an index below their step count, switches
/// take 0 or 1; other parameters are not range-checked here.
pub fn discrete_value_ok(type_id: &str, param: &ParamSpec, value: f64) -> bool {
    match param.scale {
        ParamScale::Boolean => value == 0.0 || value == 1.0,
        ParamScale::Stepped { steps } if !param_names(type_id, &param.id).is_empty() => {
            value.fract() == 0.0 && value >= 0.0 && value < f64::from(steps)
        }
        _ => true,
    }
}
