//! Performance modifier constructors (`with humanize(...)`, `.with(swing(...))`).
//!
//! Argument names and kinds are checked by the signature table; this module
//! checks units and ranges, so `humanize(timing = 0.02beats)` and `gate(72)`
//! are errors instead of a 19,200-second jitter and a 72x gate.

use super::errors::EvalErrorKind;
use super::{DimHint, Evaluator, Value};
use crate::perf_meta::{ArgUnit, PerformModifier, SwingAnchor};
use muz_types::{CANONICAL_PPQ, StrumDirection};
use std::collections::BTreeMap;

/// Builtin names that construct a modifier.
pub const MODIFIER_NAMES: &[&str] = &[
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
    "smooth_velocity",
];

/// What a modifier or pattern-builder argument means.
#[derive(Clone, Copy)]
pub(super) enum Arg {
    /// A time in seconds (`ms`, `s`) or a plain number of seconds.
    Seconds,
    /// A score duration (`beats`) or a plain number of beats.
    Beats,
    /// A frequency or a plain number of Hz.
    Hz,
    /// An interval: semitones (`st`), cents (`c`) or a plain number of cents.
    Cents,
    /// An interval in semitones, or a plain number of semitones.
    Semitones,
    /// A ratio (`%`) or plain number within the range.
    Ratio(f64, f64),
    /// A whole number within the range.
    Count(f64, f64),
}

impl Arg {
    fn expected(self) -> &'static str {
        match self {
            Self::Seconds => "a time (`ms`, `s`) or a plain number of seconds",
            Self::Beats => "a duration in `beats` or a plain number of beats",
            Self::Hz => "a frequency (`Hz`, `kHz`) or a plain number of Hz",
            Self::Cents => "an interval (`c`, `st`) or a plain number of cents",
            Self::Semitones => "an interval (`st`, `c`) or a plain number of semitones",
            Self::Ratio(..) => "a ratio (`%`) or a plain number",
            Self::Count(..) => "a whole number",
        }
    }

    /// How a value read as this kind of argument is shown in a message.
    fn unit(self) -> ArgUnit {
        match self {
            Self::Seconds => ArgUnit::Seconds,
            Self::Beats => ArgUnit::Beats,
            Self::Hz => ArgUnit::Hz,
            Self::Cents => ArgUnit::Cents,
            Self::Semitones => ArgUnit::Semitones,
            Self::Ratio(..) => ArgUnit::Plain,
            Self::Count(..) => ArgUnit::Whole,
        }
    }
}

/// Where the modifiers of a [`PatternScope`] are written: the module, and the span of the
/// `with` item each modifier came from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModifierSource {
    pub file: String,
    pub item_spans: Vec<muz_types::ByteSpan>,
}

/// Modifiers of a pattern that reach only some of its notes: the notes whose
/// [`PatternNote::scope`](super::PatternNote::scope) is this scope or one nested in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PatternScope {
    pub modifiers: Vec<PerformModifier>,
    /// The scope around this one, whose modifiers run after these; `None` when the
    /// pattern's own `modifiers` are next. Always a later scope of the same pattern.
    pub parent: Option<u32>,
    /// Where the modifiers are written, when that is known.
    pub source: Option<ModifierSource>,
}

/// What replaces one note of a pattern (see [`PatternVal::set_notes_nested`]).
///
/// [`PatternVal::set_notes_nested`]: super::PatternVal::set_notes_nested
// Most parts are `Own` notes; boxing them would allocate once per note.
#[allow(clippy::large_enum_variant)]
pub(super) enum NotesPart {
    /// A note whose scope is one of the pattern's own.
    Own(super::PatternNote),
    /// A pattern standing in for a note that was in scope `within` of the pattern.
    Nested {
        pattern: std::rc::Rc<super::PatternVal>,
        within: Option<u32>,
    },
}

impl super::PatternVal {
    /// This pattern's notes, ready to join a pattern whose scopes are `scopes`. Its scopes
    /// are appended to `scopes`, and its own `modifiers`, if any, become one more scope
    /// around all of its notes (located at `source`), so that they reach no other notes.
    pub fn notes_scoped_into(
        &self,
        scopes: &mut Vec<PatternScope>,
        source: Option<ModifierSource>,
    ) -> Vec<super::PatternNote> {
        let base = scopes.len() as u32;
        let wrap = (!self.modifiers.is_empty()).then(|| base + self.scopes.len() as u32);
        for s in &self.scopes {
            scopes.push(PatternScope {
                parent: s.parent.map(|p| p + base).or(wrap),
                ..s.clone()
            });
        }
        if wrap.is_some() {
            scopes.push(PatternScope {
                modifiers: self.modifiers.clone(),
                parent: None,
                source,
            });
        }
        self.notes
            .iter()
            .map(|n| {
                let mut nested = n.clone();
                // Keep the original note for navigation. A composed note
                // still reports performance errors at its placement.
                if let Some(loc) = nested.source.take()
                    && nested.calls.0.is_empty()
                {
                    nested.calls.0.push(loc);
                }
                nested.scope = n.scope.map(|s| s + base).or(wrap);
                nested
            })
            .collect()
    }

    /// Replaces the pattern's notes with `parts`, in order. An [`NotesPart::Own`] note keeps
    /// its scope in this pattern. A [`NotesPart::Nested`] pattern (one that replaces a note
    /// in `flat_map_notes`) brings its own scopes and modifiers, nested inside the scope of
    /// the note it replaces: its modifiers reach only its notes, and whatever reached the
    /// replaced note reaches them afterwards.
    pub(super) fn set_notes_nested(&mut self, parts: Vec<NotesPart>) {
        // Nested scopes go before this pattern's own, so that every parent stays later
        // than its children.
        let mut nested: Vec<PatternScope> = Vec::new();
        let mut roots: Vec<(usize, Option<u32>)> = Vec::new();
        // Each note, and whether its scope indexes `nested` (else this pattern's scopes).
        let mut notes: Vec<(super::PatternNote, bool)> = Vec::new();
        for part in parts {
            match part {
                NotesPart::Own(n) => notes.push((n, false)),
                NotesPart::Nested { pattern, within } => {
                    let before = nested.len();
                    let sub = pattern.notes_scoped_into(&mut nested, None);
                    roots.extend(
                        (before..nested.len())
                            .filter(|&k| nested[k].parent.is_none())
                            .map(|k| (k, within)),
                    );
                    for n in sub {
                        if n.scope.is_some() {
                            notes.push((n, true));
                        } else {
                            notes.push((super::PatternNote { scope: within, ..n }, false));
                        }
                    }
                }
            }
        }
        let shift = nested.len() as u32;
        for (k, within) in roots {
            nested[k].parent = within.map(|w| w + shift);
        }
        nested.extend(self.scopes.drain(..).map(|s| PatternScope {
            parent: s.parent.map(|p| p + shift),
            ..s
        }));
        self.scopes = nested;
        self.notes = notes
            .into_iter()
            .map(|(n, in_nested)| {
                if in_nested {
                    n
                } else {
                    super::PatternNote {
                        scope: n.scope.map(|s| s + shift),
                        ..n
                    }
                }
            })
            .collect();
    }

    /// Every modifier of the pattern, scoped ones first.
    pub fn all_modifiers(&self) -> impl Iterator<Item = &PerformModifier> {
        self.scopes
            .iter()
            .flat_map(|s| s.modifiers.iter())
            .chain(&self.modifiers)
    }
}

/// Whether `expr` is a call written with the name of a built-in modifier (`flam(30ms)`).
pub(super) fn is_builtin_modifier_call(expr: &muz_syntax::ast::Expr) -> bool {
    use muz_syntax::ast::ExprKind;
    matches!(&expr.kind, ExprKind::Call { callee, .. }
        if matches!(&callee.kind, ExprKind::Ident(name) if MODIFIER_NAMES.contains(&name.as_str())))
}

impl Evaluator {
    /// Evaluates one item written in `with` position: a pattern's `.with(...)` argument or
    /// an item of a `with` clause. A call written with a built-in modifier's name resolves
    /// to that constructor even when an imported module binds the same name. Anything
    /// nested deeper (a list literal's items, a helper's body) is ordinary evaluation.
    pub(super) fn eval_with_position(
        &mut self,
        expr: &muz_syntax::ast::Expr,
        locals: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        if is_builtin_modifier_call(expr) {
            self.builtin_modifier_first = true;
        }
        let result = self.eval_expr(expr, locals);
        self.builtin_modifier_first = false;
        self.lower_with_functions(expr, result?)
    }

    /// A function in `with` position is a performance modifier: it is lowered to a
    /// [`PerformModifier::Function`], or is an error naming why it cannot be. A list's
    /// functions are lowered item by item.
    fn lower_with_functions(
        &mut self,
        expr: &muz_syntax::ast::Expr,
        value: Value,
    ) -> Result<Value, String> {
        use muz_syntax::ast::ExprKind;
        match value {
            Value::Closure(cl) => {
                let name = match &expr.kind {
                    ExprKind::Ident(name) => name.clone(),
                    ExprKind::Field { field, .. } => field.name.clone(),
                    ExprKind::Call { callee, .. } => match &callee.kind {
                        ExprKind::Ident(name) => name.clone(),
                        ExprKind::Field { field, .. } => field.name.clone(),
                        _ => "fn".to_owned(),
                    },
                    _ => "fn".to_owned(),
                };
                let lowered = self.lower_perform_fn(&name, &cl, expr.span)?;
                Ok(Value::Modifier(PerformModifier::Function(Box::new(
                    lowered,
                ))))
            }
            Value::List(items) if items.iter().any(|v| matches!(v, Value::Closure(_))) => {
                let written = match &expr.kind {
                    ExprKind::List(xs) if xs.len() == items.len() => Some(xs),
                    _ => None,
                };
                let mut out = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    let at = written.map_or(expr, |xs| &xs[i]);
                    out.push(self.lower_with_functions(at, item.clone())?);
                }
                Ok(Value::list(out))
            }
            other => Ok(other),
        }
    }

    /// Evaluates the arguments of method `method` called on `receiver`. A pattern's
    /// `.with(...)` arguments are in `with` position (see [`Self::eval_with_position`]).
    pub(super) fn eval_method_args(
        &mut self,
        receiver: &Value,
        method: &str,
        callee: Option<&str>,
        args: &[muz_syntax::ast::CallArg],
        locals: &BTreeMap<String, Value>,
    ) -> Result<(Vec<Value>, BTreeMap<String, Value>), String> {
        if !(matches!(receiver, Value::Pattern(_)) && method == "with") {
            return self.eval_args(callee, args, locals);
        }
        let mut pos = Vec::new();
        let mut named = BTreeMap::new();
        for a in args {
            let v = self.eval_with_position(&a.value, locals)?;
            match &a.name {
                Some(n) => {
                    if named.insert(n.name.clone(), v).is_some() {
                        return self.fail(EvalErrorKind::DuplicateArgument {
                            callee: "pattern.with".to_owned(),
                            name: n.name.clone(),
                        });
                    }
                }
                None => pos.push(v),
            }
        }
        Ok((pos, named))
    }

    /// The argument written by one of `names` or at position `index`, with
    /// the name it is reported under. `null` counts as not given.
    fn modifier_arg<'a>(
        pos: &'a [Value],
        named: &'a BTreeMap<String, Value>,
        index: Option<usize>,
        names: &[&'static str],
    ) -> Option<(&'static str, &'a Value)> {
        names
            .iter()
            .find_map(|n| named.get(*n))
            .or_else(|| index.and_then(|i| pos.get(i)))
            .filter(|v| !matches!(v, Value::Null))
            .map(|v| (names[0], v))
    }

    /// The value of argument `name` of modifier `callee` read as `arg`.
    pub(super) fn modifier_number(
        &mut self,
        callee: &str,
        name: &str,
        value: &Value,
        arg: Arg,
    ) -> Result<f64, String> {
        let Value::Num { value, dim } = value else {
            return self.fail(EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: name.to_owned(),
                expected: arg.expected(),
                found: value.type_name(),
            });
        };
        let (value, dim) = (*value, *dim);
        let read = match (arg, dim) {
            (Arg::Seconds, DimHint::None | DimHint::Seconds)
            | (Arg::Hz, DimHint::None | DimHint::Hz)
            | (Arg::Semitones, DimHint::None | DimHint::Semitones)
            | (Arg::Cents, DimHint::None)
            | (Arg::Beats, DimHint::None)
            | (Arg::Ratio(..), DimHint::None | DimHint::Ratio)
            | (Arg::Count(..), DimHint::None) => Some(value),
            (Arg::Cents, DimHint::Semitones) => Some(value * 100.0),
            (Arg::Beats, DimHint::Ticks) => Some(value / CANONICAL_PPQ as f64),
            _ => None,
        };
        let Some(read) = read else {
            return self.fail(EvalErrorKind::ArgumentUnit {
                callee: callee.to_owned(),
                name: name.to_owned(),
                expected: arg.expected(),
                found: dim.label(),
            });
        };
        let in_range = match arg {
            Arg::Ratio(min, max) => (min..=max).contains(&read),
            Arg::Count(min, max) => read.fract() == 0.0 && (min..=max).contains(&read),
            _ => read.is_finite(),
        };
        if !in_range {
            let (min, max) = match arg {
                Arg::Ratio(min, max) | Arg::Count(min, max) => (min, max),
                _ => (f64::NEG_INFINITY, f64::INFINITY),
            };
            return self.fail(EvalErrorKind::ArgumentRange {
                callee: callee.to_owned(),
                name: name.to_owned(),
                value: read,
                min,
                max,
                unit: arg.unit(),
            });
        }
        Ok(read)
    }

    /// The argument read as `arg`, or `default` when it is not given.
    #[allow(clippy::too_many_arguments)] // a call's parts plus the argument being read
    pub(super) fn modifier_value(
        &mut self,
        callee: &str,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
        index: Option<usize>,
        names: &[&'static str],
        arg: Arg,
        default: f64,
    ) -> Result<f64, String> {
        match Self::modifier_arg(pos, named, index, names) {
            Some((name, value)) => self.modifier_number(callee, name, value, arg),
            None => Ok(default),
        }
    }

    /// A list argument whose items are each read as `arg`.
    fn modifier_list(
        &mut self,
        callee: &str,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
        index: usize,
        names: &[&'static str],
        arg: Arg,
    ) -> Result<Vec<f64>, String> {
        let Some((name, value)) = Self::modifier_arg(pos, named, Some(index), names) else {
            return Ok(Vec::new());
        };
        let Value::List(items) = value else {
            return self.fail(EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: name.to_owned(),
                expected: "a list of numbers",
                found: value.type_name(),
            });
        };
        let items = items.clone();
        items
            .iter()
            .map(|item| self.modifier_number(callee, name, item, arg))
            .collect()
    }

    /// `strum`: a direction (`up`, `down`) and a step time, each at most once. Written
    /// positionally the direction comes first (`strum(up 4ms)`, `strum(down, 4ms)`,
    /// `strum(4ms)`); by keyword as `direction`/`dir` and `step`/`time`. Anything else,
    /// such as a second step time or a number where the direction goes, is an error.
    fn build_strum(
        &mut self,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
    ) -> Result<PerformModifier, String> {
        const N: &str = "strum";
        let as_direction = |v: &Value| match v.as_str() {
            Some("up") => Some(StrumDirection::Up),
            Some("down") => Some(StrumDirection::Down),
            _ => None,
        };
        let mut direction: Option<StrumDirection> = None;
        let mut step: Option<f64> = None;
        let given: Vec<&Value> = pos.iter().filter(|v| !matches!(v, Value::Null)).collect();
        match given.as_slice() {
            [] => {}
            [only] => match as_direction(only) {
                Some(d) => direction = Some(d),
                None if matches!(only, Value::Num { .. }) => {
                    step = Some(self.modifier_number(N, "step", only, Arg::Seconds)?);
                }
                None => {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: N.to_owned(),
                        name: "direction".to_owned(),
                        expected: "`up`, `down` or a step time",
                        found: only.type_name(),
                    });
                }
            },
            [first, second] => {
                let Some(d) = as_direction(first) else {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: N.to_owned(),
                        name: "direction".to_owned(),
                        expected: "`up` or `down` before the step time",
                        found: first.type_name(),
                    });
                };
                direction = Some(d);
                if !matches!(second, Value::Num { .. }) {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: N.to_owned(),
                        name: "step".to_owned(),
                        expected: Arg::Seconds.expected(),
                        found: second.type_name(),
                    });
                }
                step = Some(self.modifier_number(N, "step", second, Arg::Seconds)?);
            }
            _ => {
                return self.fail(EvalErrorKind::TooManyArguments {
                    callee: N.to_owned(),
                    max: 2,
                    found: given.len(),
                });
            }
        }
        if let Some((arg, v)) = self.strum_keyword(named, ["direction", "dir"])? {
            if direction.is_some() {
                return self.fail(EvalErrorKind::DuplicateArgument {
                    callee: N.to_owned(),
                    name: arg.to_owned(),
                });
            }
            match as_direction(v) {
                Some(d) => direction = Some(d),
                None => {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: N.to_owned(),
                        name: arg.to_owned(),
                        expected: "`up` or `down`",
                        found: v.type_name(),
                    });
                }
            }
        }
        if let Some((arg, v)) = self.strum_keyword(named, ["step", "time"])? {
            if step.is_some() {
                return self.fail(EvalErrorKind::DuplicateArgument {
                    callee: N.to_owned(),
                    name: arg.to_owned(),
                });
            }
            step = Some(self.modifier_number(N, arg, v, Arg::Seconds)?);
        }
        Ok(PerformModifier::Strum {
            direction: direction.unwrap_or(StrumDirection::Down),
            step_s: step.unwrap_or(0.004),
        })
    }

    /// The `strum` keyword argument written under either of `names` (its name and its
    /// alias), or none. Writing both is a duplicate, as it is for every other modifier.
    fn strum_keyword<'a>(
        &mut self,
        named: &'a BTreeMap<String, Value>,
        names: [&'static str; 2],
    ) -> Result<Option<(&'static str, &'a Value)>, String> {
        let written: Vec<&'static str> = names
            .into_iter()
            .filter(|n| named.get(*n).is_some_and(|v| !matches!(v, Value::Null)))
            .collect();
        if let [_, second] = written.as_slice() {
            return self.fail(EvalErrorKind::DuplicateArgument {
                callee: "strum".to_owned(),
                name: (*second).to_owned(),
            });
        }
        Ok(Self::modifier_arg(&[], named, None, &names))
    }

    /// Parses a note-class filter argument: a single string (`"mute"`) or a list of strings
    /// (`["mute", "ghost"]`).
    pub(super) fn modifier_classes(
        &mut self,
        callee: &str,
        arg_name: &str,
        value: &Value,
    ) -> Result<Vec<String>, String> {
        match value {
            Value::Null => Ok(Vec::new()),
            Value::Str(s) => Ok(vec![s.clone()]),
            Value::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items.iter() {
                    match item {
                        Value::Str(s) => out.push(s.clone()),
                        other => {
                            return self.fail(EvalErrorKind::ArgumentType {
                                callee: callee.to_owned(),
                                name: arg_name.to_owned(),
                                expected: "a note-class name or list of names",
                                found: other.type_name(),
                            });
                        }
                    }
                }
                Ok(out)
            }
            other => self.fail(EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: arg_name.to_owned(),
                expected: "a note-class name or list of names",
                found: other.type_name(),
            }),
        }
    }

    /// Wraps a modifier, list of modifiers, or performance function with `except` / `only`
    /// note-class filters (`exempt(mod, ["mute", "ghost"])`, `only(mod, "sustained")`).
    pub(super) fn wrap_modifier_filter(
        &mut self,
        callee: &str,
        target: Value,
        except: Vec<String>,
        only: Vec<String>,
    ) -> Result<Value, String> {
        if except.is_empty() && only.is_empty() {
            return Ok(target);
        }
        match target {
            Value::Modifier(m) => Ok(Value::Modifier(PerformModifier::Filtered {
                modifier: Box::new(m),
                except,
                only,
            })),
            Value::Closure(cl) => {
                let lowered = self.lower_perform_fn(callee, &cl, muz_types::ByteSpan::default())?;
                Ok(Value::Modifier(PerformModifier::Filtered {
                    modifier: Box::new(PerformModifier::Function(Box::new(lowered))),
                    except,
                    only,
                }))
            }
            Value::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items.iter() {
                    out.push(self.wrap_modifier_filter(
                        callee,
                        item.clone(),
                        except.clone(),
                        only.clone(),
                    )?);
                }
                Ok(Value::list(out))
            }
            other => self.fail(EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: "modifier".to_owned(),
                expected: "a modifier, list of modifiers, or function",
                found: other.type_name(),
            }),
        }
    }

    pub(super) fn build_modifier(
        &mut self,
        name: &str,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
    ) -> Result<PerformModifier, String> {
        // Velocity scales may lift as well as soften; absolute levels stay in 0..1.
        const SCALE: Arg = Arg::Ratio(0.0, 2.0);
        const LEVEL: Arg = Arg::Ratio(0.0, 1.0);
        let n = name;
        let modifier = match name {
            "gate" => PerformModifier::Gate {
                ratio: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["ratio"],
                    Arg::Ratio(0.01, 2.0),
                    0.92,
                )?,
            },
            "strum" => self.build_strum(pos, named)?,
            "humanize" => PerformModifier::Humanize {
                timing_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["timing", "time"],
                    Arg::Seconds,
                    0.008,
                )?,
                velocity: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(1),
                    &["velocity", "vel"],
                    LEVEL,
                    0.06,
                )? as f32,
                seed: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(2),
                    &["seed"],
                    Arg::Count(0.0, u32::MAX.into()),
                    1.0,
                )? as u64,
            },
            "swing" => {
                let anchor = match Self::modifier_arg(pos, named, None, &["anchor"]) {
                    None => SwingAnchor::Bar,
                    Some((arg_name, val)) => match val.as_str() {
                        Some("bar") => SwingAnchor::Bar,
                        Some("section") => SwingAnchor::Section,
                        Some("beat" | "piece" | "global") => SwingAnchor::Beat,
                        _ => {
                            return self.fail(EvalErrorKind::ArgumentType {
                                callee: n.to_owned(),
                                name: arg_name.to_owned(),
                                expected: "`\"bar\"`, `\"section\"`, or `\"beat\"`",
                                found: val.type_name(),
                            });
                        }
                    },
                };
                let phase_beats =
                    self.modifier_value(n, pos, named, None, &["phase"], Arg::Beats, 0.0)?;
                PerformModifier::Swing {
                    ratio: self.modifier_value(
                        n,
                        pos,
                        named,
                        Some(0),
                        &["ratio", "amount"],
                        LEVEL,
                        0.6,
                    )?,
                    // Ranges the performance layer cannot honour are rejected by
                    // `PerformModifier::check`, never clamped here.
                    grid_beats: self.modifier_value(
                        n,
                        pos,
                        named,
                        Some(1),
                        &["grid"],
                        Arg::Beats,
                        0.5,
                    )?,
                    anchor,
                    phase_beats,
                }
            }
            "groove" => PerformModifier::Groove {
                timing_offsets_s: self.modifier_list(
                    n,
                    pos,
                    named,
                    0,
                    &["timing", "offsets"],
                    Arg::Seconds,
                )?,
                velocity_scales: self
                    .modifier_list(n, pos, named, 1, &["velocities", "vel"], SCALE)?
                    .into_iter()
                    .map(|v| v as f32)
                    .collect(),
                grid_beats: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(2),
                    &["grid"],
                    Arg::Beats,
                    0.25,
                )?,
            },
            "displace" | "pocket" => PerformModifier::Displace {
                offset_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["offset"],
                    Arg::Seconds,
                    0.0,
                )?,
            },
            "rubato" => PerformModifier::Rubato {
                amount_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["amount"],
                    Arg::Seconds,
                    0.025,
                )?,
                period_beats: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(1),
                    &["period"],
                    Arg::Beats,
                    8.0,
                )?,
            },
            "flam" => PerformModifier::Flam {
                grace_offset_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["offset"],
                    Arg::Seconds,
                    0.025,
                )?,
                velocity_scale: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(1),
                    &["velocity", "vel"],
                    SCALE,
                    0.55,
                )? as f32,
            },
            "roll" => PerformModifier::Roll {
                subdivisions: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["subdivisions", "count"],
                    Arg::Count(2.0, 64.0),
                    4.0,
                )? as u32,
                start_vel_scale: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(1),
                    &["start"],
                    SCALE,
                    0.5,
                )? as f32,
                end_vel_scale: self.modifier_value(n, pos, named, Some(2), &["end"], SCALE, 1.0)?
                    as f32,
            },
            "dynamics" => {
                if let Some(Value::Range { start, end, dim }) =
                    Self::modifier_arg(pos, named, Some(0), &["start", "from"]).map(|(_, v)| v)
                {
                    let (start, end, dim) = (*start, *end, *dim);
                    let lo =
                        self.modifier_number(n, "start", &Value::Num { value: start, dim }, SCALE)?;
                    let hi =
                        self.modifier_number(n, "end", &Value::Num { value: end, dim }, SCALE)?;
                    PerformModifier::Dynamics {
                        start_scale: lo as f32,
                        end_scale: hi as f32,
                    }
                } else {
                    PerformModifier::Dynamics {
                        start_scale: self.modifier_value(
                            n,
                            pos,
                            named,
                            Some(0),
                            &["start", "from"],
                            SCALE,
                            0.7,
                        )? as f32,
                        end_scale: self.modifier_value(
                            n,
                            pos,
                            named,
                            Some(1),
                            &["end", "to"],
                            SCALE,
                            1.0,
                        )? as f32,
                    }
                }
            }
            "pedal" => PerformModifier::Pedal {
                cc: self.modifier_value(
                    n,
                    pos,
                    named,
                    None,
                    &["cc"],
                    Arg::Count(0.0, 127.0),
                    64.0,
                )? as u8,
                re_pedal_gap_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["gap"],
                    Arg::Seconds,
                    0.04,
                )?,
                half_pedal: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(1),
                    &["level", "depth"],
                    LEVEL,
                    1.0,
                )? as f32,
            },
            "releases" => PerformModifier::Releases {
                release_pitch_offset: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["offset"],
                    Arg::Semitones,
                    0.0,
                )?,
                velocity_scale: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(1),
                    &["velocity", "vel"],
                    SCALE,
                    0.45,
                )? as f32,
                duration_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(2),
                    &["dur", "duration"],
                    Arg::Seconds,
                    0.08,
                )?,
            },
            "vibrato" => PerformModifier::Vibrato {
                rate_hz: self.modifier_value(n, pos, named, Some(0), &["rate"], Arg::Hz, 5.5)?,
                depth_cents: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(1),
                    &["depth"],
                    Arg::Cents,
                    25.0,
                )?,
                delay_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(2),
                    &["delay"],
                    Arg::Seconds,
                    0.18,
                )?,
            },
            "slur" => PerformModifier::Slur {
                glide_s: self.modifier_value(
                    n,
                    pos,
                    named,
                    Some(0),
                    &["glide"],
                    Arg::Seconds,
                    0.035,
                )?,
            },
            "accent_bar_start" => PerformModifier::AccentBarStart {
                boost: self.modifier_value(n, pos, named, Some(0), &["boost"], LEVEL, 0.12)? as f32,
            },
            "smooth_velocity" => PerformModifier::SmoothVelocity {
                weight: self.modifier_value(n, pos, named, Some(0), &["weight"], LEVEL, 0.5)?
                    as f32,
            },
            other => unreachable!("`{other}` is listed in MODIFIER_NAMES"),
        };
        let except = match named.get("except") {
            Some(v) => self.modifier_classes(n, "except", v)?,
            None => Vec::new(),
        };
        let only = match named.get("only") {
            Some(v) => self.modifier_classes(n, "only", v)?,
            None => Vec::new(),
        };
        let modifier = if !except.is_empty() || !only.is_empty() {
            PerformModifier::Filtered {
                modifier: Box::new(modifier),
                except,
                only,
            }
        } else {
            modifier
        };
        // What the performance layer cannot honour as written (a zero grid,
        // a negative time) is an error here too, never clamped.
        match modifier.check() {
            Ok(()) => Ok(modifier),
            Err(crate::perf_meta::ModifierError::OutOfRange {
                modifier,
                arg,
                value,
                min,
                max,
                unit,
            }) => self.fail(EvalErrorKind::ArgumentRange {
                callee: modifier.to_owned(),
                name: arg.to_owned(),
                value,
                min,
                max,
                unit,
            }),
            Err(other) => Err(other.to_string()),
        }
    }
}
