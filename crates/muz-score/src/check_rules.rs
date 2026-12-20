//! Lowering of `check <target>: rule(...), ...` declarations to [`GateRule`]s and of
//! `check <expr>` assertions to [`CheckAssertionResult`]s.
//!
//! Lowering is total: every written rule becomes a `GateRule` or a typed
//! [`CheckError`]. No default is substituted for an argument that was written,
//! and the comparator on a numeric argument (`< x`, `> x`, `a .. b`) is kept.

use crate::eval::{DimHint, Value};
use crate::perf_meta::CheckAssertionResult;
use muz_syntax::{BinaryOp, CallArg, CheckRuleAst, Expr, ExprKind, Ident, UnaryOp, UnitSuffix};
use muz_types::DiagCode;
use muz_types::{
    ByteSpan, CANONICAL_PPQ, Diagnostic, DiagnosticSeverity, GateBound, GateCompareOp,
    GateComparison, GateDecl, GateRule, GateScope, SourceLocation,
};

/// The unit a rule argument is measured in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckUnit {
    Seconds,
    Beats,
    Pitch,
    Lufs,
    Lu,
    DbTp,
    Db,
    Hz,
    Correlation,
}

impl CheckUnit {
    /// A dimensionless number is read in the rule's own unit; any other
    /// dimension must match.
    fn accepts_dim(self, dim: DimHint) -> bool {
        dim == DimHint::None
            || dim
                == match self {
                    Self::Seconds => DimHint::Seconds,
                    Self::Beats => DimHint::Ticks,
                    Self::Pitch => DimHint::Pitch,
                    Self::Lufs | Self::Lu | Self::DbTp | Self::Db => DimHint::Db,
                    Self::Hz => DimHint::Hz,
                    Self::Correlation => DimHint::Ratio,
                }
    }

    /// The decibel-family suffixes share one dimension, so a decibel argument
    /// is also checked by the suffix written on its literals. Plain `dB` reads
    /// as a peak or a loudness range; loudness itself needs `LUFS`.
    fn accepts_suffix(self, suffix: UnitSuffix) -> bool {
        use UnitSuffix as S;
        let decibel_unit = matches!(self, Self::Lufs | Self::Lu | Self::DbTp | Self::Db);
        if !decibel_unit || !matches!(suffix, S::Db | S::DbTp | S::Lufs | S::Lu) {
            return true;
        }
        matches!(
            (self, suffix),
            (Self::Lufs, S::Lufs)
                | (Self::Lu, S::Lu | S::Db)
                | (Self::DbTp, S::DbTp | S::Db)
                | (Self::Db, S::Db)
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Seconds => "a time in `s` or `ms`",
            Self::Beats => "a length in `beats` or `ticks`",
            Self::Pitch => "a pitch",
            Self::Lufs => "`LUFS`",
            Self::Lu => "`LU`",
            Self::DbTp => "`dBTP`",
            Self::Db => "`dB`",
            Self::Hz => "`Hz`",
            Self::Correlation => "a correlation from -1 to 1",
        }
    }
}

/// How a numeric rule argument was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgForm {
    /// A bare value.
    Scalar,
    /// `< x` or `<= x`.
    Ceiling,
    /// `> x` or `>= x`.
    Floor,
    /// `a .. b`.
    Window,
}

impl ArgForm {
    fn label(self) -> &'static str {
        match self {
            Self::Scalar => "a bare value",
            Self::Ceiling => "`< x`",
            Self::Floor => "`> x`",
            Self::Window => "`a .. b`",
        }
    }
}

/// The unit found where another was expected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoundUnit {
    Dim(DimHint),
    Suffix(UnitSuffix),
}

impl FoundUnit {
    fn label(self) -> &'static str {
        match self {
            Self::Dim(DimHint::None) => "a bare number",
            Self::Dim(DimHint::Ticks) => "a length in beats",
            Self::Dim(DimHint::Seconds) => "a time",
            Self::Dim(DimHint::Hz) => "a frequency",
            Self::Dim(DimHint::Db) => "a level in dB",
            Self::Dim(DimHint::Ratio) => "a ratio",
            Self::Dim(DimHint::Bpm) => "a tempo",
            Self::Dim(DimHint::Semitones) => "an interval",
            Self::Dim(DimHint::Pitch) => "a pitch",
            Self::Suffix(UnitSuffix::Db) => "`dB`",
            Self::Suffix(UnitSuffix::DbTp) => "`dBTP`",
            Self::Suffix(UnitSuffix::Lufs) => "`LUFS`",
            Self::Suffix(UnitSuffix::Lu) => "`LU`",
            Self::Suffix(_) => "another unit",
        }
    }
}

/// Why a bound that was written cannot be used.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InvalidBound {
    /// `a .. b` with `a > b`.
    Inverted {
        min: f64,
        max: f64,
    },
    NotFinite,
    /// Outside the values the measurement can take.
    OutOfRange {
        min: f64,
        max: f64,
    },
    /// Zero or negative where only a positive value has meaning.
    NotPositive,
    EmptyBand,
    Negative,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CheckErrorKind {
    UnknownRule {
        name: String,
        candidates: Vec<&'static str>,
    },
    ArgumentCount {
        rule: &'static str,
        min: usize,
        max: usize,
        found: usize,
    },
    UnknownArgument {
        rule: &'static str,
        name: String,
        valid: Vec<&'static str>,
    },
    DuplicateArgument {
        rule: &'static str,
        name: &'static str,
    },
    WrongUnit {
        rule: &'static str,
        arg: &'static str,
        expected: CheckUnit,
        found: FoundUnit,
    },
    UnsupportedForm {
        rule: &'static str,
        arg: &'static str,
        accepted: &'static [ArgForm],
        found: ArgForm,
    },
    NotNumeric {
        rule: &'static str,
        arg: &'static str,
        found: &'static str,
    },
    ArgumentEval {
        rule: &'static str,
        arg: &'static str,
        message: String,
    },
    InvalidBound {
        rule: &'static str,
        arg: &'static str,
        reason: InvalidBound,
    },
    UnknownTarget {
        target: String,
        candidates: Vec<String>,
    },
    /// A score rule on a bus or on `master`, which play no part.
    TargetHasNoPart {
        target: String,
        rule: &'static str,
    },
    InvalidScope {
        rule: &'static str,
    },
    UnknownSection {
        rule: &'static str,
        section: String,
        available: Vec<String>,
    },
    AssertionNotBool {
        found: &'static str,
    },
    /// The message after `check <expr>,` is not a string.
    AssertionMessageNotString {
        found: &'static str,
    },
    AssertionEval {
        message: String,
        /// The evaluator's own code for the failure, when it has one (`E0357` for
        /// runaway recursion, `E0320` for an undefined name, ...).
        code: Option<DiagCode>,
    },
}

/// A check declaration that cannot be lowered, with the span of the offending text.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckError {
    pub kind: CheckErrorKind,
    pub file: String,
    pub span: ByteSpan,
}

impl CheckError {
    pub fn code(&self) -> DiagCode {
        match self.kind {
            CheckErrorKind::AssertionEval { code, .. } => code.unwrap_or(DiagCode::E0401),
            CheckErrorKind::UnknownRule { .. } => DiagCode::E0410,
            CheckErrorKind::ArgumentCount { .. } => DiagCode::E0411,
            CheckErrorKind::UnknownArgument { .. } => DiagCode::E0412,
            CheckErrorKind::DuplicateArgument { .. } => DiagCode::E0413,
            CheckErrorKind::WrongUnit { .. } => DiagCode::E0414,
            CheckErrorKind::UnsupportedForm { .. } => DiagCode::E0415,
            CheckErrorKind::NotNumeric { .. } => DiagCode::E0416,
            CheckErrorKind::ArgumentEval { .. } => DiagCode::E0417,
            CheckErrorKind::InvalidBound { .. } => DiagCode::E0418,
            CheckErrorKind::UnknownTarget { .. } => DiagCode::E0419,
            CheckErrorKind::TargetHasNoPart { .. } => DiagCode::E0420,
            CheckErrorKind::InvalidScope { .. } | CheckErrorKind::UnknownSection { .. } => {
                DiagCode::E0421
            }
            CheckErrorKind::AssertionNotBool { .. } => DiagCode::E0422,
            CheckErrorKind::AssertionMessageNotString { .. } => DiagCode::E0423,
        }
    }

    pub fn message(&self) -> String {
        fn list(items: &[impl AsRef<str>]) -> String {
            items
                .iter()
                .map(|s| format!("`{}`", s.as_ref()))
                .collect::<Vec<_>>()
                .join(", ")
        }
        fn hint(candidates: &[impl AsRef<str>]) -> String {
            if candidates.is_empty() {
                String::new()
            } else {
                format!("; did you mean {}?", list(candidates))
            }
        }
        match &self.kind {
            CheckErrorKind::UnknownRule { name, candidates } => {
                format!("unknown check rule `{name}`{}", hint(candidates))
            }
            CheckErrorKind::ArgumentCount {
                rule,
                min,
                max,
                found,
            } => {
                let expected = if min == max {
                    format!("{min}")
                } else {
                    format!("{min} to {max}")
                };
                format!(
                    "check rule `{rule}` takes {expected} positional argument(s), found {found}"
                )
            }
            CheckErrorKind::UnknownArgument { rule, name, valid } => {
                if valid.is_empty() {
                    format!("check rule `{rule}` takes no named arguments, found `{name}`")
                } else {
                    format!(
                        "check rule `{rule}` has no argument `{name}` (named arguments: {})",
                        list(valid)
                    )
                }
            }
            CheckErrorKind::DuplicateArgument { rule, name } => {
                format!("check rule `{rule}` is given `{name}` more than once")
            }
            CheckErrorKind::WrongUnit {
                rule,
                arg,
                expected,
                found,
            } => format!(
                "check rule `{rule}` expects {} for `{arg}`, found {}",
                expected.label(),
                found.label()
            ),
            CheckErrorKind::UnsupportedForm {
                rule,
                arg,
                accepted,
                found,
            } => format!(
                "check rule `{rule}` expects {} for `{arg}`, found {}",
                accepted
                    .iter()
                    .map(|f| f.label())
                    .collect::<Vec<_>>()
                    .join(" or "),
                found.label()
            ),
            CheckErrorKind::NotNumeric { rule, arg, found } => {
                format!("check rule `{rule}` expects a number for `{arg}`, found {found}")
            }
            CheckErrorKind::ArgumentEval { rule, arg, message } => {
                format!("check rule `{rule}`: cannot evaluate `{arg}`: {message}")
            }
            CheckErrorKind::InvalidBound { rule, arg, reason } => match reason {
                InvalidBound::Inverted { min, max } => format!(
                    "check rule `{rule}`: `{arg}` window `{min} .. {max}` is empty (lower bound above upper bound)"
                ),
                InvalidBound::NotFinite => {
                    format!("check rule `{rule}`: `{arg}` is not a finite number")
                }
                InvalidBound::OutOfRange { min, max } => {
                    format!("check rule `{rule}`: `{arg}` must be between {min} and {max}")
                }
                InvalidBound::NotPositive => {
                    format!("check rule `{rule}`: `{arg}` must be greater than 0")
                }
                InvalidBound::EmptyBand => {
                    format!("check rule `{rule}`: `{arg}` must have positive bandwidth")
                }
                InvalidBound::Negative => {
                    format!("check rule `{rule}`: `{arg}` must not be negative")
                }
            },
            CheckErrorKind::UnknownTarget { target, candidates } => format!(
                "check target `{target}` is not a part, track, bus or `master`{}",
                hint(candidates)
            ),
            CheckErrorKind::TargetHasNoPart { target, rule } => format!(
                "check rule `{rule}` requires notes, but `{target}` plays no part; apply it to a part or track"
            ),
            CheckErrorKind::InvalidScope { rule } => format!(
                "check rule `{rule}`: `scope` must be `full`, `section`, `any` or a quoted section name"
            ),
            CheckErrorKind::UnknownSection {
                rule,
                section,
                available,
            } => format!(
                "check rule `{rule}`: unknown section `{section}` in `scope` (sections: {})",
                list(available)
            ),
            CheckErrorKind::AssertionNotBool { found } => {
                format!("`check <expr>` must be a boolean, found {found}")
            }
            CheckErrorKind::AssertionMessageNotString { found } => {
                format!("the message of `check <expr>, <message>` must be a string, found {found}")
            }
            CheckErrorKind::AssertionEval { message, .. } => {
                format!("cannot evaluate check assertion: {message}")
            }
        }
    }

    pub fn into_diagnostic(self) -> Diagnostic {
        Diagnostic {
            code: self.code().to_owned(),
            severity: DiagnosticSeverity::Error,
            message: self.message(),
            file: self.file,
            span: self.span,
        }
    }
}

struct Param {
    name: &'static str,
    unit: CheckUnit,
    forms: &'static [ArgForm],
    required: bool,
    /// Whether the argument may also be written `name = value`.
    by_name: bool,
}

struct RuleSpec {
    names: &'static [&'static str],
    params: &'static [Param],
    /// Acoustic rules take `scope = ...`; score rules do not.
    acoustic: bool,
}

const BOUND: &[ArgForm] = &[ArgForm::Ceiling, ArgForm::Floor, ArgForm::Window];
const SCALAR: &[ArgForm] = &[ArgForm::Scalar];

const fn bound(name: &'static str, unit: CheckUnit) -> Param {
    Param {
        name,
        unit,
        forms: BOUND,
        required: true,
        by_name: false,
    }
}

const RULES: &[RuleSpec] = &[
    RuleSpec {
        names: &["prosody"],
        params: &[Param {
            name: "max_phrase",
            unit: CheckUnit::Seconds,
            forms: SCALAR,
            required: false,
            by_name: true,
        }],
        acoustic: false,
    },
    RuleSpec {
        names: &["range"],
        params: &[bound("pitch", CheckUnit::Pitch)],
        acoustic: false,
    },
    RuleSpec {
        names: &["monophonic"],
        params: &[Param {
            name: "tolerance",
            unit: CheckUnit::Beats,
            forms: SCALAR,
            required: false,
            by_name: false,
        }],
        acoustic: false,
    },
    RuleSpec {
        names: &["overrun", "sample_overrun"],
        params: &[],
        acoustic: false,
    },
    RuleSpec {
        names: &["zone_coverage"],
        params: &[],
        acoustic: false,
    },
    RuleSpec {
        names: &["lufs"],
        params: &[bound("loudness", CheckUnit::Lufs)],
        acoustic: true,
    },
    RuleSpec {
        names: &["lra"],
        params: &[bound("range", CheckUnit::Lu)],
        acoustic: true,
    },
    RuleSpec {
        names: &["true_peak"],
        params: &[bound("peak", CheckUnit::DbTp)],
        acoustic: true,
    },
    RuleSpec {
        names: &["crest"],
        params: &[bound("crest", CheckUnit::Db)],
        acoustic: true,
    },
    RuleSpec {
        names: &["ltas"],
        params: &[
            Param {
                name: "band",
                unit: CheckUnit::Hz,
                forms: &[ArgForm::Window],
                required: true,
                by_name: false,
            },
            bound("level", CheckUnit::Db),
        ],
        acoustic: true,
    },
    RuleSpec {
        names: &["ms_ratio"],
        params: &[bound("ratio", CheckUnit::Db)],
        acoustic: true,
    },
    RuleSpec {
        names: &["sub_mono_corr"],
        params: &[
            Param {
                name: "cutoff",
                unit: CheckUnit::Hz,
                forms: &[ArgForm::Scalar, ArgForm::Ceiling],
                required: true,
                by_name: false,
            },
            bound("correlation", CheckUnit::Correlation),
        ],
        acoustic: true,
    },
    RuleSpec {
        names: &["stem_null"],
        params: &[bound("residual", CheckUnit::Db)],
        acoustic: true,
    },
];

/// Default `prosody` breath limit when `max_phrase` is not written.
const DEFAULT_MAX_PHRASE_S: f64 = 5.5;

/// A numeric argument after evaluation, in the unit of its parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Scalar(f64),
    Ceiling { max: f64, inclusive: bool },
    Floor { min: f64, inclusive: bool },
    Window { min: f64, max: f64 },
}

impl Shape {
    fn form(self) -> ArgForm {
        match self {
            Self::Scalar(_) => ArgForm::Scalar,
            Self::Ceiling { .. } => ArgForm::Ceiling,
            Self::Floor { .. } => ArgForm::Floor,
            Self::Window { .. } => ArgForm::Window,
        }
    }

    fn values(self) -> [f64; 2] {
        match self {
            Self::Scalar(v) | Self::Ceiling { max: v, .. } | Self::Floor { min: v, .. } => [v, v],
            Self::Window { min, max } => [min, max],
        }
    }

    /// Only called for parameters whose accepted forms exclude `Scalar`.
    fn bound(self) -> GateBound {
        match self {
            Self::Scalar(v) => GateBound::at_most(v),
            Self::Ceiling { max, inclusive } => GateBound::Ceiling { max, inclusive },
            Self::Floor { min, inclusive } => GateBound::Floor { min, inclusive },
            Self::Window { min, max } => GateBound::Window { min, max },
        }
    }
}

/// Names a `check <target>:` declaration may refer to.
#[derive(Clone, Debug, Default)]
pub struct CheckTargets {
    pub parts: Vec<String>,
    pub tracks: Vec<String>,
    pub buses: Vec<String>,
    /// Section occurrence ids of the form, for `scope = "<section>"`.
    pub sections: Vec<String>,
}

impl CheckTargets {
    fn plays_part(&self, target: &str) -> bool {
        self.parts.iter().any(|p| p == target) || self.tracks.iter().any(|t| t == target)
    }

    fn is_bus(&self, target: &str) -> bool {
        target == "master" || self.buses.iter().any(|b| b == target)
    }

    fn has_section(&self, name: &str) -> bool {
        self.sections
            .iter()
            .any(|id| id == name || (!name.contains('#') && id.split('#').next() == Some(name)))
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == *cb { prev } else { prev + 1 };
            prev = row[j + 1];
            row[j + 1] = cost.min(prev + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// Up to three names within a third of `name`'s length (at least two edits) of it.
fn nearest<'a, T: AsRef<str> + ?Sized + 'a>(
    name: &str,
    pool: impl IntoIterator<Item = &'a T>,
) -> Vec<&'a T> {
    let limit = (name.chars().count() / 3).max(2);
    let mut scored: Vec<(usize, &T)> = pool
        .into_iter()
        .map(|c| (edit_distance(name, c.as_ref()), c))
        .filter(|(d, _)| *d <= limit)
        .collect();
    scored.sort_by_key(|(d, _)| *d);
    scored.into_iter().take(3).map(|(_, c)| c).collect()
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Num { .. } => "a number",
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

/// Unit suffixes written on the literals of `expr`, looking through signs,
/// arithmetic, ranges and prefix comparators but not through names or calls.
fn literal_suffixes(expr: &Expr, out: &mut Vec<(UnitSuffix, ByteSpan)>) {
    match &expr.kind {
        ExprKind::Number { unit, .. } => out.push((*unit, expr.span)),
        ExprKind::Unary {
            op: UnaryOp::Neg | UnaryOp::Pos,
            expr,
        } => literal_suffixes(expr, out),
        ExprKind::PrefixCmp { rhs, .. } => literal_suffixes(rhs, out),
        ExprKind::Binary { lhs, rhs, .. } => {
            literal_suffixes(lhs, out);
            literal_suffixes(rhs, out);
        }
        _ => {}
    }
}

/// Evaluator callback: an expression to its value, or the evaluator's message.
pub type EvalFn<'a> = dyn FnMut(&Expr) -> Result<Value, String> + 'a;

struct RuleLowering<'a, 'e> {
    rule: &'static str,
    file: &'a str,
    eval: &'a mut EvalFn<'e>,
    errors: &'a mut Vec<CheckError>,
}

impl RuleLowering<'_, '_> {
    fn error(&mut self, span: ByteSpan, kind: CheckErrorKind) {
        self.errors.push(CheckError {
            kind,
            file: self.file.to_owned(),
            span,
        });
    }

    /// One endpoint of a bound: a number of the parameter's unit.
    fn number(&mut self, param: &Param, expr: &Expr) -> Option<(f64, DimHint)> {
        let rule = self.rule;
        match (self.eval)(expr) {
            Ok(Value::Num { value, dim, .. }) => Some((value, dim)),
            Ok(other) => {
                self.error(
                    expr.span,
                    CheckErrorKind::NotNumeric {
                        rule,
                        arg: param.name,
                        found: value_kind(&other),
                    },
                );
                None
            }
            Err(message) => {
                self.error(
                    expr.span,
                    CheckErrorKind::ArgumentEval {
                        rule,
                        arg: param.name,
                        message,
                    },
                );
                None
            }
        }
    }

    /// Converts an evaluated endpoint to the parameter's unit, rejecting other dimensions.
    fn in_unit(&mut self, param: &Param, span: ByteSpan, value: f64, dim: DimHint) -> Option<f64> {
        if !param.unit.accepts_dim(dim) {
            let rule = self.rule;
            self.error(
                span,
                CheckErrorKind::WrongUnit {
                    rule,
                    arg: param.name,
                    expected: param.unit,
                    found: FoundUnit::Dim(dim),
                },
            );
            return None;
        }
        Some(match (param.unit, dim) {
            // A bare tolerance counts quarter-note beats.
            (CheckUnit::Beats, DimHint::None) => value * CANONICAL_PPQ as f64,
            _ => value,
        })
    }

    fn shape(&mut self, param: &Param, expr: &Expr) -> Option<Shape> {
        let rule = self.rule;
        let mut suffixes = Vec::new();
        literal_suffixes(expr, &mut suffixes);
        if let Some(&(bad, span)) = suffixes
            .iter()
            .find(|(suffix, _)| !param.unit.accepts_suffix(*suffix))
        {
            self.error(
                span,
                CheckErrorKind::WrongUnit {
                    rule,
                    arg: param.name,
                    expected: param.unit,
                    found: FoundUnit::Suffix(bad),
                },
            );
            return None;
        }
        let shape = match &expr.kind {
            ExprKind::PrefixCmp { op, rhs } => {
                let (value, dim) = self.number(param, rhs)?;
                let value = self.in_unit(param, rhs.span, value, dim)?;
                match op {
                    BinaryOp::Lt | BinaryOp::LtEq => Shape::Ceiling {
                        max: value,
                        inclusive: *op == BinaryOp::LtEq,
                    },
                    _ => Shape::Floor {
                        min: value,
                        inclusive: *op == BinaryOp::GtEq,
                    },
                }
            }
            ExprKind::Binary {
                op: BinaryOp::Range,
                lhs,
                rhs,
            } => {
                let lo = self.number(param, lhs);
                let hi = self.number(param, rhs);
                let ((lo, lo_dim), (hi, hi_dim)) = (lo?, hi?);
                let min = self.in_unit(param, lhs.span, lo, lo_dim);
                let max = self.in_unit(param, rhs.span, hi, hi_dim);
                Shape::Window {
                    min: min?,
                    max: max?,
                }
            }
            _ => match (self.eval)(expr) {
                Ok(Value::Num { value, dim, .. }) => {
                    Shape::Scalar(self.in_unit(param, expr.span, value, dim)?)
                }
                Ok(Value::Range { start, end, dim }) => {
                    let min = self.in_unit(param, expr.span, start, dim)?;
                    let max = self.in_unit(param, expr.span, end, dim)?;
                    Shape::Window { min, max }
                }
                Ok(other) => {
                    self.error(
                        expr.span,
                        CheckErrorKind::NotNumeric {
                            rule,
                            arg: param.name,
                            found: value_kind(&other),
                        },
                    );
                    return None;
                }
                Err(message) => {
                    self.error(
                        expr.span,
                        CheckErrorKind::ArgumentEval {
                            rule,
                            arg: param.name,
                            message,
                        },
                    );
                    return None;
                }
            },
        };
        if !param.forms.contains(&shape.form()) {
            self.error(
                expr.span,
                CheckErrorKind::UnsupportedForm {
                    rule,
                    arg: param.name,
                    accepted: param.forms,
                    found: shape.form(),
                },
            );
            return None;
        }
        let [a, b] = shape.values();
        let reason = if !a.is_finite() || !b.is_finite() {
            Some(InvalidBound::NotFinite)
        } else if a > b {
            Some(InvalidBound::Inverted { min: a, max: b })
        } else {
            match param.unit {
                CheckUnit::Correlation if a < -1.0 || b > 1.0 => Some(InvalidBound::OutOfRange {
                    min: -1.0,
                    max: 1.0,
                }),
                CheckUnit::Hz if shape.form() == ArgForm::Window => {
                    if a < 0.0 {
                        Some(InvalidBound::Negative)
                    } else if a as f32 == b as f32 {
                        Some(InvalidBound::EmptyBand)
                    } else {
                        None
                    }
                }
                CheckUnit::Hz | CheckUnit::Seconds if a <= 0.0 => Some(InvalidBound::NotPositive),
                CheckUnit::Beats if a < 0.0 => Some(InvalidBound::Negative),
                _ => None,
            }
        };
        if let Some(reason) = reason {
            self.error(
                expr.span,
                CheckErrorKind::InvalidBound {
                    rule,
                    arg: param.name,
                    reason,
                },
            );
            return None;
        }
        Some(shape)
    }

    fn scope(&mut self, arg: &CallArg, targets: &CheckTargets) -> Option<GateScope> {
        let rule = self.rule;
        match &arg.value.kind {
            ExprKind::Ident(word) => match word.as_str() {
                "full" => Some(GateScope::Full),
                "section" => Some(GateScope::Section),
                "any" => Some(GateScope::Any),
                _ => {
                    self.error(arg.value.span, CheckErrorKind::InvalidScope { rule });
                    None
                }
            },
            ExprKind::StringLit(section) => {
                if targets.has_section(section) {
                    Some(GateScope::NamedSection(section.clone()))
                } else {
                    self.error(
                        arg.value.span,
                        CheckErrorKind::UnknownSection {
                            rule,
                            section: section.clone(),
                            available: targets.sections.clone(),
                        },
                    );
                    None
                }
            }
            _ => {
                self.error(arg.value.span, CheckErrorKind::InvalidScope { rule });
                None
            }
        }
    }
}

/// Lowers one written rule. Returns `None` after recording at least one error.
fn lower_rule(
    ast: &CheckRuleAst,
    targets: &CheckTargets,
    file: &str,
    eval: &mut EvalFn<'_>,
    errors: &mut Vec<CheckError>,
) -> Option<(&'static str, GateRule)> {
    let written = ast.name.name.as_str();
    let Some(spec) = RULES.iter().find(|r| r.names.contains(&written)) else {
        errors.push(CheckError {
            kind: CheckErrorKind::UnknownRule {
                name: written.to_owned(),
                candidates: nearest(written, RULES.iter().flat_map(|r| r.names.iter().copied())),
            },
            file: file.to_owned(),
            span: ast.name.span,
        });
        return None;
    };
    let rule = spec.names[0];
    let before = errors.len();
    let mut cx = RuleLowering {
        rule,
        file,
        eval,
        errors,
    };

    let mut slots: Vec<Option<&CallArg>> = vec![None; spec.params.len()];
    let mut scope_arg: Option<&CallArg> = None;
    let mut positional = 0usize;
    for arg in &ast.args {
        let Some(name) = &arg.name else {
            if let Some(slot) = slots.get_mut(positional) {
                if slot.is_some() {
                    cx.error(
                        arg.span,
                        CheckErrorKind::DuplicateArgument {
                            rule,
                            name: spec.params[positional].name,
                        },
                    );
                }
                *slot = Some(arg);
            }
            positional += 1;
            continue;
        };
        if spec.acoustic && name.name == "scope" {
            if scope_arg.replace(arg).is_some() {
                cx.error(
                    arg.span,
                    CheckErrorKind::DuplicateArgument {
                        rule,
                        name: "scope",
                    },
                );
            }
        } else if let Some(index) = spec
            .params
            .iter()
            .position(|p| p.by_name && p.name == name.name)
        {
            if slots[index].replace(arg).is_some() {
                cx.error(
                    arg.span,
                    CheckErrorKind::DuplicateArgument {
                        rule,
                        name: spec.params[index].name,
                    },
                );
            }
        } else {
            let mut valid: Vec<&'static str> = spec
                .params
                .iter()
                .filter(|p| p.by_name)
                .map(|p| p.name)
                .collect();
            if spec.acoustic {
                valid.push("scope");
            }
            cx.error(
                name.span,
                CheckErrorKind::UnknownArgument {
                    rule,
                    name: name.name.clone(),
                    valid,
                },
            );
        }
    }
    let required = spec.params.iter().filter(|p| p.required).count();
    let missing = spec
        .params
        .iter()
        .zip(&slots)
        .any(|(p, slot)| p.required && slot.is_none());
    if positional > spec.params.len() || missing {
        cx.error(
            ast.span,
            CheckErrorKind::ArgumentCount {
                rule,
                min: required,
                max: spec.params.len(),
                found: positional,
            },
        );
    }

    let shapes: Vec<Option<Shape>> = spec
        .params
        .iter()
        .zip(&slots)
        .map(|(param, slot)| slot.and_then(|arg| cx.shape(param, &arg.value)))
        .collect();
    let scope = match scope_arg {
        Some(arg) => cx.scope(arg, targets),
        None => Some(GateScope::Any),
    };
    if cx.errors.len() > before {
        return None;
    }
    let scope = scope?;
    let first = shapes.first().copied().flatten();
    let second = shapes.get(1).copied().flatten();
    let lowered = match rule {
        "prosody" => GateRule::Prosody {
            max_phrase_s: first.map_or(DEFAULT_MAX_PHRASE_S, |s| s.values()[0]),
        },
        "range" => GateRule::PitchRange {
            bound: first?.bound(),
        },
        "monophonic" => GateRule::Monophonic {
            max_overlap_ticks: first.map_or(0, |s| s.values()[0].round() as u64),
        },
        "overrun" => GateRule::SampleOverrun,
        "zone_coverage" => GateRule::ZoneCoverage,
        "lufs" => GateRule::Lufs {
            bound: first?.bound(),
            scope,
        },
        "lra" => GateRule::Lra {
            bound: first?.bound(),
            scope,
        },
        "true_peak" => GateRule::TruePeak {
            bound: first?.bound(),
            scope,
        },
        "crest" => GateRule::CrestFactor {
            bound: first?.bound(),
            scope,
        },
        "ltas" => {
            let [low_hz, high_hz] = first?.values();
            GateRule::LtasBand {
                low_hz: low_hz as f32,
                high_hz: high_hz as f32,
                bound: second?.bound(),
                scope,
            }
        }
        "ms_ratio" => GateRule::MidSideRatio {
            bound: first?.bound(),
            scope,
        },
        "sub_mono_corr" => GateRule::SubMonoCorr {
            cutoff_hz: first?.values()[0] as f32,
            bound: second?.bound(),
            scope,
        },
        "stem_null" => GateRule::StemNull {
            bound: first?.bound(),
            scope,
        },
        _ => unreachable!("every entry of RULES is lowered"),
    };
    Some((rule, lowered))
}

/// Lowers a `check <target>: ...` declaration. Every rule that was written is
/// either in the returned declaration or reported in `errors`.
pub fn lower_check_rules_decl(
    target: &Ident,
    rules_ast: &[CheckRuleAst],
    decl_span: ByteSpan,
    targets: &CheckTargets,
    file: &str,
    eval: &mut EvalFn<'_>,
    errors: &mut Vec<CheckError>,
) -> GateDecl {
    let location = |span| SourceLocation {
        file: file.to_owned(),
        span,
    };
    let known = targets.plays_part(&target.name) || targets.is_bus(&target.name);
    if !known {
        let pool = targets
            .parts
            .iter()
            .chain(&targets.tracks)
            .chain(&targets.buses);
        let mut candidates: Vec<String> =
            nearest(&target.name, pool).into_iter().cloned().collect();
        candidates.dedup();
        errors.push(CheckError {
            kind: CheckErrorKind::UnknownTarget {
                target: target.name.clone(),
                candidates,
            },
            file: file.to_owned(),
            span: target.span,
        });
    }
    let mut decl = GateDecl {
        target: target.name.clone(),
        rules: Vec::with_capacity(rules_ast.len()),
        location: Some(location(decl_span)),
        rule_locations: Vec::with_capacity(rules_ast.len()),
    };
    for ast in rules_ast {
        let Some((name, rule)) = lower_rule(ast, targets, file, eval, errors) else {
            continue;
        };
        if known && rule.is_static() && !targets.plays_part(&target.name) {
            errors.push(CheckError {
                kind: CheckErrorKind::TargetHasNoPart {
                    target: target.name.clone(),
                    rule: name,
                },
                file: file.to_owned(),
                span: ast.span,
            });
            continue;
        }
        decl.rules.push(rule);
        decl.rule_locations.push(location(ast.span));
    }
    decl
}

fn compare_op(op: BinaryOp) -> Option<GateCompareOp> {
    Some(match op {
        BinaryOp::Eq => GateCompareOp::Eq,
        BinaryOp::NotEq => GateCompareOp::NotEq,
        BinaryOp::Lt => GateCompareOp::Lt,
        BinaryOp::LtEq => GateCompareOp::LtEq,
        BinaryOp::Gt => GateCompareOp::Gt,
        BinaryOp::GtEq => GateCompareOp::GtEq,
        _ => return None,
    })
}

fn render_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.0}")
    } else {
        let text = format!("{value:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// A number in the unit it is written in: ticks read as quarter-note beats.
fn operand_number(value: f64, dim: DimHint) -> f64 {
    if dim == DimHint::Ticks {
        value / CANONICAL_PPQ as f64
    } else {
        value
    }
}

const MAX_OPERAND_CHARS: usize = 160;

/// Renders an evaluated operand as `.mz` source text, shortened past
/// [`MAX_OPERAND_CHARS`].
fn render_operand(value: &Value) -> String {
    fn go(value: &Value, out: &mut String) {
        if out.len() > MAX_OPERAND_CHARS {
            return;
        }
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Num { value, dim, .. } => {
                out.push_str(&render_number(operand_number(*value, *dim)));
                out.push_str(match dim {
                    DimHint::Ticks => "beats",
                    DimHint::Seconds => "s",
                    DimHint::Hz => "Hz",
                    DimHint::Db => "dB",
                    DimHint::Bpm => "bpm",
                    DimHint::Semitones => "st",
                    DimHint::None | DimHint::Ratio | DimHint::Pitch => "",
                });
            }
            Value::Str(s) => {
                out.push('"');
                out.push_str(s);
                out.push('"');
            }
            Value::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    go(item, out);
                }
                out.push(']');
            }
            Value::Record(fields) => {
                out.push('{');
                for (i, (key, item)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(key);
                    out.push_str(": ");
                    go(item, out);
                }
                out.push('}');
            }
            Value::Range { start, end, dim } => {
                go(&Value::quantity(*start, *dim), out);
                out.push_str(" .. ");
                go(&Value::quantity(*end, *dim), out);
            }
            other => {
                out.push('<');
                out.push_str(value_kind(other));
                out.push('>');
            }
        }
    }
    let mut out = String::new();
    go(value, &mut out);
    if out.len() > MAX_OPERAND_CHARS {
        let mut cut = MAX_OPERAND_CHARS;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("...");
    }
    out
}

/// Evaluates a `check <expr>` assertion. A false assertion is a result with
/// `passed == false`, not an error; an expression that fails to evaluate or
/// is not a boolean is an error.
pub fn evaluate_assertion(
    expr: &Expr,
    message: Option<&Expr>,
    location: SourceLocation,
    line: u32,
    eval: &mut EvalFn<'_>,
) -> Result<CheckAssertionResult, CheckError> {
    let fail_at = |kind, span| CheckError {
        kind,
        file: location.file.clone(),
        span,
    };
    let fail = |kind| fail_at(kind, location.span);
    let passed = match eval(expr) {
        Ok(Value::Bool(passed)) => passed,
        Ok(other) => {
            return Err(fail(CheckErrorKind::AssertionNotBool {
                found: value_kind(&other),
            }));
        }
        Err(err) => {
            return Err(fail(CheckErrorKind::AssertionEval {
                message: err,
                code: None,
            }));
        }
    };
    // The message is evaluated whether or not the assertion holds, so a broken message
    // is reported before the day it is needed.
    let message = match message.map(|m| (m.span, eval(m))) {
        None => None,
        Some((_, Ok(Value::Str(text)))) => Some(text),
        Some((span, Ok(other))) => {
            return Err(fail_at(
                CheckErrorKind::AssertionMessageNotString {
                    found: value_kind(&other),
                },
                span,
            ));
        }
        Some((span, Err(err))) => {
            return Err(fail_at(
                CheckErrorKind::AssertionEval {
                    message: err,
                    code: None,
                },
                span,
            ));
        }
    };
    let mut comparison = None;
    let mut operands = None;
    if !passed
        && let ExprKind::Binary { op, lhs, rhs } = &expr.kind
        && let Some(op) = compare_op(*op)
        && let (Ok(lhs), Ok(rhs)) = (eval(lhs), eval(rhs))
    {
        if let (
            Value::Num {
                value: a,
                dim: a_dim,
                ..
            },
            Value::Num {
                value: b,
                dim: b_dim,
                ..
            },
        ) = (&lhs, &rhs)
        {
            operands = Some((operand_number(*a, *a_dim), operand_number(*b, *b_dim)));
        }
        comparison = Some(GateComparison {
            op,
            lhs: render_operand(&lhs),
            rhs: render_operand(&rhs),
        });
    }
    Ok(CheckAssertionResult {
        passed,
        message,
        file: location.file,
        span: location.span,
        line,
        comparison,
        operands,
    })
}
