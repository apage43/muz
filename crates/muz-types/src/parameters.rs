//! Parameter values on the control side. Audio blocks still use dense native slots.
use serde::{Deserialize, Serialize};

/// The unit of one stored or written magnitude. The canonical unit is the one
/// used in score calculations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParamUnit {
    #[default]
    Scalar,
    Percent,
    Hz,
    KHz,
    Seconds,
    Millis,
    Db,
    Semitones,
    Cents,
    Ticks,
    Beats,
    Bpm,
    Pitch,
}

impl ParamUnit {
    pub const fn canonical(self) -> Self {
        match self {
            Self::Percent => Self::Scalar,
            Self::KHz => Self::Hz,
            Self::Millis => Self::Seconds,
            Self::Cents => Self::Semitones,
            Self::Beats => Self::Ticks,
            u => u,
        }
    }

    pub const fn factor(self) -> f64 {
        match self {
            Self::Percent | Self::Cents => 0.01,
            Self::KHz => 1000.0,
            Self::Millis => 0.001,
            Self::Beats => crate::CANONICAL_PPQ as f64,
            _ => 1.0,
        }
    }

    pub fn convert_to(self, value: f64, target: Self) -> Option<f64> {
        (self.canonical() == target.canonical()).then(|| value * self.factor() / target.factor())
    }

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Scalar | Self::Pitch => "",
            Self::Percent => "%",
            Self::Hz => "Hz",
            Self::KHz => "kHz",
            Self::Seconds => "s",
            Self::Millis => "ms",
            Self::Db => "dB",
            Self::Semitones => "st",
            Self::Cents => "c",
            Self::Ticks => "ticks",
            Self::Beats => "beats",
            Self::Bpm => "bpm",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TimePolicy {
    #[default]
    Absolute,
    /// The instance chooses seconds or beats. Only a beat slot follows
    /// the song clock. Automation and snapshots keep the chosen unit.
    Tempo,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParamLabels {
    #[default]
    Numeric,
    Waveform,
    Filter,
    Eq,
    DynamicEq,
    Drive,
    Morph,
    Family,
    Tier,
    Detector,
    Excitation,
    WoodwindProfile,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ParamDomain {
    pub storage: ParamUnit,
    pub display: ParamUnit,
    pub time: TimePolicy,
    pub labels: ParamLabels,
}

impl ParamDomain {
    pub const fn native(storage: ParamUnit) -> Self {
        Self {
            storage,
            display: storage,
            time: TimePolicy::Absolute,
            labels: ParamLabels::Numeric,
        }
    }
    pub const fn percent() -> Self {
        Self {
            display: ParamUnit::Percent,
            ..Self::native(ParamUnit::Scalar)
        }
    }
    pub const fn named(labels: ParamLabels) -> Self {
        Self {
            labels,
            ..Self::native(ParamUnit::Scalar)
        }
    }
    pub const fn synced() -> Self {
        Self {
            time: TimePolicy::Tempo,
            ..Self::native(ParamUnit::Seconds)
        }
    }
    /// A bare number is already in storage units. Only a tempo-aware input
    /// accepts a beat count in place of a duration.
    pub fn to_storage(
        self,
        value: f64,
        written: Option<ParamUnit>,
        bpm: Option<f64>,
    ) -> Option<f64> {
        let Some(written) = written else {
            return Some(value);
        };
        if self.time == TimePolicy::Tempo
            && self.storage == ParamUnit::Seconds
            && written.canonical() == ParamUnit::Ticks
        {
            let tempo = bpm.filter(|t| t.is_finite() && *t > 0.0)?;
            return Some(written.convert_to(value, ParamUnit::Beats)? * 60.0 / tempo);
        }
        written.convert_to(value, self.storage)
    }

    pub fn from_storage(
        self,
        value: f64,
        written: Option<ParamUnit>,
        bpm: Option<f64>,
    ) -> Option<f64> {
        let Some(written) = written else {
            return Some(value);
        };
        if self.time == TimePolicy::Tempo
            && self.storage == ParamUnit::Seconds
            && written.canonical() == ParamUnit::Ticks
        {
            let tempo = bpm.filter(|t| t.is_finite() && *t > 0.0)?;
            return ParamUnit::Beats.convert_to(value * tempo / 60.0, written);
        }
        self.storage.convert_to(value, written)
    }
}

impl ParamLabels {
    pub fn choices(self) -> &'static [(&'static str, f32)] {
        const WAVEFORM: &[(&str, f32)] = &[
            ("saw", 0.0),
            ("sawtooth", 0.0),
            ("square", 1.0),
            ("sine", 2.0),
            ("triangle", 3.0),
            ("formant", 4.0),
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
        const STRING_TIER: &[(&str, f32)] = &[("monitor", 0.0), ("standard", 1.0), ("hq", 2.0)];
        const DETECT_MODE: &[(&str, f32)] = &[("band", 0.0), ("broadband", 1.0)];

        match self {
            Self::Numeric => &[],
            Self::Waveform => WAVEFORM,
            Self::Filter => FILTER,
            Self::Family => STRING_FAMILY,
            Self::Tier => STRING_TIER,
            Self::Eq => EQ,
            Self::DynamicEq => &EQ[..6],
            Self::Detector => DETECT_MODE,
            Self::Excitation => &[("burst", 0.), ("friction", 1.), ("breath", 2.)],
            Self::WoodwindProfile => &[
                ("flute", 0.),
                ("oboe", 1.),
                ("clarinet", 2.),
                ("bass_clarinet", 3.),
                ("bassoon", 4.),
            ],
            Self::Drive => DRIVE,
            Self::Morph => MORPH,
        }
    }
    pub fn index(self, name: &str) -> Option<f32> {
        self.choices()
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, i)| *i)
    }
    pub fn name(self, index: f32) -> Option<&'static str> {
        self.choices()
            .iter()
            .find(|(_, i)| *i == index)
            .map(|(n, _)| *n)
    }
}

/// Convert a catalogue time control's range and reset value to the
/// instance's beat scale. The runtime clock supplies the actual duration.
impl crate::ParamSpec {
    pub fn in_beats(&self, beats_per_second: f32) -> Option<Self> {
        if self.domain.time != TimePolicy::Tempo
            || self.domain.storage != ParamUnit::Seconds
            || !beats_per_second.is_finite()
            || beats_per_second <= 0.
        {
            return None;
        }
        let mut slot = self.clone();
        slot.domain.storage = ParamUnit::Beats;
        slot.domain.display = ParamUnit::Beats;
        slot.default_value *= beats_per_second;
        if let crate::ParamScale::Linear { min, max } = &mut slot.scale {
            *min *= beats_per_second;
            *max *= beats_per_second;
            if !max.is_finite() || !min.is_finite() {
                return None;
            }
        }
        Some(slot)
    }
}
