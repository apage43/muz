//! Typed evaluator errors: what failed, with which names, and where.
//!
//! Evaluator methods return `Result<Value, String>`. The structured form of the
//! most recent failure is kept on the `Evaluator` and read with
//! `Evaluator::take_error` / `Evaluator::take_error_span`. Message text is built
//! here and nowhere else.

use muz_types::DiagCode;
use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity};

/// Code of the warning raised by the `.mz` builtin `warn(message)`.
pub const USER_WARNING_CODE: DiagCode = DiagCode::W0303;

#[derive(Clone, Debug, PartialEq)]
pub enum EvalErrorKind {
    UndefinedName {
        name: String,
        candidates: Vec<String>,
    },
    UnknownFunction {
        name: String,
        candidates: Vec<String>,
    },
    UnknownMethod {
        receiver: &'static str,
        name: String,
        candidates: Vec<String>,
    },
    UnknownArgument {
        callee: String,
        name: String,
        accepted: Vec<String>,
    },
    DuplicateArgument {
        callee: String,
        name: String,
    },
    TooManyArguments {
        callee: String,
        max: usize,
        found: usize,
    },
    MissingArgument {
        callee: String,
        name: String,
    },
    ArgumentType {
        callee: String,
        name: String,
        expected: &'static str,
        found: &'static str,
    },
    /// `name(...)` where `name` is bound to a value that is not a function. A
    /// part, track or `let` of the same name hides a function in scope.
    NotCallable {
        name: String,
        found: &'static str,
    },
    IndexOutOfRange {
        index: i64,
        len: usize,
    },
    NotIndexable {
        found: &'static str,
        index: &'static str,
    },
    MissingField {
        field: String,
        available: Vec<String>,
    },
    NoFields {
        field: String,
        found: &'static str,
    },
    OperandType {
        op: &'static str,
        lhs: &'static str,
        rhs: Option<&'static str>,
    },
    DivisionByZero {
        op: &'static str,
    },
    MathDomain {
        function: &'static str,
        value: f64,
    },
    /// A math function whose result does not fit in a finite number.
    MathOverflow {
        function: &'static str,
        value: f64,
    },
    ClampBounds {
        lo: f64,
        hi: f64,
    },
    ScoreTimeDivision,
    /// Arguments of `min`, `max` or `clamp` with different dimensions.
    DimensionMismatch {
        function: &'static str,
        lhs: &'static str,
        rhs: &'static str,
    },
    /// `fail(message)` called from `.mz` code.
    Failed {
        message: String,
    },
    /// `automate target = <expr>` did not evaluate to a curve.
    AutomationNotCurve {
        found: &'static str,
    },
    /// `automate target = <expr>` evaluated to a curve without points.
    AutomationEmptyCurve,
    /// The points of an automation curve go back in time.
    AutomationOutOfOrder,
    /// An automation ramp endpoint did not evaluate to a number.
    AutomationEndpoint {
        found: &'static str,
    },
    /// `at(section, bar, beat)` names a position outside the section.
    PositionOutsideSection {
        section: String,
        bar: f64,
        beat: f64,
        bars: u32,
    },
    /// `at(section, bar, beat)` with a beat past the end of its bar.
    BeatOutsideBar {
        beat: f64,
        beats_per_bar: f64,
    },
    /// `automate ... in <section>` names no section of the form.
    AutomationUnknownSection {
        section: String,
        candidates: Vec<String>,
    },
    /// `automate ... [bars a..b]` is empty, reversed or reaches past its section.
    AutomationBars {
        start: u32,
        end: u32,
        section: String,
        bars: u32,
    },
    UnknownDevice {
        type_id: String,
        candidates: Vec<String>,
    },
    UnknownDeviceParameter {
        device: String,
        name: String,
        valid: Vec<String>,
    },
    /// A number of the wrong dimension for a device, patch or modifier
    /// argument: `fx.gain(gain_db = 50%)`, `humanize(timing = 0.02beats)`.
    ArgumentUnit {
        callee: String,
        name: String,
        expected: &'static str,
        found: &'static str,
    },
    Subdivision(&'static str),
    /// A modifier argument outside the range it can mean, or (for [`crate::perf_meta::ArgUnit::Whole`]) not
    /// a whole number. `unit` says how the value and bounds are shown.
    ArgumentRange {
        callee: String,
        name: String,
        value: f64,
        min: f64,
        max: f64,
        unit: crate::perf_meta::ArgUnit,
    },
    /// A name or index that selects no value of an enumerated parameter.
    ParameterValue {
        device: String,
        name: String,
        found: String,
        valid: Vec<String>,
    },
    /// A note record field that notes do not have.
    UnknownNoteField {
        callee: String,
        field: String,
        candidates: Vec<String>,
    },
    /// A value that does not match its type annotation.
    AnnotationMismatch {
        name: String,
        expected: String,
        found: String,
    },
    /// An instrument where an effect belongs, or the reverse.
    DeviceRole {
        device: String,
        expected: &'static str,
        found: &'static str,
    },
    /// A `sampler.zones` entry without a sample path.
    ZoneWithoutPath {
        index: usize,
    },
    /// A `with` item that is not a modifier.
    NotAModifier {
        found: &'static str,
    },
    /// A function in `with` position that cannot run per note.
    PerformFn(crate::perform_fn::PerformFnError),
    /// More nested function calls than the evaluator allows: runaway recursion,
    /// or an expression nested deeper than evaluation can follow.
    RecursionLimit {
        /// The function being entered when the limit was reached; empty when the
        /// limit was the nesting of one expression.
        function: String,
        limit: usize,
    },
    /// A patch compile error for one instance (a `muz-sema` patch diagnostic).
    Patch {
        code: DiagCode,
        patch: String,
        message: String,
    },
    /// An error that has no structured form yet; only the message is known.
    Other,
}

impl EvalErrorKind {
    /// Diagnostic code, or `None` for `Other` (the caller keeps its own code).
    pub fn code(&self) -> Option<DiagCode> {
        Some(match self {
            Self::UndefinedName { .. } => DiagCode::E0320,
            Self::UnknownFunction { .. } => DiagCode::E0321,
            Self::UnknownMethod { .. } => DiagCode::E0322,
            Self::UnknownArgument { .. } => DiagCode::E0323,
            Self::DuplicateArgument { .. } => DiagCode::E0324,
            Self::TooManyArguments { .. } => DiagCode::E0325,
            Self::MissingArgument { .. } => DiagCode::E0326,
            Self::ArgumentType { .. } => DiagCode::E0327,
            Self::NotCallable { .. } => DiagCode::E0328,
            Self::IndexOutOfRange { .. } => DiagCode::E0329,
            Self::NotIndexable { .. } => DiagCode::E0330,
            Self::MissingField { .. } => DiagCode::E0331,
            Self::NoFields { .. } => DiagCode::E0332,
            Self::OperandType { .. } => DiagCode::E0333,
            Self::DivisionByZero { .. } => DiagCode::E0334,
            Self::MathDomain { .. } | Self::MathOverflow { .. } => DiagCode::E0335,
            Self::ClampBounds { .. } => DiagCode::E0336,
            Self::Failed { .. } => DiagCode::E0337,
            Self::AutomationNotCurve { .. } | Self::AutomationEndpoint { .. } => DiagCode::E0338,
            Self::AutomationEmptyCurve => DiagCode::E0339,
            Self::AutomationOutOfOrder => DiagCode::E0354,
            Self::UnknownDevice { .. } => DiagCode::E0340,
            Self::UnknownDeviceParameter { .. } => DiagCode::E0341,
            Self::DimensionMismatch { .. } | Self::ScoreTimeDivision => DiagCode::E0342,
            Self::AutomationUnknownSection { .. } => DiagCode::E0343,
            Self::AutomationBars { .. } => DiagCode::E0344,
            Self::PositionOutsideSection { .. } | Self::BeatOutsideBar { .. } => DiagCode::E0345,
            Self::ArgumentUnit { .. } => DiagCode::E0346,
            Self::Subdivision(_) | Self::ArgumentRange { .. } => DiagCode::E0347,
            Self::ParameterValue { .. } => DiagCode::E0348,
            Self::UnknownNoteField { .. } => DiagCode::E0349,
            Self::AnnotationMismatch { .. } => DiagCode::E0350,
            Self::DeviceRole { .. } => DiagCode::E0351,
            Self::ZoneWithoutPath { .. } => DiagCode::E0352,
            Self::NotAModifier { .. } => DiagCode::E0353,
            Self::PerformFn(e) => e.code(),
            Self::RecursionLimit { .. } => DiagCode::E0357,
            Self::Patch { code, .. } => *code,
            Self::Other => return None,
        })
    }

    /// Nearest known names, when the failure is a misspelling.
    pub fn candidates(&self) -> &[String] {
        match self {
            Self::UndefinedName { candidates, .. }
            | Self::UnknownFunction { candidates, .. }
            | Self::UnknownMethod { candidates, .. }
            | Self::UnknownDevice { candidates, .. }
            | Self::AutomationUnknownSection { candidates, .. } => candidates,
            Self::UnknownArgument { accepted, .. } => accepted,
            Self::UnknownDeviceParameter { valid, .. } | Self::ParameterValue { valid, .. } => {
                valid
            }
            Self::UnknownNoteField { candidates, .. } => candidates,
            Self::MissingField { available, .. } => available,
            Self::PerformFn(e) => e.candidates(),
            _ => &[],
        }
    }

    pub fn message(&self) -> String {
        fn hint(candidates: &[String]) -> String {
            if candidates.is_empty() {
                String::new()
            } else {
                format!("; did you mean `{}`?", candidates.join("`, `"))
            }
        }
        fn listed(label: &str, names: &[String]) -> String {
            if names.is_empty() {
                String::new()
            } else {
                format!(" ({label}: {})", names.join(", "))
            }
        }
        match self {
            Self::UndefinedName { name, candidates } => {
                format!("undefined name `{name}`{}", hint(candidates))
            }
            Self::UnknownFunction { name, candidates } => {
                format!("unknown function `{name}`{}", hint(candidates))
            }
            Self::UnknownMethod {
                receiver,
                name,
                candidates,
            } => format!("unknown {receiver} method `{name}`{}", hint(candidates)),
            Self::UnknownArgument {
                callee,
                name,
                accepted,
            } => format!(
                "unknown argument `{name}` for `{callee}`{}",
                listed("accepted", accepted)
            ),
            Self::DuplicateArgument { callee, name } => {
                format!("argument `{name}` of `{callee}` is given more than once")
            }
            Self::TooManyArguments { callee, max, found } => format!(
                "`{callee}` takes at most {max} positional argument{}, found {found}",
                if *max == 1 { "" } else { "s" }
            ),
            Self::MissingArgument { callee, name } => {
                format!("`{callee}` is missing its `{name}` argument")
            }
            Self::ArgumentType {
                callee,
                name,
                expected,
                found,
            } => format!("`{callee}` expects {expected} for `{name}`, found {found}"),
            Self::NotCallable { name, found } if name == "function" => {
                format!("cannot call a {found} value")
            }
            Self::NotCallable { name, found } => format!(
                "cannot call `{name}`: it is bound to a {found} value, not a function (a part, track or `let` of that name hides any function)"
            ),
            Self::IndexOutOfRange { index, len } => {
                format!("index {index} is out of range for a length of {len}")
            }
            Self::NotIndexable { found, index } => {
                format!("cannot index a {found} value with a {index}")
            }
            Self::MissingField { field, available } => {
                if field == "vel" && available.iter().any(|s| s == "velocity") {
                    "no field `vel`. Read `.velocity` here (for example `n.velocity`). See `mz docs fields`.".to_owned()
                } else {
                    format!("no field `{field}`{}", listed("fields", available))
                }
            }
            Self::NoFields { field, found } => {
                format!("cannot read field `{field}` of a {found} value")
            }
            Self::OperandType { op, lhs, rhs } => match rhs {
                Some(rhs) => format!("`{op}` cannot combine a {lhs} value and a {rhs} value"),
                None => format!("`{op}` cannot apply to a {lhs} value"),
            },
            Self::DivisionByZero { op } => format!("{op} by zero"),
            Self::MathDomain { function, value } => {
                format!("`{function}` is undefined for {value}")
            }
            Self::MathOverflow { function, value } => {
                format!("`{function}` of {value} is too large to represent")
            }
            Self::ScoreTimeDivision => muz_sema::quantities::SCORE_TIME_DIVISION.into(),
            Self::DimensionMismatch { function, lhs, rhs } => {
                format!("`{function}` cannot combine a {lhs} with a {rhs}")
            }
            Self::ClampBounds { lo, hi } => {
                format!("`clamp` lower bound {lo} is above its upper bound {hi}")
            }
            Self::Failed { message } => message.clone(),
            Self::AutomationNotCurve { found } => {
                format!("`automate` expects a curve, found {found}")
            }
            Self::AutomationEmptyCurve => "curve has no points".to_owned(),
            Self::AutomationOutOfOrder => "curve points must be in time order".to_owned(),
            Self::AutomationEndpoint { found } => {
                format!("automation value must be a finite number, found {found}")
            }
            Self::PositionOutsideSection {
                section,
                bar,
                beat,
                bars,
            } => format!(
                "bar {bar} beat {beat} is outside section `{section}`, which has {bars} bar{} (bar {} beat 1 is its end)",
                if *bars == 1 { "" } else { "s" },
                bars + 1
            ),
            Self::BeatOutsideBar {
                beat,
                beats_per_bar,
            } => format!(
                "beat {beat} is past the end of its bar, which has {beats_per_bar} beats; use the next bar instead"
            ),
            Self::AutomationUnknownSection {
                section,
                candidates,
            } => format!(
                "`automate` names unknown section `{section}`{}",
                hint(candidates)
            ),
            Self::AutomationBars {
                start,
                end,
                section,
                bars,
            } => {
                let problem = if *start == 0 {
                    "starts before bar 1"
                } else if end <= start {
                    "covers no bars"
                } else {
                    "reaches past the end of the section"
                };
                format!(
                    "`automate` bars {start}..{end} {problem}: `{section}` has {bars} bar{} (the end bar is exclusive, so the whole section is 1..{})",
                    if *bars == 1 { "" } else { "s" },
                    bars + 1
                )
            }
            Self::UnknownDevice {
                type_id,
                candidates,
            } => format!("unknown device `{type_id}`{}", hint(candidates)),
            Self::UnknownDeviceParameter {
                device,
                name,
                valid,
            } => format!(
                "unknown parameter `{name}` for device `{device}` (valid parameters: {})",
                valid.join(", ")
            ),
            Self::ArgumentUnit {
                callee,
                name,
                expected,
                found,
            } => format!("`{callee}` expects {expected} for `{name}`, found {found}"),
            Self::Subdivision(reason) => (*reason).to_owned(),
            Self::ArgumentRange {
                callee,
                name,
                value,
                min,
                max,
                unit,
            } => format!(
                "`{callee}` `{name}` must be {}, found {}",
                unit.range(*min, *max),
                unit.show(*value)
            ),
            Self::ParameterValue {
                device,
                name,
                found,
                valid,
            } => format!(
                "`{found}` is not a value of `{name}` on `{device}`{}",
                listed("valid", valid)
            ),
            Self::UnknownNoteField {
                callee,
                field,
                candidates,
            } => format!(
                "`{callee}` returned unknown note field `{field}`{}",
                hint(candidates)
            ),
            Self::AnnotationMismatch {
                name,
                expected,
                found,
            } => format!("`{name}` is declared `{expected}` but its value is {found}"),
            Self::DeviceRole {
                device,
                expected,
                found,
            } => format!("`{device}` is {found} and cannot be used as {expected}"),
            Self::ZoneWithoutPath { index } => {
                format!("`sampler.zones` zone {index} is missing a sample `path`")
            }
            Self::NotAModifier { found } => {
                format!("`with` expects a modifier, found a {found} value")
            }
            Self::PerformFn(e) => e.to_string(),
            Self::RecursionLimit { function, limit } if function.is_empty() => {
                format!("expression nested more than {limit} levels deep")
            }
            Self::RecursionLimit { function, limit } => format!(
                "calling `{function}` exceeded the {limit}-call recursion limit; check for unbounded recursion"
            ),
            Self::Patch { patch, message, .. } => format!("patch `{patch}`: {message}"),
            Self::Other => String::new(),
        }
    }
}

/// The most recent evaluation failure in structured form.
#[derive(Clone, Debug, PartialEq)]
pub struct EvalError {
    pub kind: EvalErrorKind,
    pub message: String,
    /// Module key (source file) holding the innermost failing expression.
    pub file: String,
    /// Span of the innermost failing expression, inside `file`.
    pub span: Option<ByteSpan>,
    /// Module the evaluation was entered from.
    pub entry_file: String,
    /// Span of the innermost failing expression written in `entry_file`. It
    /// equals `span` unless the failure happened inside an imported function.
    pub entry_span: Option<ByteSpan>,
}

impl EvalError {
    pub fn code(&self) -> Option<DiagCode> {
        self.kind.code()
    }

    /// Builds the diagnostic for this failure. It points at the caller's own
    /// source when possible, and names the imported file otherwise.
    pub fn to_diagnostic(
        &self,
        fallback_code: DiagCode,
        fallback_file: &str,
        fallback_span: ByteSpan,
    ) -> Diagnostic {
        let (file, span) = match (self.entry_span, self.span) {
            (Some(span), _) => (self.entry_file.clone(), span),
            (None, Some(span)) => (self.file.clone(), span),
            (None, None) => (fallback_file.to_owned(), fallback_span),
        };
        let message = if file != self.file && !self.file.is_empty() {
            format!("{} (in `{}`)", self.message, self.file)
        } else {
            self.message.clone()
        };
        Diagnostic {
            code: self.code().unwrap_or(fallback_code).to_owned(),
            severity: DiagnosticSeverity::Error,
            file,
            span,
            message,
        }
    }
}

/// Up to three names from `pool` closest to `name`, nearest first.
pub fn nearest_names<'a>(name: &str, pool: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let wanted = name.to_ascii_lowercase();
    let limit = (wanted.chars().count() / 3).max(1);
    let mut scored: Vec<(usize, &str)> = pool
        .into_iter()
        .filter(|c| *c != name && !c.is_empty())
        .filter_map(|c| {
            let d = edit_distance(&wanted, &c.to_ascii_lowercase());
            (d <= limit).then_some((d, c))
        })
        .collect();
    scored.sort();
    scored.dedup();
    scored
        .into_iter()
        .take(3)
        .map(|(_, c)| c.to_owned())
        .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut row = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let substitute = prev[j] + usize::from(ca != cb);
            row.push(substitute.min(prev[j + 1] + 1).min(row[j] + 1));
        }
        prev = row;
    }
    prev[b.len()]
}
