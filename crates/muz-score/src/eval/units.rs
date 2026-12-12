//! Translate evaluated quantities to catalogue storage units.
use super::DimHint;
pub(super) use muz_types::ParamUnit;
use muz_types::{ParamScale, ParamSpec};

pub(super) fn canonical(dim: DimHint) -> Option<ParamUnit> {
    Some(match dim {
        DimHint::None => return None,
        DimHint::Ratio => ParamUnit::Scalar,
        DimHint::Ticks => ParamUnit::Ticks,
        DimHint::Seconds => ParamUnit::Seconds,
        DimHint::Hz => ParamUnit::Hz,
        DimHint::Db => ParamUnit::Db,
        DimHint::Semitones => ParamUnit::Semitones,
        DimHint::Bpm => ParamUnit::Bpm,
        DimHint::Pitch => ParamUnit::Pitch,
    })
}

pub(super) trait UnitDescription {
    /// What the parameter accepts, for diagnostics.
    fn expected(self) -> &'static str;
}
impl UnitDescription for ParamUnit {
    /// What the parameter accepts, for diagnostics.
    fn expected(self) -> &'static str {
        match self {
            Self::KHz | Self::Hz => "a frequency (`Hz`, `kHz`) or a plain number of Hz",
            Self::Millis => "a time (`ms`, `s`) or a plain number of milliseconds",
            Self::Seconds => "a time (`ms`, `s`) or a plain number of seconds",
            Self::Db => "a level in `dB` or a plain number of dB",
            Self::Semitones => "an interval (`st`, `c`) or a plain number of semitones",
            Self::Cents => "an interval (`c`, `st`) or a plain number of cents",
            Self::Percent | Self::Scalar => "a plain number or a ratio (`%`)",
            Self::Beats => "score time (`beats`) or a plain number of beats",
            Self::Bpm => "a tempo (`bpm`) or a plain number",
            Self::Pitch => "a pitch or a plain MIDI note number",
            Self::Ticks => "score time (`ticks`, `beats`) or a plain number of ticks",
        }
    }
}
/// Accepted spellings of an enumerated parameter, for diagnostics: each name
/// with the index it selects.
pub fn valid_values(param: &ParamSpec) -> Vec<String> {
    let names = param.domain.labels.choices();
    if !names.is_empty() {
        return names.iter().map(|(n, v)| format!("{n} ({v})")).collect();
    }
    match &param.scale {
        ParamScale::Boolean => vec!["true".to_owned(), "false".to_owned()],
        ParamScale::Stepped { steps } => (0..*steps).map(|s| s.to_string()).collect(),
        _ => Vec::new(),
    }
}

/// True when `value` selects one of the parameter's discrete values.
/// Enumerated parameters take an index below their step count, switches
/// take 0 or 1; other parameters are not range-checked here.
pub fn discrete_value_ok(param: &ParamSpec, value: f64) -> bool {
    match param.scale {
        ParamScale::Boolean => value == 0.0 || value == 1.0,
        ParamScale::Stepped { steps } if !param.domain.labels.choices().is_empty() => {
            value.fract() == 0.0 && value >= 0.0 && value < f64::from(steps)
        }
        _ => true,
    }
}
