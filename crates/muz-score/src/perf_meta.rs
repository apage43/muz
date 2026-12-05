//! Performance modifiers, per-tone expression/articulation metadata, score-level gestures,
//! and programmatic check assertion records shared between `muz-score` and `muz-perform`.

use crate::eval::{DimHint, Value};
use muz_types::{ByteSpan, DefId, ScoreTick, Seconds, StrumDirection, TickSpan};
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
}

/// Names of the built-in modifier constructors, as written in `with` and `.with(...)`.
pub const BUILTIN_MODIFIERS: &[&str] = &[
    "gate",
    "strum",
    "humanize",
    "swing",
    "groove",
    "displace",
    "pocket",
    "rubato",
    "flam",
    "roll",
    "dynamics",
    "pedal",
    "releases",
    "vibrato",
    "slur",
    "accent_bar_start",
];

/// The built-in modifier constructor called `name`, if there is one.
pub fn builtin_modifier_name(name: &str) -> Option<&'static str> {
    BUILTIN_MODIFIERS.iter().copied().find(|m| *m == name)
}

/// What a modifier argument measures. A bare number is read in the unit noted here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModifierArgKind {
    /// A time (`7ms`, `0.02s`); a bare number is seconds.
    Time,
    /// A ratio (`62%`, `0.62`).
    Ratio,
    /// A length in beats (`0.5beats`); a bare number is beats.
    Beats,
    /// A frequency (`5.5Hz`); a bare number is hertz.
    Frequency,
    /// A pitch interval (`30c`, `0.3st`); a bare number is cents.
    Cents,
    /// A pitch interval (`12st`); a bare number is semitones.
    Semitones,
    /// A whole number.
    Count,
    /// `up` or `down`.
    Direction,
    /// A list of times.
    TimeList,
    /// A list of ratios.
    RatioList,
}

impl ModifierArgKind {
    fn describe(self) -> &'static str {
        match self {
            Self::Time => "a time",
            Self::Ratio => "a ratio",
            Self::Beats => "a length in beats",
            Self::Frequency => "a frequency",
            Self::Cents | Self::Semitones => "a pitch interval",
            Self::Count => "a whole number",
            Self::Direction => "`up` or `down`",
            Self::TimeList => "a list of times",
            Self::RatioList => "a list of ratios",
        }
    }
}

/// Why a `with` item or a modifier constructor call was rejected.
#[derive(Clone, Debug, PartialEq)]
pub enum ModifierError {
    /// A `with` item evaluated to something other than a modifier.
    NotAModifier { found: &'static str },
    /// A record in a `with` clause carries a key that is not a vocal synthesis option.
    UnknownSynthOption { name: String },
    UnknownArgument {
        modifier: &'static str,
        name: String,
        expected: Vec<&'static str>,
    },
    DuplicateArgument {
        modifier: &'static str,
        name: String,
    },
    TooManyArguments {
        modifier: &'static str,
        max: usize,
        found: usize,
    },
    WrongKind {
        modifier: &'static str,
        arg: &'static str,
        expected: ModifierArgKind,
        found: &'static str,
    },
    /// The value is not finite or lies outside `min..=max`.
    OutOfRange {
        modifier: &'static str,
        arg: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },
}

impl ModifierError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotAModifier { .. } => "E0355",
            Self::UnknownArgument { .. }
            | Self::UnknownSynthOption { .. }
            | Self::DuplicateArgument { .. }
            | Self::TooManyArguments { .. } => "E0356",
            Self::WrongKind { .. } => "E0357",
            Self::OutOfRange { .. } => "E0358",
        }
    }
}

impl std::fmt::Display for ModifierError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAModifier { found } => {
                write!(f, "`with` item is {found}, not a modifier")
            }
            Self::UnknownSynthOption { name } => {
                write!(f, "`with` record has no vocal synthesis option `{name}`")
            }
            Self::UnknownArgument {
                modifier,
                name,
                expected,
            } => write!(
                f,
                "`{modifier}` has no argument `{name}`; expected: {}",
                expected.join(", ")
            ),
            Self::DuplicateArgument { modifier, name } => {
                write!(f, "`{modifier}` argument `{name}` is given more than once")
            }
            Self::TooManyArguments {
                modifier,
                max,
                found,
            } => write!(
                f,
                "`{modifier}` takes at most {max} positional arguments, found {found}"
            ),
            Self::WrongKind {
                modifier,
                arg,
                expected,
                found,
            } => write!(
                f,
                "`{modifier}` argument `{arg}` expects {}, found {found}",
                expected.describe()
            ),
            Self::OutOfRange {
                modifier,
                arg,
                value,
                min,
                max,
            } => {
                write!(f, "`{modifier}` argument `{arg}` is {value}; ")?;
                if max.is_finite() && min.is_finite() {
                    write!(f, "expected {min} to {max}")
                } else if min.is_finite() {
                    write!(f, "expected a finite value of at least {min}")
                } else if max.is_finite() {
                    write!(f, "expected a finite value of at most {max}")
                } else {
                    write!(f, "expected a finite value")
                }
            }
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
        }
    }

    /// Rejects values the performance layer cannot honour as written, so that nothing is
    /// clamped out of sight. Every constructor and the performance layer call this.
    pub fn check(&self) -> Result<(), ModifierError> {
        let modifier = self.name();
        let within = |arg: &'static str, value: f64, min: f64, max: f64| {
            if value.is_finite() && value >= min && value <= max {
                Ok(())
            } else {
                Err(ModifierError::OutOfRange {
                    modifier,
                    arg,
                    value,
                    min,
                    max,
                })
            }
        };
        const ANY: f64 = f64::INFINITY;
        match self {
            Self::Strum { step_s, .. } => within("step", *step_s, 0.0, ANY),
            Self::Gate { ratio } => within("ratio", *ratio, 0.01, 2.0),
            Self::Humanize {
                timing_s, velocity, ..
            } => {
                within("time", *timing_s, 0.0, ANY)?;
                within("vel", f64::from(*velocity), 0.0, 1.0)
            }
            Self::Swing { ratio, grid_beats } => {
                within("ratio", *ratio, 0.0, 1.0)?;
                within("grid", *grid_beats, MIN_GRID_BEATS, ANY)
            }
            Self::Groove {
                timing_offsets_s,
                velocity_scales,
                grid_beats,
            } => {
                for off in timing_offsets_s {
                    within("timing", *off, -ANY, ANY)?;
                }
                for scale in velocity_scales {
                    within("velocities", f64::from(*scale), 0.0, ANY)?;
                }
                within("grid", *grid_beats, MIN_GRID_BEATS, ANY)
            }
            Self::Displace { offset_s } => within("offset", *offset_s, -ANY, ANY),
            Self::Rubato {
                amount_s,
                period_beats,
            } => {
                within("amount", *amount_s, -ANY, ANY)?;
                within("period", *period_beats, MIN_GRID_BEATS, ANY)
            }
            Self::Flam {
                grace_offset_s,
                velocity_scale,
            } => {
                within("offset", *grace_offset_s, 0.0, ANY)?;
                within("velocity", f64::from(*velocity_scale), 0.0, ANY)
            }
            Self::Roll {
                subdivisions,
                start_vel_scale,
                end_vel_scale,
            } => {
                within("subdivisions", f64::from(*subdivisions), 2.0, 256.0)?;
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
                within("cc", f64::from(*cc), 0.0, 127.0)?;
                within("gap", *re_pedal_gap_s, 0.0, ANY)?;
                within("level", f64::from(*half_pedal), 0.0, 1.0)
            }
            Self::Releases {
                release_pitch_offset,
                velocity_scale,
                duration_s,
            } => {
                within("offset", *release_pitch_offset, -ANY, ANY)?;
                within("velocity", f64::from(*velocity_scale), 0.0, ANY)?;
                within("dur", *duration_s, 0.001, ANY)
            }
            Self::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } => {
                within("rate", *rate_hz, 0.01, ANY)?;
                within("depth", *depth_cents, 0.0, ANY)?;
                within("delay", *delay_s, 0.0, ANY)
            }
            Self::Slur { glide_s } => within("glide", *glide_s, 0.0, ANY),
            Self::AccentBarStart { boost } => within("boost", f64::from(*boost), -1.0, 1.0),
        }
    }
}

/// One formal argument of a modifier constructor.
struct ArgSpec {
    name: &'static str,
    aliases: &'static [&'static str],
    /// Whether the argument may be given by position, in declaration order.
    positional: bool,
}

const fn arg(name: &'static str, aliases: &'static [&'static str]) -> ArgSpec {
    ArgSpec {
        name,
        aliases,
        positional: true,
    }
}

/// Matches positional and named values to `specs`, one slot per formal argument.
fn bind_args<'a>(
    modifier: &'static str,
    specs: &[ArgSpec],
    pos: &'a [Value],
    named: &'a BTreeMap<String, Value>,
) -> Result<Vec<Option<&'a Value>>, ModifierError> {
    let positional: Vec<usize> = (0..specs.len()).filter(|&i| specs[i].positional).collect();
    if pos.len() > positional.len() {
        return Err(ModifierError::TooManyArguments {
            modifier,
            max: positional.len(),
            found: pos.len(),
        });
    }
    let mut bound = vec![None; specs.len()];
    for (value, &slot) in pos.iter().zip(&positional) {
        bound[slot] = Some(value);
    }
    for (name, value) in named {
        let Some(slot) = specs
            .iter()
            .position(|s| s.name == name || s.aliases.contains(&name.as_str()))
        else {
            return Err(ModifierError::UnknownArgument {
                modifier,
                name: name.clone(),
                expected: specs.iter().map(|s| s.name).collect(),
            });
        };
        if bound[slot].is_some() {
            return Err(ModifierError::DuplicateArgument {
                modifier,
                name: name.clone(),
            });
        }
        bound[slot] = Some(value);
    }
    Ok(bound)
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

/// Reads one numeric argument in the unit `kind` documents, or `default` when absent.
fn number_arg(
    modifier: &'static str,
    arg: &'static str,
    kind: ModifierArgKind,
    value: Option<&Value>,
    default: f64,
) -> Result<f64, ModifierError> {
    let value = match value {
        None | Some(Value::Null) => return Ok(default),
        Some(v) => v,
    };
    let read = match (kind, value) {
        (
            ModifierArgKind::Time,
            Value::Num {
                value,
                dim: DimHint::Seconds | DimHint::None,
            },
        )
        | (
            ModifierArgKind::Ratio,
            Value::Num {
                value,
                dim: DimHint::Ratio | DimHint::None,
            },
        )
        | (
            ModifierArgKind::Frequency,
            Value::Num {
                value,
                dim: DimHint::Hz | DimHint::None,
            },
        )
        | (
            ModifierArgKind::Semitones,
            Value::Num {
                value,
                dim: DimHint::Semitones | DimHint::None,
            },
        )
        | (
            ModifierArgKind::Beats | ModifierArgKind::Cents,
            Value::Num {
                value,
                dim: DimHint::None,
            },
        ) => Some(*value),
        (
            ModifierArgKind::Beats,
            Value::Num {
                value,
                dim: DimHint::Ticks,
            },
        ) => Some(value / muz_types::CANONICAL_PPQ as f64),
        (
            ModifierArgKind::Cents,
            Value::Num {
                value,
                dim: DimHint::Semitones,
            },
        ) => Some(value * 100.0),
        (
            ModifierArgKind::Count,
            Value::Num {
                value,
                dim: DimHint::None,
            },
        ) if value.fract() == 0.0 => Some(*value),
        _ => None,
    };
    read.ok_or(ModifierError::WrongKind {
        modifier,
        arg,
        expected: kind,
        found: value_kind(value),
    })
}

/// Reads a list argument whose elements are all `element` values; absent means empty.
fn list_arg(
    modifier: &'static str,
    arg: &'static str,
    kind: ModifierArgKind,
    element: ModifierArgKind,
    value: Option<&Value>,
) -> Result<Vec<f64>, ModifierError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::List(xs)) => xs
            .iter()
            .map(|x| match x {
                Value::Null => Err(ModifierError::WrongKind {
                    modifier,
                    arg,
                    expected: kind,
                    found: value_kind(x),
                }),
                _ => number_arg(modifier, arg, element, Some(x), 0.0).map_err(|_| {
                    ModifierError::WrongKind {
                        modifier,
                        arg,
                        expected: kind,
                        found: value_kind(x),
                    }
                }),
            })
            .collect(),
        Some(other) => Err(ModifierError::WrongKind {
            modifier,
            arg,
            expected: kind,
            found: value_kind(other),
        }),
    }
}

fn direction_arg(
    modifier: &'static str,
    arg: &'static str,
    value: &Value,
) -> Result<StrumDirection, ModifierError> {
    match value {
        Value::Str(s) if s == "up" => Ok(StrumDirection::Up),
        Value::Str(s) if s == "down" => Ok(StrumDirection::Down),
        other => Err(ModifierError::WrongKind {
            modifier,
            arg,
            expected: ModifierArgKind::Direction,
            found: value_kind(other),
        }),
    }
}

/// Builds the built-in modifier `name` from evaluated arguments.
///
/// Returns `None` when `name` is not a modifier constructor, and for `gate(pattern, ...)`,
/// which is the pattern method rather than the modifier. Unknown, repeated and surplus
/// arguments, values of the wrong unit, and values out of range are errors.
pub fn build_modifier(
    name: &str,
    pos: &[Value],
    named: &BTreeMap<String, Value>,
) -> Option<Result<PerformModifier, ModifierError>> {
    let modifier = builtin_modifier_name(name)?;
    if modifier == "gate" && matches!(pos.first(), Some(Value::Pattern(_))) {
        return None;
    }
    Some(build_named_modifier(modifier, pos, named).and_then(|m| m.check().map(|()| m)))
}

fn build_named_modifier(
    modifier: &'static str,
    pos: &[Value],
    named: &BTreeMap<String, Value>,
) -> Result<PerformModifier, ModifierError> {
    use ModifierArgKind as K;
    let num = |arg: &'static str, kind: K, value: Option<&Value>, default: f64| {
        number_arg(modifier, arg, kind, value, default)
    };
    Ok(match modifier {
        "gate" => {
            let a = bind_args(modifier, &[arg("ratio", &[])], pos, named)?;
            PerformModifier::Gate {
                ratio: num("ratio", K::Ratio, a[0], 0.92)?,
            }
        }
        "strum" => {
            // `strum(down 4ms)`: a direction word and a step, in either order.
            let mut direction = None;
            let mut step = None;
            for value in pos {
                let slot_taken = match value {
                    Value::Num { .. } | Value::Null => step.replace(value).is_some(),
                    _ => direction
                        .replace(direction_arg(modifier, "direction", value)?)
                        .is_some(),
                };
                if slot_taken {
                    return Err(ModifierError::TooManyArguments {
                        modifier,
                        max: 2,
                        found: pos.len(),
                    });
                }
            }
            let specs = [
                ArgSpec {
                    positional: false,
                    ..arg("direction", &["dir"])
                },
                ArgSpec {
                    positional: false,
                    ..arg("step", &["time"])
                },
            ];
            let a = bind_args(modifier, &specs, &[], named)?;
            if let Some(value) = a[0] {
                if direction.is_some() {
                    return Err(ModifierError::DuplicateArgument {
                        modifier,
                        name: "direction".to_owned(),
                    });
                }
                direction = Some(direction_arg(modifier, "direction", value)?);
            }
            if a[1].is_some() && step.is_some() {
                return Err(ModifierError::DuplicateArgument {
                    modifier,
                    name: "step".to_owned(),
                });
            }
            PerformModifier::Strum {
                direction: direction.unwrap_or(StrumDirection::Down),
                step_s: num("step", K::Time, step.or(a[1]), 0.004)?,
            }
        }
        "humanize" => {
            let specs = [
                arg("time", &["timing"]),
                arg("vel", &["velocity"]),
                arg("seed", &[]),
            ];
            let a = bind_args(modifier, &specs, pos, named)?;
            let seed = num("seed", K::Count, a[2], 1.0)?;
            // A seed is an exact non-negative integer; 2^53 is the last one a number holds.
            if !(0.0..=9_007_199_254_740_992.0).contains(&seed) {
                return Err(ModifierError::OutOfRange {
                    modifier,
                    arg: "seed",
                    value: seed,
                    min: 0.0,
                    max: 9_007_199_254_740_992.0,
                });
            }
            PerformModifier::Humanize {
                timing_s: num("time", K::Time, a[0], 0.008)?,
                velocity: num("vel", K::Ratio, a[1], 0.06)? as f32,
                seed: seed as u64,
            }
        }
        "swing" => {
            let specs = [arg("ratio", &["amount"]), arg("grid", &[])];
            let a = bind_args(modifier, &specs, pos, named)?;
            PerformModifier::Swing {
                ratio: num("ratio", K::Ratio, a[0], 0.6)?,
                grid_beats: num("grid", K::Beats, a[1], 0.5)?,
            }
        }
        "groove" => {
            let specs = [
                arg("timing", &["offsets"]),
                arg("velocities", &["vel"]),
                arg("grid", &[]),
            ];
            let a = bind_args(modifier, &specs, pos, named)?;
            PerformModifier::Groove {
                timing_offsets_s: list_arg(modifier, "timing", K::TimeList, K::Time, a[0])?,
                velocity_scales: list_arg(modifier, "velocities", K::RatioList, K::Ratio, a[1])?
                    .into_iter()
                    .map(|v| v as f32)
                    .collect(),
                grid_beats: num("grid", K::Beats, a[2], 0.25)?,
            }
        }
        "displace" | "pocket" => {
            let a = bind_args(modifier, &[arg("offset", &[])], pos, named)?;
            PerformModifier::Displace {
                offset_s: num("offset", K::Time, a[0], 0.0)?,
            }
        }
        "rubato" => {
            let specs = [arg("amount", &[]), arg("period", &[])];
            let a = bind_args(modifier, &specs, pos, named)?;
            PerformModifier::Rubato {
                amount_s: num("amount", K::Time, a[0], 0.025)?,
                period_beats: num("period", K::Beats, a[1], 8.0)?,
            }
        }
        "flam" => {
            let specs = [arg("offset", &[]), arg("velocity", &["vel"])];
            let a = bind_args(modifier, &specs, pos, named)?;
            PerformModifier::Flam {
                grace_offset_s: num("offset", K::Time, a[0], 0.025)?,
                velocity_scale: num("velocity", K::Ratio, a[1], 0.55)? as f32,
            }
        }
        "roll" => {
            let specs = [
                arg("subdivisions", &["count"]),
                arg("start", &[]),
                arg("end", &[]),
            ];
            let a = bind_args(modifier, &specs, pos, named)?;
            let subdivisions = num("subdivisions", K::Count, a[0], 4.0)?;
            // Checked before the cast, which would otherwise saturate out of sight.
            if !(2.0..=256.0).contains(&subdivisions) {
                return Err(ModifierError::OutOfRange {
                    modifier,
                    arg: "subdivisions",
                    value: subdivisions,
                    min: 2.0,
                    max: 256.0,
                });
            }
            PerformModifier::Roll {
                subdivisions: subdivisions as u32,
                start_vel_scale: num("start", K::Ratio, a[1], 0.5)? as f32,
                end_vel_scale: num("end", K::Ratio, a[2], 1.0)? as f32,
            }
        }
        "dynamics" => {
            let specs = [arg("start", &["from"]), arg("end", &["to"])];
            if let [Value::Range { start, end, .. }] = pos
                && named.is_empty()
            {
                PerformModifier::Dynamics {
                    start_scale: *start as f32,
                    end_scale: *end as f32,
                }
            } else {
                let a = bind_args(modifier, &specs, pos, named)?;
                PerformModifier::Dynamics {
                    start_scale: num("start", K::Ratio, a[0], 0.7)? as f32,
                    end_scale: num("end", K::Ratio, a[1], 1.0)? as f32,
                }
            }
        }
        "pedal" => {
            let specs = [
                arg("gap", &[]),
                arg("level", &["depth"]),
                ArgSpec {
                    positional: false,
                    ..arg("cc", &[])
                },
            ];
            let a = bind_args(modifier, &specs, pos, named)?;
            let cc = num("cc", K::Count, a[2], 64.0)?;
            if !(0.0..=127.0).contains(&cc) {
                return Err(ModifierError::OutOfRange {
                    modifier,
                    arg: "cc",
                    value: cc,
                    min: 0.0,
                    max: 127.0,
                });
            }
            PerformModifier::Pedal {
                cc: cc as u8,
                re_pedal_gap_s: num("gap", K::Time, a[0], 0.04)?,
                half_pedal: num("level", K::Ratio, a[1], 1.0)? as f32,
            }
        }
        "releases" => {
            let specs = [
                arg("offset", &[]),
                arg("velocity", &["vel"]),
                arg("dur", &["duration"]),
            ];
            let a = bind_args(modifier, &specs, pos, named)?;
            PerformModifier::Releases {
                release_pitch_offset: num("offset", K::Semitones, a[0], 0.0)?,
                velocity_scale: num("velocity", K::Ratio, a[1], 0.45)? as f32,
                duration_s: num("dur", K::Time, a[2], 0.08)?,
            }
        }
        "vibrato" => {
            let specs = [arg("rate", &[]), arg("depth", &[]), arg("delay", &[])];
            let a = bind_args(modifier, &specs, pos, named)?;
            PerformModifier::Vibrato {
                rate_hz: num("rate", K::Frequency, a[0], 5.5)?,
                depth_cents: num("depth", K::Cents, a[1], 25.0)?,
                delay_s: num("delay", K::Time, a[2], 0.18)?,
            }
        }
        "slur" => {
            let a = bind_args(modifier, &[arg("glide", &[])], pos, named)?;
            PerformModifier::Slur {
                glide_s: num("glide", K::Time, a[0], 0.035)?,
            }
        }
        _ => {
            let a = bind_args(modifier, &[arg("boost", &[])], pos, named)?;
            PerformModifier::AccentBarStart {
                boost: num("boost", K::Ratio, a[0], 0.12)? as f32,
            }
        }
    })
}

/// The modifiers of one `with` clause, bound to the notes it was written on: one part
/// declaration (or override) in one section occurrence. A clause never reaches the same
/// part's other declarations or occurrences, and is applied to its notes exactly once.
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
}

/// Per-tone articulation, expression, CC, pitch-bend, and keyswitch metadata keyed by `DefId`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TonePerformanceMeta {
    pub articulation: Option<String>,
    pub tags: Vec<String>,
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
}

impl PartPerformanceData {
    /// Binds one `with` clause to the tones of `events`, the notes its declaration produced
    /// across `span`. `file` and `item_spans` locate each modifier's source (see
    /// [`ModifierScope::item_spans`]). A clause with no modifiers records nothing.
    pub fn push_scope(
        &mut self,
        span: TickSpan,
        events: &[crate::ScoreEvent],
        modifiers: Vec<PerformModifier>,
        file: &str,
        item_spans: Vec<ByteSpan>,
    ) {
        if modifiers.is_empty() {
            return;
        }
        let tones = events
            .iter()
            .flat_map(|ev| match ev {
                crate::ScoreEvent::Voicing { tones, .. } => tones.iter().map(|t| t.id),
            })
            .collect();
        self.scopes.push(ModifierScope {
            span,
            tones,
            modifiers,
            file: file.to_owned(),
            item_spans,
        });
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
    match name.to_ascii_lowercase().as_str() {
        "accent" => (1.0, 1.15, None),
        "staccato" | "stacc" => (0.45, 1.0, None),
        "spiccato" | "spicc" => (0.35, 1.05, None),
        "tenuto" => (0.98, 1.02, None),
        "marcato" => (0.75, 1.18, None),
        "palm_mute" | "pm" => (0.55, 0.92, None),
        "pizz" | "pizzicato" => (0.50, 0.95, None),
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

/// Seconds helper for building `Seconds` cleanly.
pub fn seconds_opt(s: f64) -> Seconds {
    Seconds(s)
}
