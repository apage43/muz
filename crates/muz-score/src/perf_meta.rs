//! Performance modifiers, per-tone expression/articulation metadata, score-level gestures,
//! and programmatic check assertion records shared between `muz-score` and `muz-perform`.

use crate::eval::{DimHint, Value};
use muz_types::DiagCode;
use muz_types::{ByteSpan, DefId, ScoreTick, StrumDirection, TickSpan};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Scalar or normalized-time (`t_norm` in `[0.0, 1.0]`) piecewise MPE expression curve.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExpressCurve {
    Scalar(f32),
    Piecewise(Vec<(f32, f32)>),
}

impl ExpressCurve {
    pub fn sample(&self, t_norm: f32) -> f32 {
        match self {
            Self::Scalar(v) => *v,
            Self::Piecewise(pts) => {
                if pts.is_empty() {
                    return 0.0;
                }
                let t = t_norm.clamp(0.0, 1.0);
                if t <= pts[0].0 {
                    return pts[0].1;
                }
                for pair in pts.windows(2) {
                    let (t0, v0) = pair[0];
                    let (t1, v1) = pair[1];
                    if t <= t1 {
                        let dt = (t1 - t0).max(1e-6);
                        let f = ((t - t0) / dt).clamp(0.0, 1.0);
                        return v0 + (v1 - v0) * f;
                    }
                }
                pts.last().unwrap().1
            }
        }
    }
}

/// What grid origin [`PerformModifier::Swing`] measures pair phase from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SwingAnchor {
    /// Reset the swing pair grid at every bar line (default).
    #[default]
    Bar,
    /// Measure swing pair phase continuously from the start of the section
    /// (does not reset across odd-meter bar lines such as `7/8`).
    Section,
    /// Measure swing pair phase from the continuous beat grid starting at tick 0.
    Beat,
}

/// High-level performance modifier declared via `with ...` or `.with(...)` and executed by `muz-perform`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PerformModifier {
    Strum {
        direction: StrumDirection,
        step_s: f64,
    },
    Gate {
        ratio: f64,
    },
    Humanize {
        timing_s: f64,
        velocity: f32,
        seed: u64,
    },
    Swing {
        ratio: f64,
        grid_beats: f64,
        #[serde(default)]
        anchor: SwingAnchor,
        #[serde(default)]
        phase_beats: f64,
    },
    Groove {
        timing_offsets_s: Vec<f64>,
        velocity_scales: Vec<f32>,
        grid_beats: f64,
    },
    Displace {
        offset_s: f64,
    },
    Rubato {
        amount_s: f64,
        period_beats: f64,
    },
    Flam {
        grace_offset_s: f64,
        velocity_scale: f32,
    },
    Roll {
        subdivisions: u32,
        start_vel_scale: f32,
        end_vel_scale: f32,
    },
    Dynamics {
        start_scale: f32,
        end_scale: f32,
    },
    Pedal {
        cc: u8,
        re_pedal_gap_s: f64,
        half_pedal: f32,
    },
    Releases {
        release_pitch_offset: f64,
        velocity_scale: f32,
        duration_s: f64,
    },
    Vibrato {
        rate_hz: f64,
        depth_cents: f64,
        delay_s: f64,
    },
    Slur {
        glide_s: f64,
    },
    AccentBarStart {
        boost: f32,
    },
    /// Moves each velocity towards the mean of the notes either side, by `weight`.
    SmoothVelocity {
        weight: f32,
    },
    /// A pure `.mz` function written in `with` position, lowered for the performance layer.
    Function(Box<crate::perform_fn::PerformFn>),
    /// Applies `modifier` only to tones matching `only` (if non-empty) and NOT matching
    /// any note class / tag / articulation token in `except`.
    Filtered {
        modifier: Box<PerformModifier>,
        #[serde(default)]
        except: Vec<String>,
        #[serde(default)]
        only: Vec<String>,
    },
}

/// Why a `with` item or a modifier constructor call was rejected.
#[derive(Clone, Debug, PartialEq)]
pub enum ModifierError {
    /// A `with` item evaluated to something other than a modifier.
    NotAModifier { found: &'static str },
    /// A record in a `with` clause carries a key that is not a vocal synthesis option.
    UnknownSynthOption { name: String },
    /// A vocal synthesis option in a `with` record has a value of the wrong kind.
    SynthOptionValue {
        name: String,
        expected: &'static str,
    },
    /// A lowered performance function that breaks the rules the performance layer relies
    /// on (only a hand-built one can).
    InvalidFunction { reason: &'static str },
    /// The value is not finite or lies outside `min..=max` (or, for [`ArgUnit::Whole`], is
    /// not a whole number).
    OutOfRange {
        modifier: &'static str,
        arg: &'static str,
        value: f64,
        min: f64,
        max: f64,
        unit: ArgUnit,
    },
}

/// What a modifier argument measures, so that a message shows a value with its unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgUnit {
    /// A plain number or a ratio.
    Plain,
    /// A whole number.
    Whole,
    Seconds,
    Beats,
    Hz,
    Cents,
    Semitones,
}

impl ArgUnit {
    /// `value` in this unit, readably: `-5 ms`, `0.5 beats`, `1e308 s`.
    pub fn show(self, value: f64) -> String {
        if !value.is_finite() {
            return readable_number(value);
        }
        match self {
            Self::Plain | Self::Whole => readable_number(value),
            Self::Seconds if value != 0.0 && value.abs() < 1.0 => {
                format!("{} ms", readable_number(value * 1000.0))
            }
            Self::Seconds => format!("{} s", readable_number(value)),
            Self::Beats => format!("{} beats", readable_number(value)),
            Self::Hz => format!("{} Hz", readable_number(value)),
            Self::Cents => format!("{} cents", readable_number(value)),
            Self::Semitones => format!("{} st", readable_number(value)),
        }
    }

    /// The range `min..=max` in words, an infinite end left open: `between 0 and 1`, `at
    /// least 0 s`, `a finite number`.
    pub fn range(self, min: f64, max: f64) -> String {
        let span = match (min.is_finite(), max.is_finite()) {
            (true, true) => format!("between {} and {}", self.show(min), self.show(max)),
            (true, false) => format!("at least {}", self.show(min)),
            (false, true) => format!("at most {}", self.show(max)),
            (false, false) => return "a finite number".to_owned(),
        };
        match self {
            Self::Whole => format!("a whole number {span}"),
            _ => span,
        }
    }
}

/// A number as a person writes it: whole numbers in full, very large or very small ones
/// in exponent form with at most seven significant digits (`1e308`), others with at most
/// six decimals and no trailing zeros.
pub fn readable_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let magnitude = value.abs();
    if value.fract() == 0.0 && magnitude < 1e15 {
        return format!("{value:.0}");
    }
    if magnitude >= 1e6 || magnitude < 1e-4 {
        // Seven significant digits: a bound such as one tick in beats reads `1.041667e-6`,
        // not every digit of its binary value.
        let written = format!("{value:.6e}");
        let (mantissa, exponent) = written.split_once('e').unwrap_or((&written, "0"));
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{mantissa}e{exponent}");
    }
    let fixed = format!("{value:.6}");
    fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
}

impl ModifierError {
    pub fn code(&self) -> DiagCode {
        match self {
            Self::NotAModifier { .. } => DiagCode::E0355,
            Self::UnknownSynthOption { .. } | Self::SynthOptionValue { .. } => DiagCode::E0356,
            Self::OutOfRange { .. } => DiagCode::E0358,
            Self::InvalidFunction { .. } => DiagCode::E0552,
        }
    }
}

impl std::fmt::Display for ModifierError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAModifier { found } => {
                write!(f, "`with` expects a modifier, found {found}")
            }
            Self::UnknownSynthOption { name } => {
                write!(
                    f,
                    "unknown vocal synthesis option `{name}` in `with` record"
                )
            }
            Self::SynthOptionValue { name, expected } => {
                write!(f, "vocal synthesis option `{name}` expects {expected}")
            }
            Self::InvalidFunction { reason } => {
                write!(f, "invalid performance function: {reason}")
            }
            Self::OutOfRange {
                modifier,
                arg,
                value,
                min,
                max,
                unit,
            } => write!(
                f,
                "`{modifier}` argument `{arg}` is {}; expected {}",
                unit.show(*value),
                unit.range(*min, *max)
            ),
        }
    }
}

impl std::error::Error for ModifierError {}

/// Shortest swing, groove and rubato grid: one score tick, in beats.
const MIN_GRID_BEATS: f64 = 1.0 / muz_types::CANONICAL_PPQ as f64;

impl PerformModifier {
    /// The constructor name this modifier is written with.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Strum { .. } => "strum",
            Self::Gate { .. } => "gate",
            Self::Humanize { .. } => "humanize",
            Self::Swing { .. } => "swing",
            Self::Groove { .. } => "groove",
            Self::Displace { .. } => "displace",
            Self::Rubato { .. } => "rubato",
            Self::Flam { .. } => "flam",
            Self::Roll { .. } => "roll",
            Self::Dynamics { .. } => "dynamics",
            Self::Pedal { .. } => "pedal",
            Self::Releases { .. } => "releases",
            Self::Vibrato { .. } => "vibrato",
            Self::Slur { .. } => "slur",
            Self::AccentBarStart { .. } => "accent_bar_start",
            Self::SmoothVelocity { .. } => "smooth_velocity",
            Self::Function(_) => "fn",
            Self::Filtered { modifier, .. } => modifier.name(),
        }
    }

    /// Rejects values the performance layer cannot honour as written, so that nothing is
    /// clamped out of sight. Every constructor and the performance layer call this.
    pub fn check(&self) -> Result<(), ModifierError> {
        let modifier = self.name();
        let within_unit = |arg: &'static str, value: f64, min: f64, max: f64, unit: ArgUnit| {
            let whole = unit != ArgUnit::Whole || value.fract() == 0.0;
            if value.is_finite() && value >= min && value <= max && whole {
                Ok(())
            } else {
                Err(ModifierError::OutOfRange {
                    modifier,
                    arg,
                    value,
                    min,
                    max,
                    unit,
                })
            }
        };
        let within = |arg, value, min, max| within_unit(arg, value, min, max, ArgUnit::Plain);
        let seconds = |arg, value, min, max| within_unit(arg, value, min, max, ArgUnit::Seconds);
        let beats = |arg, value, min, max| within_unit(arg, value, min, max, ArgUnit::Beats);
        const ANY: f64 = f64::INFINITY;
        match self {
            Self::Strum { step_s, .. } => seconds("step", *step_s, 0.0, ANY),
            Self::Gate { ratio } => within("ratio", *ratio, 0.01, 2.0),
            Self::Humanize {
                timing_s, velocity, ..
            } => {
                seconds("time", *timing_s, 0.0, ANY)?;
                within("vel", f64::from(*velocity), 0.0, 1.0)
            }
            Self::Swing {
                ratio,
                grid_beats,
                phase_beats,
                ..
            } => {
                within("ratio", *ratio, 0.0, 1.0)?;
                beats("grid", *grid_beats, MIN_GRID_BEATS, ANY)?;
                beats("phase", *phase_beats, -ANY, ANY)
            }
            Self::Groove {
                timing_offsets_s,
                velocity_scales,
                grid_beats,
            } => {
                for off in timing_offsets_s {
                    seconds("timing", *off, -ANY, ANY)?;
                }
                for scale in velocity_scales {
                    within("velocities", f64::from(*scale), 0.0, ANY)?;
                }
                beats("grid", *grid_beats, MIN_GRID_BEATS, ANY)
            }
            Self::Displace { offset_s } => seconds("offset", *offset_s, -ANY, ANY),
            Self::Rubato {
                amount_s,
                period_beats,
            } => {
                seconds("amount", *amount_s, -ANY, ANY)?;
                beats("period", *period_beats, MIN_GRID_BEATS, ANY)
            }
            Self::Flam {
                grace_offset_s,
                velocity_scale,
            } => {
                seconds("offset", *grace_offset_s, 0.0, ANY)?;
                within("velocity", f64::from(*velocity_scale), 0.0, ANY)
            }
            Self::Roll {
                subdivisions,
                start_vel_scale,
                end_vel_scale,
            } => {
                within_unit(
                    "subdivisions",
                    f64::from(*subdivisions),
                    2.0,
                    256.0,
                    ArgUnit::Whole,
                )?;
                within("start", f64::from(*start_vel_scale), 0.0, ANY)?;
                within("end", f64::from(*end_vel_scale), 0.0, ANY)
            }
            Self::Dynamics {
                start_scale,
                end_scale,
            } => {
                within("start", f64::from(*start_scale), 0.0, ANY)?;
                within("end", f64::from(*end_scale), 0.0, ANY)
            }
            Self::Pedal {
                cc,
                re_pedal_gap_s,
                half_pedal,
            } => {
                within_unit("cc", f64::from(*cc), 0.0, 127.0, ArgUnit::Whole)?;
                seconds("gap", *re_pedal_gap_s, 0.0, ANY)?;
                within("level", f64::from(*half_pedal), 0.0, 1.0)
            }
            Self::Releases {
                release_pitch_offset,
                velocity_scale,
                duration_s,
            } => {
                within_unit(
                    "offset",
                    *release_pitch_offset,
                    -ANY,
                    ANY,
                    ArgUnit::Semitones,
                )?;
                within("velocity", f64::from(*velocity_scale), 0.0, ANY)?;
                seconds("dur", *duration_s, 0.001, ANY)
            }
            Self::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } => {
                within_unit("rate", *rate_hz, 0.01, ANY, ArgUnit::Hz)?;
                within_unit("depth", *depth_cents, 0.0, ANY, ArgUnit::Cents)?;
                seconds("delay", *delay_s, 0.0, ANY)
            }
            Self::Slur { glide_s } => seconds("glide", *glide_s, 0.0, ANY),
            Self::AccentBarStart { boost } => within("boost", f64::from(*boost), -1.0, 1.0),
            Self::SmoothVelocity { weight } => within("weight", f64::from(*weight), 0.0, 1.0),
            Self::Function(f) => f
                .check()
                .map_err(|reason| ModifierError::InvalidFunction { reason }),
            Self::Filtered { modifier, .. } => modifier.check(),
        }
    }
}

/// Short noun for a value, used when it is the wrong kind of argument.
pub fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Num { dim, .. } => match dim {
            DimHint::None => "a number",
            DimHint::Ticks => "a length in beats",
            DimHint::Seconds => "a time",
            DimHint::Hz => "a frequency",
            DimHint::Db => "a level in dB",
            DimHint::Ratio => "a ratio",
            DimHint::Bpm => "a tempo",
            DimHint::Semitones => "a pitch interval",
            DimHint::Pitch => "a pitch",
        },
        Value::Str(_) => "a string",
        Value::List(_) => "a list",
        Value::Record(_) => "a record",
        Value::Range { .. } => "a range",
        Value::SendAt { .. } => "a send",
        Value::Closure(_) => "a function",
        Value::Module(_) => "a module",
        Value::Pattern(_) => "a pattern",
        Value::Device(_) => "a device",
        Value::Curve(_) => "a curve",
        Value::Ir(_) => "an impulse response",
        Value::Modifier(_) => "a modifier",
        Value::PatchRef { .. } => "a patch",
    }
}

/// The modifiers of one `with` clause, bound to the notes it was written on: one part
/// declaration (or override) in one section occurrence. A clause never reaches the same
/// part's other declarations or occurrences, and is applied to its notes exactly once.
///
/// Scopes nest when a part is placed from a pattern combined of patterns with their own
/// modifiers: a scope with a `parent` runs first, and its parent then runs over the tones
/// it produced together with the parent's own `tones`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModifierScope {
    /// The span the declaration covers in this occurrence: a section occurrence, an
    /// override window within one, or the extent of a pattern-valued part.
    pub span: TickSpan,
    /// The tones that declaration produced in this occurrence.
    pub tones: BTreeSet<DefId>,
    /// The clause, in written order.
    pub modifiers: Vec<PerformModifier>,
    /// The module the clause is written in.
    #[serde(default)]
    pub file: String,
    /// Source span of the `with` item each modifier came from, parallel to `modifiers`, so
    /// that a modifier the performance layer refuses is reported where it is written.
    #[serde(default)]
    pub item_spans: Vec<ByteSpan>,
    /// The scope around this one, an index into [`PartPerformanceData::scopes`]; always a
    /// later scope.
    #[serde(default)]
    pub parent: Option<usize>,
}

/// Where some of a part's notes are written: one part declaration or override, in one
/// place of the form. Lets the performance layer point a diagnostic about a note at the
/// source that wrote it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NoteSource {
    /// The module the declaration is written in.
    pub file: String,
    /// Source span of the declaration's part name.
    pub span: ByteSpan,
    /// The tones it produced there.
    pub tones: BTreeSet<DefId>,
}

/// How a vocal backend follows a note: from the written score, or from a
/// melody (pitch) curve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VocalControl {
    Score,
    Melody,
}

impl VocalControl {
    /// Every mode by name, as a note's `control` field spells it.
    pub const NAMES: &'static [&'static str] = &["score", "melody"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Score => "score",
            Self::Melody => "melody",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "score" => Some(Self::Score),
            "melody" => Some(Self::Melody),
            _ => None,
        }
    }
}

/// What a sung note carries for the vocal backend, each in its own typed field:
/// never read from tags or articulation names.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocalNoteMeta {
    /// The syllable sung on the note (`hel-`, `lo`); `None` when it sings none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyric: Option<String>,
    /// A style label for the voice prompt (`breathy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// A prompt recording for the voice (`voices/a.wav`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<VocalControl>,
    /// The backend's random seed for this note's phrase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    /// Which performance of the same words and notes this is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub take: Option<u32>,
}

impl VocalNoteMeta {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Per-tone articulation, expression, CC, pitch-bend, and keyswitch metadata keyed by `DefId`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TonePerformanceMeta {
    /// From the first through the last technique on a written note, in the
    /// same file as its tone source. Computed articulations can lack a span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub articulation_span: Option<muz_types::ByteSpan>,
    pub articulation: Option<String>,
    pub tags: Vec<String>,
    /// Lyric and vocal controls of the note.
    #[serde(default, skip_serializing_if = "VocalNoteMeta::is_empty")]
    pub vocal: VocalNoteMeta,
    /// Named per-note expression lanes.
    pub express: BTreeMap<String, ExpressCurve>,
    pub cc: Vec<(u8, f32)>,
    pub bend_semitones: Option<f32>,
    pub keyswitch: Option<u8>,
}

/// Score-level non-note gesture attached to a `PartScore` / `Pattern`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScoreGesture {
    ControlChange {
        at: ScoreTick,
        cc: u8,
        value: f32,
    },
    PitchBend {
        at: ScoreTick,
        semitones: f32,
    },
    Keyswitch {
        at: ScoreTick,
        key: u8,
    },
    /// A control lane written with `lane(name, curve)` or `pattern.lane(name, curve)`.
    Lane(PartLane),
}

impl ScoreGesture {
    /// Where the gesture starts: its tick, or a lane's first breakpoint.
    pub fn start(&self) -> ScoreTick {
        match self {
            Self::ControlChange { at, .. }
            | Self::PitchBend { at, .. }
            | Self::Keyswitch { at, .. } => *at,
            Self::Lane(lane) => lane.points.first().map_or(ScoreTick::ZERO, |p| p.0),
        }
    }

    /// Every tick the gesture sets something at.
    pub fn ticks(&self) -> Vec<ScoreTick> {
        match self {
            Self::Lane(lane) => lane.points.iter().map(|p| p.0).collect(),
            other => vec![other.start()],
        }
    }

    /// Moves the gesture `delta` ticks later. A single control moved before tick 0 lands
    /// on it; a lane is cut at tick 0, keeping the value it has there.
    pub fn shift(&mut self, delta: i64) {
        match self {
            Self::ControlChange { at, .. }
            | Self::PitchBend { at, .. }
            | Self::Keyswitch { at, .. } => at.0 = (at.0 + delta).max(0),
            Self::Lane(lane) => {
                for p in &mut lane.points {
                    p.0.0 += delta;
                }
                if lane.points.first().is_some_and(|p| p.0.0 < 0) {
                    lane.clip(ScoreTick::ZERO, ScoreTick(i64::MAX));
                }
            }
        }
    }

    /// The part of the gesture inside `start..end`, moved so that `start` is tick 0. A
    /// single control is kept when it lies in `start..end`; a lane is cut to that window,
    /// keeping the values it has at the cuts.
    pub fn window(mut self, start: i64, end: i64) -> Option<Self> {
        match &mut self {
            Self::Lane(lane) => {
                lane.clip(ScoreTick(start), ScoreTick(end));
                if lane.points.is_empty() {
                    return None;
                }
            }
            other => {
                let at = other.start().0;
                if at < start || at >= end {
                    return None;
                }
            }
        }
        self.shift(-start);
        Some(self)
    }
}

/// How a [`PartLane`] moves between breakpoints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaneShape {
    /// A straight ramp from each breakpoint to the next.
    #[default]
    Linear,
    /// An ease-in-out (smoothstep) ramp from each breakpoint to the next.
    Smooth,
    /// Each breakpoint's value holds until the next one.
    Step,
    /// Each breakpoint's value holds until the next one, then glides across a
    /// short click-free micro-ramp at each transition.
    SmoothStep,
}

/// The unit a [`PartLane`]'s values are written in. They are read in the unit of the
/// parameter the lane drives, like `automate` values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaneUnit {
    /// A plain number.
    #[default]
    None,
    Beats,
    Seconds,
    Hz,
    Db,
    Ratio,
    Bpm,
    Semitones,
    Pitch,
}

/// Straight pieces per smooth ramp when a cut smooth lane becomes linear.
const SMOOTH_PIECES: usize = 32;

/// A part-level control lane: a curve over score time, independent of the notes, that
/// drives the parameter called `name` on the devices of every track that plays the part.
/// It runs across notes, through the gaps between them and before the first one, and the
/// parameter keeps its last value after its last breakpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartLane {
    pub name: String,
    /// Breakpoints in time order: score position and value (in `unit`).
    pub points: Vec<(ScoreTick, f64)>,
    pub unit: LaneUnit,
    pub shape: LaneShape,
}

impl PartLane {
    /// The lane's value at `tick`: its first value before it starts, its last after it ends.
    pub fn value_at(&self, tick: ScoreTick) -> Option<f64> {
        let (first, last) = (self.points.first()?, self.points.last()?);
        if tick <= first.0 {
            return Some(first.1);
        }
        if tick >= last.0 {
            return Some(last.1);
        }
        let i = self.points.partition_point(|p| p.0 <= tick);
        let ((t0, v0), (t1, v1)) = (self.points[i - 1], self.points[i]);
        if matches!(self.shape, LaneShape::Step | LaneShape::SmoothStep) || t1 <= t0 {
            return Some(v0);
        }
        let u = (tick.0 - t0.0) as f64 / (t1.0 - t0.0) as f64;
        let u = match self.shape {
            LaneShape::Smooth => u * u * (3.0 - 2.0 * u),
            _ => u,
        };
        Some(v0 + (v1 - v0) * u)
    }

    /// Cuts the lane to `start..=end`, adding a breakpoint with the lane's value at each
    /// cut that falls between two breakpoints. A lane wholly outside is left empty.
    /// Whether `tick` falls strictly inside a ramp between two different values.
    fn cuts_a_ramp(&self, tick: ScoreTick) -> bool {
        self.points
            .windows(2)
            .any(|w| w[0].0 < tick && tick < w[1].0 && w[0].1 != w[1].1)
    }

    /// Turns a smooth lane into a linear one that follows it: each smooth ramp becomes
    /// [`SMOOTH_PIECES`] straight pieces.
    fn linearize(&mut self) {
        let mut points = Vec::with_capacity(self.points.len() * SMOOTH_PIECES);
        for w in self.points.windows(2) {
            let ((t0, v0), (t1, v1)) = (w[0], w[1]);
            points.push((t0, v0));
            if v0 == v1 || t1.0 - t0.0 < SMOOTH_PIECES as i64 {
                continue;
            }
            for k in 1..SMOOTH_PIECES as i64 {
                let tick = ScoreTick(t0.0 + (t1.0 - t0.0) * k / SMOOTH_PIECES as i64);
                if let Some(v) = self.value_at(tick) {
                    points.push((tick, v));
                }
            }
        }
        points.extend(self.points.last().copied());
        self.points = points;
        self.shape = LaneShape::Linear;
    }

    pub fn clip(&mut self, start: ScoreTick, end: ScoreTick) {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else {
            return;
        };
        if last.0 < start || first.0 > end {
            self.points.clear();
            return;
        }
        // What is left of a smooth ramp cut part-way is not a smoothstep from the cut to
        // the next breakpoint, so the lane becomes linear, its smooth ramps sampled densely
        // (as finely as a renderer plays them).
        if self.shape == LaneShape::Smooth && (self.cuts_a_ramp(start) || self.cuts_a_ramp(end)) {
            self.linearize();
        }
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else {
            return;
        };
        let head = (first.0 < start).then(|| self.value_at(start)).flatten();
        let tail = (last.0 > end).then(|| self.value_at(end)).flatten();
        self.points.retain(|p| p.0 >= start && p.0 <= end);
        if let Some(v) = head
            && self.points.first().is_none_or(|p| p.0 > start)
        {
            self.points.insert(0, (start, v));
        }
        if let Some(v) = tail
            && self.points.last().is_none_or(|p| p.0 < end)
        {
            self.points.push((end, v));
        }
    }
}

/// Performance side-table stored on `CompiledWorkspace` per part (keeps `PartScore` & `ToneAtom`
/// 100% struct-literal compatible with downstream crates while preserving full v1 expressiveness).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartPerformanceData {
    /// Modifiers that apply to every tone of the part, after the scoped ones. The compiler
    /// scopes every `with` clause, so this is for performance data built by hand.
    pub modifiers: Vec<PerformModifier>,
    /// `with` clauses, each bound to the notes of the declaration it was written on.
    #[serde(default)]
    pub scopes: Vec<ModifierScope>,
    pub tone_meta: BTreeMap<DefId, TonePerformanceMeta>,
    pub gestures: Vec<ScoreGesture>,
    /// Where each written note comes from, for diagnostics about single notes.
    #[serde(default)]
    pub sources: Vec<NoteSource>,
    #[serde(default)]
    pub tone_sources: BTreeMap<DefId, muz_types::SourceLocation>,
    /// Originating pitch expression when supplied by a numeric or pitch argument.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tone_pitch_sources: BTreeMap<DefId, muz_types::SourceLocation>,
    /// Expression and ordered call sites of composed patterns.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tone_calls: BTreeMap<DefId, Vec<muz_types::SourceLocation>>,
}

fn event_tones(events: &[crate::ScoreEvent]) -> BTreeSet<DefId> {
    events
        .iter()
        .flat_map(|ev| match ev {
            crate::ScoreEvent::Voicing { tones, .. } => tones.iter().map(|t| t.id),
        })
        .collect()
}

impl PartPerformanceData {
    /// Records that the tones of `events` are written by the declaration whose part name
    /// is at `span` in `file`. Nothing is recorded for no tones.
    pub fn push_source(&mut self, file: &str, span: ByteSpan, events: &[crate::ScoreEvent]) {
        let tones = event_tones(events);
        if tones.is_empty() {
            return;
        }
        self.sources.push(NoteSource {
            file: file.to_owned(),
            span,
            tones,
        });
    }

    /// Binds the modifiers of a placed pattern to its tones in `events`, across `span`:
    /// one scope for each pattern scope that reaches a tone (`tone_scopes` gives each
    /// tone's innermost one), nested as in the pattern, and around them `outer` (the
    /// pattern's own modifiers, or the clause of the declaration that placed it), which
    /// reaches every tone. `outer` is written at `outer_source`; a pattern scope with no
    /// source of its own is reported at `fallback`.
    #[allow(clippy::too_many_arguments)]
    pub fn push_placed_scopes(
        &mut self,
        span: TickSpan,
        events: &[crate::ScoreEvent],
        tone_scopes: &BTreeMap<DefId, u32>,
        scopes: &[crate::eval::PatternScope],
        outer: Vec<PerformModifier>,
        outer_source: crate::eval::ModifierSource,
        fallback: (&str, ByteSpan),
    ) {
        let tones = event_tones(events);
        let mut direct: Vec<BTreeSet<DefId>> = vec![BTreeSet::new(); scopes.len()];
        let mut unscoped = BTreeSet::new();
        for tone in tones {
            match tone_scopes.get(&tone) {
                Some(&k) if (k as usize) < scopes.len() => {
                    direct[k as usize].insert(tone);
                }
                _ => {
                    unscoped.insert(tone);
                }
            }
        }
        // A parent always comes after its children, so one pass upward finds every scope
        // that reaches a tone.
        let mut reaches: Vec<bool> = direct.iter().map(|d| !d.is_empty()).collect();
        for k in 0..scopes.len() {
            if reaches[k]
                && let Some(p) = scopes[k].parent
                && let Some(r) = reaches.get_mut(p as usize)
            {
                *r = true;
            }
        }
        let mut index = vec![None; scopes.len()];
        let mut next = self.scopes.len();
        for k in (0..scopes.len()).filter(|&k| reaches[k]) {
            index[k] = Some(next);
            next += 1;
        }
        let outer_index = (!outer.is_empty()).then_some(next);
        for k in (0..scopes.len()).filter(|&k| reaches[k]) {
            let s = &scopes[k];
            let (file, item_spans) = match &s.source {
                Some(src) => (src.file.clone(), src.item_spans.clone()),
                None => (fallback.0.to_owned(), vec![fallback.1; s.modifiers.len()]),
            };
            self.scopes.push(ModifierScope {
                span,
                tones: std::mem::take(&mut direct[k]),
                modifiers: s.modifiers.clone(),
                file,
                item_spans,
                parent: match s.parent {
                    Some(p) => index.get(p as usize).copied().flatten(),
                    None => outer_index,
                },
            });
        }
        if outer_index.is_some() {
            self.scopes.push(ModifierScope {
                span,
                tones: unscoped,
                modifiers: outer,
                file: outer_source.file,
                item_spans: outer_source.item_spans,
                parent: None,
            });
        }
    }

    /// Attaches part-wide default modifiers as an outer scope around every tone of the
    /// part (wrapping any existing root scopes and capturing any unscoped tones).
    pub fn push_part_wide_scope(
        &mut self,
        span: TickSpan,
        events: &[crate::ScoreEvent],
        modifiers: Vec<PerformModifier>,
        source: crate::eval::ModifierSource,
    ) {
        if modifiers.is_empty() {
            return;
        }
        let all_tones = event_tones(events);
        if all_tones.is_empty() {
            return;
        }
        let parent_index = self.scopes.len();
        let mut covered: BTreeSet<DefId> = BTreeSet::new();
        for scope in &mut self.scopes {
            covered.extend(scope.tones.iter().copied());
            if scope.parent.is_none() {
                scope.parent = Some(parent_index);
            }
        }
        let unscoped: BTreeSet<DefId> = all_tones.difference(&covered).copied().collect();
        self.scopes.push(ModifierScope {
            span,
            tones: unscoped,
            modifiers,
            file: source.file,
            item_spans: source.item_spans,
            parent: None,
        });
    }

    /// The source that wrote `tone`, if it is a written note. A later source wins, as an
    /// override replaces earlier notes.
    pub fn source_of(&self, tone: DefId) -> Option<&NoteSource> {
        self.sources.iter().rev().find(|s| s.tones.contains(&tone))
    }

    /// Every modifier on the part, part-wide ones first, then each scope's in order.
    pub fn all_modifiers(&self) -> impl DoubleEndedIterator<Item = &PerformModifier> {
        self.modifiers
            .iter()
            .chain(self.scopes.iter().flat_map(|s| s.modifiers.iter()))
    }
}

/// Result of a programmatic `check <bool_expr>` assertion evaluated during compilation.
///
/// A false assertion is recorded here with `passed == false`; it does not stop
/// compilation. `muz-gates` turns each record into a `GateMetric`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckAssertionResult {
    pub passed: bool,
    /// The message written after the expression, if any.
    pub message: Option<String>,
    pub file: String,
    #[serde(default)]
    pub span: muz_types::ByteSpan,
    /// 1-based source line of the assertion; 0 when the source text is unavailable.
    #[serde(default)]
    pub line: u32,
    /// Both sides of a failed comparison, rendered as `.mz` values.
    #[serde(default)]
    pub comparison: Option<muz_types::GateComparison>,
    /// Left and right operands of a failed comparison when both are numbers,
    /// with tick counts read as quarter-note beats.
    #[serde(default)]
    pub operands: Option<(f64, f64)>,
}

/// Helper for mapping a standard articulation name to default gate scaling, velocity multiplier,
/// and optional GM/library keyswitch hint.
pub fn articulation_effect(name: &str) -> (f32, f32, Option<u8>) {
    let base = name.split('(').next().unwrap_or(name).trim();
    match base.to_ascii_lowercase().as_str() {
        "accent" => (1.0, 1.15, None),
        "staccato" | "stacc" => (0.45, 1.0, None),
        "spiccato" | "spicc" => (0.35, 1.05, None),
        "sautille" => (0.48, 1.0, None),
        "ricochet" => (0.45, 1.0, None),
        "tenuto" => (0.98, 1.02, None),
        "loure" | "portato" => (0.92, 1.0, None),
        "detache" => (0.90, 1.0, None),
        "martele" => (0.76, 1.10, None),
        "marcato" => (0.84, 1.12, None),
        "tremolo" => (0.98, 1.0, None),
        "col_legno" | "clb" => (0.38, 1.0, None),
        "clt" => (0.90, 0.85, None),
        "palm_mute" | "pm" => (0.55, 0.92, None),
        "pizz" | "pizzicato" => (0.90, 0.95, None),
        "snap" | "snap_pizz" | "bartok" => (0.45, 1.15, None),
        "lh_pizz" => (0.50, 0.92, None),
        "retake" => (0.85, 1.0, None),
        "slur" | "legato" => (1.02, 1.0, None),
        _ => (1.0, 1.0, None),
    }
}

/// Convert named MPE expression lane to canonical `PatchOp::NoteExpr` / `VoiceExpression` `ParamIdx`.
pub fn expression_lane_slot(name: &str) -> Option<u16> {
    match name {
        "volume" => Some(0),
        "pan" => Some(1),
        "expression" | "expr" => Some(2),
        "tuning" | "pitch" => Some(3),
        "level" => Some(4),
        "vibrato" => Some(5),
        "brightness" | "timbre" => Some(6),
        "pressure" | "aftertouch" => Some(7),
        _ => None,
    }
}
