//! Lexical `node` enforcement and SSA/DAG lowering of `.mz` `patch` declarations
//! into `muz_types::PatchProgram` + `muz_types::DeviceSpec`.
//!
//! # Where stateful operators may appear
//!
//! This is the single statement of the rule; [`StateContext`] and
//! `PatchLowerer::check_state_context` implement it.
//!
//! - A *stateful operator* is one that keeps state between samples: `osc`, `osc.*`,
//!   `noise.*`, `filter.*`, `waveguide.*`, `env.*`, `wavetable`, `shape`, `bow_junction`,
//!   `resonator`, `slew`, `hold`, `zone_reader`, `delay.read` and `delay.write`.
//! - It may appear anywhere inside the right-hand side of a `node` or inside the `out`
//!   expression, including inline and nested (`out stereo(filter.svf_lp(osc.saw(f), c))`).
//!   Every call site is its own lexical state: two textually distinct calls never share
//!   state, and state slots are allocated in left-to-right post-order.
//! - It may not appear in a `let` binding or a bare statement (`E0210`). The one bare
//!   statement allowed is `delay.write(...)`.
//! - `delay.read` must be the whole right-hand side of a `node`, so that `delay.write`
//!   can name it; each such delay must be written exactly once.
//! - `sin`, `cos` and `lfo.sync` are phase functions, not stateful operators, and are
//!   allowed everywhere.
//!
//! # Compile-time argument slots
//!
//! Some operator arguments are compile-time constants (`env.adsr` times, `detune` cents,
//! `clip` bounds, `delay.read` `max_s`, `keys_held` gap, `note.expr` slot, `bow_junction`
//! friction constants, `zone_reader` channel, `oversample`). A patch parameter used in such
//! a slot is read at compile time: [`compile_patch`] uses its declared default, and
//! [`compile_patch_instance`] uses the value written at the instance's call site. Such a
//! parameter is listed in [`CompiledPatch::compile_time_params`]; automating it is an error
//! ([`automated_compile_time_param_error`]).
//!
//! # Table arguments
//!
//! `shape` points, `wavetable` frames and `zone_reader` zones take a list literal, a
//! patch-local table `let`, a module table (`name`, `alias.name`, `alias.record.field`)
//! or a computed table: a call such as `ph.bernoulli_points(0.4)` written as the table
//! argument or as the value of a table `let` ([`computed_tables`]). `env.mseg` segments
//! take only a list literal or a table `let` of one. The caller supplies module and
//! computed tables in [`PatchExternData`]; computed tables are evaluated for each instance,
//! so the parameters they read are compile-time parameters, and they may not read a patch
//! signal (E0248). The hint-only first pass cannot see these tables and accepts them; a
//! complete compile ([`PatchExternData::complete`]) reports any that it was not given or
//! that is not a valid table of its kind (E0203, E0247), never substituting a default.
//!
//! # Lists
//!
//! `map(xs, fn(x) => ...)` repeats a part of the graph: the function is lowered once for
//! each element, with its own operator state, and may hold `let`s, `node`s and
//! `delay.write`s before its value. `xs` is `range(...)`, a list literal, a list `node` or
//! `let`, or a module list of numbers. A `node` or `let` can bind a list; signals leave it
//! through `sum(xs)` or `xs[i]` with a constant `i` (the `lists` module).

mod helpers;
mod lists;
mod reference;
use crate::types::{DimType, normalize_unit_value};
pub use helpers::SignalHelpers;
use muz_syntax::*;
use muz_types::DiagCode;
use muz_types::{
    ByteSpan, DeviceCategory, DeviceSpec, Diagnostic, DiagnosticSeverity, ParamIdx, ParamScale,
    ParamSpec, PatchOp, PatchProgram, SampleZoneSpec, WarpMode,
};
use reference::context_fields;
pub use reference::signal_reference;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Clone, Debug)]
pub struct CompiledPatch {
    pub program: PatchProgram,
    pub device_spec: DeviceSpec,
    /// Ids of parameters read in compile-time operator slots (see the module docs). Their
    /// runtime value cannot reach those slots, so automating them is an error.
    pub compile_time_params: BTreeSet<String>,
    /// Module key (source file) of the declaration.
    pub file: String,
    /// Span of the `patch` declaration.
    pub span: ByteSpan,
    /// For each instruction of `program.ops`, the span of the expression it was lowered
    /// from (a parameter's name for its `Param` instruction).
    pub op_spans: Vec<ByteSpan>,
    /// For an inlined instruction, its expression in the defining function.
    /// The corresponding op_span identifies the outermost call in this patch.
    pub helper_spans: BTreeMap<u16, ByteSpan>,
}

/// The longest delay a `delay.read` may declare (`max_s`), in seconds; a larger value is
/// E0246. The engine refuses the same programs (`muz_kernels::MAX_DELAY_READ_S`), since
/// each read reserves `max_s` of samples per voice.
pub const MAX_DELAY_READ_S: f64 = 10.0;

impl CompiledPatch {
    /// Moves the source spans to the same declaration text now starting at `decl_start`.
    pub fn relocate_to(&mut self, decl_start: u32) {
        let delta = i64::from(decl_start) - i64::from(self.span.start);
        if delta == 0 {
            return;
        }
        let shift = |s: &mut ByteSpan| {
            s.start = (i64::from(s.start) + delta) as u32;
            s.end = (i64::from(s.end) + delta) as u32;
        };
        shift(&mut self.span);
        self.op_spans.iter_mut().for_each(shift);
    }

    /// True if parameter `id` is read in a compile-time operator slot.
    pub fn is_compile_time_param(&self, id: &str) -> bool {
        self.compile_time_params.contains(id)
    }

    /// Source span of instruction `op` of `program`: the expression it was lowered from.
    pub fn op_span(&self, op: u16) -> Option<ByteSpan> {
        self.op_spans.get(usize::from(op)).copied()
    }

    /// E0249: the engine refused this patch's program. `op` is the instruction it names
    /// (a kernel `PatchError::op()`); the diagnostic points at the expression that
    /// instruction was lowered from, or at the declaration when there is none. `detail`
    /// is the engine's reason.
    pub fn engine_rejection(&self, op: Option<u16>, detail: &str) -> Diagnostic {
        PatchError {
            kind: PatchErrorKind::EngineRejected {
                patch: self.program.name.clone(),
                detail: detail.to_owned(),
            },
            span: op.and_then(|op| self.op_span(op)).unwrap_or(self.span),
        }
        .to_diagnostic(&self.file)
    }
}

/// Optional pre-evaluated tables/zones/constants supplied by `muz-score` when compiling
/// patches that reference module-level `let`/`fn`-computed shape tables, wavetables, or zones.
#[derive(Clone, Debug, Default)]
pub struct PatchExternData {
    pub helpers: SignalHelpers,
    /// Module tables by name (`name` or `alias.name`, also `alias.record.field`).
    pub shape_tables: BTreeMap<String, Vec<[f32; 2]>>,
    pub wavetables: BTreeMap<String, Vec<Vec<f32>>>,
    pub sample_zones: BTreeMap<String, Vec<SampleZoneSpec>>,
    /// Module lists of numbers, by the same names.
    pub number_lists: BTreeMap<String, Vec<(f64, DimType)>>,
    /// Computed tables (see [`computed_tables`]) evaluated by the caller for this compile,
    /// keyed by the span (`start`, `end`) of the call.
    pub computed_tables: BTreeMap<(u32, u32), PatchTableValue>,
    /// True when the caller supplied every table it could resolve: a table argument that
    /// names a module table, an `alias.name` or a computed table that is not supplied
    /// above is then an error. False for the hint-only first pass, which cannot see them.
    pub complete: bool,
}

/// One evaluated table value, read as each table kind it is a valid form of.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PatchTableValue {
    /// A list of at least 2 `[x, y]` points.
    pub shape: Option<Vec<[f32; 2]>>,
    /// A non-empty list of non-empty frames of samples.
    pub frames: Option<Vec<Vec<f32>>>,
    /// A non-empty list of zone records with a `path`.
    pub zones: Option<Vec<SampleZoneSpec>>,
}

/// A call in a table position that the caller evaluates before compiling (a computed
/// table): the value of a patch-local table `let` (`let t = ph.bernoulli_points(0.4)`)
/// or a call written directly as a table argument (`shape(x, edge_points(0.2, 1.3))`).
#[derive(Clone, Debug)]
pub struct ComputedTable<'a> {
    /// The call expression; its span keys [`PatchExternData::computed_tables`].
    pub expr: &'a Expr,
    /// The patch-local `let` it is the value of, if any.
    pub let_name: Option<&'a str>,
    /// Patch parameters the call reads, directly or through the tables and constants it
    /// reads; they are fixed when the patch is compiled.
    pub params: BTreeSet<String>,
    /// Patch-local table `let`s the call reads, by name.
    pub tables: BTreeSet<String>,
    /// Patch-local constant `let`s the call reads, directly or through other tables and
    /// constants, in source order: `let`s whose value reads only parameters, module names
    /// and earlier constants (`let k = amt * 2`). The caller evaluates them first.
    pub constants: Vec<String>,
    /// Signals the call reads (`node`s, `let`s that read one, `note.*` and the other
    /// runtime values), directly or through the tables it reads, each with the span where
    /// it is read. A table cannot depend on a signal (E0248), so the caller should not
    /// evaluate such a call.
    pub signals: Vec<(String, ByteSpan)>,
}

/// Constructor values written at one instance's call site (`p(rel = 2s)`).
#[derive(Clone, Debug, Default)]
pub struct PatchInstance {
    /// Keyed by parameter name. Values are in canonical units, as produced by
    /// [`normalize_unit_value`] (Hz, seconds, ratio `0..1`, dB, semitones).
    pub values: BTreeMap<String, PatchInstanceValue>,
}

/// One call-site constructor value; `file`/`span` locate the argument for diagnostics.
#[derive(Clone, Debug)]
pub struct PatchInstanceValue {
    pub value: f64,
    pub dim: DimType,
    pub file: String,
    pub span: ByteSpan,
}

/// Typed patch diagnostic. Message text is built in one place, [`PatchErrorKind::message`].
#[derive(Clone, Debug, PartialEq)]
pub struct PatchError {
    pub kind: PatchErrorKind,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PatchErrorKind {
    /// E0201: dimension mismatch in arithmetic.
    Dimension { message: String },
    /// E0201: an operator argument has the wrong dimension.
    ArgDimension {
        op: String,
        arg: String,
        expected: ArgDim,
        found: DimType,
    },
    /// E0202: a call-site constructor value has the wrong dimension.
    InstanceDimension {
        param: String,
        expected: DimType,
        found: DimType,
    },
    /// E0203: undefined identifier.
    UndefinedIdent { name: String },
    /// E0213: unknown call.
    UnknownCall { name: String },
    /// E0230: an expression form the patch language does not support.
    Unsupported { what: String },
    /// E0231: a field access that names nothing.
    UnknownField { base: String, field: String },
    /// E0232: an unknown named argument.
    UnknownArgument {
        op: String,
        name: String,
        candidates: Vec<String>,
    },
    /// E0233: the same argument given twice.
    DuplicateArgument { op: String, name: String },
    /// E0234: more positional arguments than the operator takes.
    TooManyArguments {
        op: String,
        max: usize,
        found: usize,
    },
    /// E0235: a required argument is missing.
    MissingArgument { op: String, name: String },
    /// E0236: a compile-time slot received a runtime value.
    NotConstant { what: String },
    /// E0237: an enumerated argument has a value outside its set.
    InvalidChoice {
        op: String,
        arg: String,
        found: String,
        expected: Vec<String>,
    },
    /// E0238: `delay.write` target is not a `node` bound to `delay.read`.
    DelayTarget { found: String },
    /// E0239: a `delay.read` that is never written.
    DelayNotWritten { name: String },
    /// E0240: a `delay.read` written more than once.
    DelayWrittenTwice { name: String },
    /// E0241: a name bound twice in one patch.
    DuplicateBinding { name: String },
    /// E0242: more than one `out`.
    MultipleOut,
    /// E0243: an `oversample` factor outside {1, 2, 4}, or declared twice.
    InvalidOversample { found: Option<f64> },
    /// E0244: automation of a parameter read in a compile-time slot.
    AutomatedCompileTimeParam { patch: String, param: String },
    /// E0245: a call-site constructor value for a parameter the patch does not declare.
    UnknownInstanceParam {
        patch: String,
        name: String,
        candidates: Vec<String>,
    },
    /// E0246: a compile-time value outside an operation's domain.
    ConstDomain { op: String, detail: String },
    /// E0246: a compile-time operator argument outside the values it can mean.
    ArgRange {
        op: String,
        arg: String,
        value: f64,
        range: ArgRange,
    },
    /// E0347: a patch parameter value (its declared default or a call-site value) outside
    /// the values its type can mean.
    ParamRange {
        patch: String,
        param: String,
        value: f64,
        min: f64,
        max: f64,
    },
    /// E0247: a table argument that is not a table, or a malformed table entry.
    InvalidTable {
        op: String,
        arg: String,
        detail: String,
    },
    /// E0230: a list, or an operand of `range`, `map`, `sum` or `xs[i]`, that has no meaning.
    ListArgument { op: String, detail: String },
    /// E0248: a computed table reads a patch-local signal.
    TableReadsSignal { name: String },
    /// E0249: the engine refused the compiled program at this operation.
    EngineRejected { patch: String, detail: String },
}

impl PatchErrorKind {
    pub fn code(&self) -> DiagCode {
        match self {
            Self::Dimension { .. } | Self::ArgDimension { .. } => DiagCode::E0201,
            Self::InstanceDimension { .. } => DiagCode::E0202,
            Self::UndefinedIdent { .. } => DiagCode::E0203,
            Self::UnknownCall { .. } => DiagCode::E0213,
            Self::Unsupported { .. } | Self::ListArgument { .. } => DiagCode::E0230,
            Self::UnknownField { .. } => DiagCode::E0231,
            Self::UnknownArgument { .. } => DiagCode::E0232,
            Self::DuplicateArgument { .. } => DiagCode::E0233,
            Self::TooManyArguments { .. } => DiagCode::E0234,
            Self::MissingArgument { .. } => DiagCode::E0235,
            Self::NotConstant { .. } => DiagCode::E0236,
            Self::InvalidChoice { .. } => DiagCode::E0237,
            Self::DelayTarget { .. } => DiagCode::E0238,
            Self::DelayNotWritten { .. } => DiagCode::E0239,
            Self::DelayWrittenTwice { .. } => DiagCode::E0240,
            Self::DuplicateBinding { .. } => DiagCode::E0241,
            Self::MultipleOut => DiagCode::E0242,
            Self::InvalidOversample { .. } => DiagCode::E0243,
            Self::AutomatedCompileTimeParam { .. } => DiagCode::E0244,
            Self::UnknownInstanceParam { .. } => DiagCode::E0245,
            Self::ConstDomain { .. } | Self::ArgRange { .. } => DiagCode::E0246,
            Self::ParamRange { .. } => DiagCode::E0347,
            Self::InvalidTable { .. } => DiagCode::E0247,
            Self::TableReadsSignal { .. } => DiagCode::E0248,
            Self::EngineRejected { .. } => DiagCode::E0249,
        }
    }

    pub fn message(&self) -> String {
        fn did_you_mean(c: &[String]) -> String {
            if c.is_empty() {
                String::new()
            } else {
                let list: Vec<String> = c.iter().map(|s| format!("`{s}`")).collect();
                format!("; did you mean {}?", list.join(", "))
            }
        }
        match self {
            Self::Dimension { message } => message.clone(),
            Self::ArgDimension {
                op,
                arg,
                expected,
                found,
            } => format!("`{op}` argument `{arg}` expects {expected}, found `{found}`"),
            Self::InstanceDimension {
                param,
                expected,
                found,
            } => {
                format!("patch parameter `{param}` expects dimension `{expected}`, found `{found}`")
            }
            Self::UndefinedIdent { name } => format!("undefined identifier `{name}` in `patch`"),
            Self::UnknownCall { name } => {
                let suggestion = nearest_names(name, OP_NAMES.iter().copied())
                    .first()
                    .map(|op| format!(" Did you mean `{}`?", reference::signature(op)))
                    .unwrap_or_default();
                format!(
                    "unknown or unsupported call `{name}(...)` in `patch`.{suggestion} See `mz docs fields` for signal operators."
                )
            }
            Self::Unsupported { what } => format!("{what} is not supported inside `patch`"),
            Self::UnknownField { base, field } => {
                format!("`{base}` has no field `{field}` inside `patch`")
            }
            Self::UnknownArgument {
                op,
                name,
                candidates,
            } => format!(
                "unknown argument `{name}` for `{op}`{}",
                did_you_mean(candidates)
            ),
            Self::DuplicateArgument { op, name } => {
                format!("argument `{name}` of `{op}` is given more than once")
            }
            Self::TooManyArguments { op, max, found } => {
                format!("`{op}` takes at most {max} arguments, found {found}")
            }
            Self::MissingArgument { op, name } => {
                format!("`{op}` is missing required argument `{name}`")
            }
            Self::NotConstant { what } => format!(
                "{what} is not a compile-time constant; this argument is fixed when the patch is compiled"
            ),
            Self::InvalidChoice {
                op,
                arg,
                found,
                expected,
            } => format!(
                "`{op}` argument `{arg}` does not accept {found}; expected one of {}",
                expected.join(", ")
            ),
            Self::DelayTarget { found } => {
                format!("`delay.write` target {found} is not a `node` bound to `delay.read(...)`")
            }
            Self::DelayNotWritten { name } => {
                format!("delay `{name}` is read but never written by `delay.write({name}, ...)`")
            }
            Self::DelayWrittenTwice { name } => {
                format!("delay `{name}` is written by more than one `delay.write`")
            }
            Self::DuplicateBinding { name } => {
                format!("`{name}` is already bound in this `patch`")
            }
            Self::MultipleOut => {
                "a `patch` can only have one `out`; remove the extra output".to_owned()
            }
            Self::InvalidOversample { found: Some(v) } => {
                format!("`oversample` factor must be 1, 2, or 4, found {v}")
            }
            Self::InvalidOversample { found: None } => {
                "`oversample` is declared more than once in this `patch`".to_owned()
            }
            Self::AutomatedCompileTimeParam { patch, param } => format!(
                "parameter `{param}` of patch `{patch}` is fixed when the patch is compiled and cannot be automated"
            ),
            Self::UnknownInstanceParam {
                patch,
                name,
                candidates,
            } => format!(
                "patch `{patch}` has no parameter `{name}`{}",
                did_you_mean(candidates)
            ),
            Self::ConstDomain { op, detail } | Self::ListArgument { op, detail } => {
                format!("`{op}`: {detail}")
            }
            Self::ArgRange {
                op,
                arg,
                value,
                range,
            } => {
                let hint = match range.hint {
                    Some(RangeHint::DampingIsFraction) => {
                        "; `damping` is the fraction of the loop filter's memory kept each sample, not a cutoff frequency"
                    }
                    None => "",
                };
                format!(
                    "`{op}` argument `{arg}` must be {}, found {value}{hint}",
                    range_text(range.min, range.max)
                )
            }
            // The evaluator names the patch when it reports a call-site value.
            Self::ParamRange {
                param,
                value,
                min,
                max,
                ..
            } => format!(
                "patch parameter `{param}` must be {}, found {value}",
                range_text(*min, *max)
            ),
            Self::InvalidTable { op, arg, detail } => format!("`{op}` argument `{arg}`: {detail}"),
            Self::TableReadsSignal { name } => format!(
                "a computed table reads `{name}`, a signal or a name local to `map`; tables are computed once, when the patch is compiled"
            ),
            Self::EngineRejected { patch, detail } => {
                format!("the engine cannot run patch `{patch}` here: {detail}")
            }
        }
    }
}

/// "between `min` and `max`", or "at least `min`" for an open range.
fn range_text(min: f64, max: f64) -> String {
    if max.is_infinite() {
        format!("at least {min}")
    } else {
        format!("between {min} and {max}")
    }
}

impl PatchError {
    pub fn to_diagnostic(&self, file: &str) -> Diagnostic {
        Diagnostic {
            code: self.kind.code().to_owned(),
            severity: DiagnosticSeverity::Error,
            file: file.to_owned(),
            span: self.span,
            message: self.kind.message(),
        }
    }
}

/// Diagnostic for automating a parameter that a patch reads in a compile-time operator slot
/// (see [`CompiledPatch::compile_time_params`]). `file`/`span` locate the automation.
pub fn automated_compile_time_param_error(
    file: &str,
    span: ByteSpan,
    patch: &str,
    param: &str,
) -> Diagnostic {
    PatchError {
        kind: PatchErrorKind::AutomatedCompileTimeParam {
            patch: patch.to_owned(),
            param: param.to_owned(),
        },
        span,
    }
    .to_diagnostic(file)
}

/// Checks lexical `node` state identity, dimensional units, and lowers `PatchDecl` to `PatchProgram`.
///
/// `global_consts` maps module constant names (bare or `alias.name`) to their value and
/// dimension. A NaN value marks a constant whose value is not known in this compile (the
/// first, hint-only pass); it is accepted wherever a constant is, and range and domain
/// checks that depend on it are skipped.
pub fn compile_patch(
    file: &str,
    patch: &PatchDecl,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    diagnostics: &mut Vec<Diagnostic>,
) -> CompiledPatch {
    compile_patch_with_extern(
        file,
        patch,
        asset_names,
        global_consts,
        &PatchExternData::default(),
        diagnostics,
    )
}

/// Same as [`compile_patch`], with additional pre-evaluated shape tables, wavetables, and sample zones.
///
/// Parameters read in compile-time slots take their declared default.
pub fn compile_patch_with_extern(
    file: &str,
    patch: &PatchDecl,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    extern_data: &PatchExternData,
    diagnostics: &mut Vec<Diagnostic>,
) -> CompiledPatch {
    compile_impl(
        file,
        patch,
        asset_names,
        global_consts,
        extern_data,
        None,
        diagnostics,
    )
}

/// Compiles `patch` for one instance: parameters read in compile-time operator slots take
/// the value written at that instance's call site (`instance`), or their declared default
/// when the call site omits them. Unknown names and wrong dimensions in `instance` are
/// errors located at the call-site argument. In the returned `device_spec`, parameters in
/// [`CompiledPatch::compile_time_params`] have `automatable = false`.
pub fn compile_patch_instance(
    file: &str,
    patch: &PatchDecl,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    extern_data: &PatchExternData,
    instance: &PatchInstance,
    diagnostics: &mut Vec<Diagnostic>,
) -> CompiledPatch {
    compile_impl(
        file,
        patch,
        asset_names,
        global_consts,
        extern_data,
        Some(instance),
        diagnostics,
    )
}

/// The values a patch parameter of dimension `dim` can mean, inclusive, in canonical
/// units: a ratio is 0 to 1 (0% to 100%), a frequency or a time is not negative.
fn patch_param_range(dim: DimType) -> Option<(f64, f64)> {
    match dim {
        DimType::Ratio => Some((0.0, 1.0)),
        DimType::Hz | DimType::Seconds => Some((0.0, f64::INFINITY)),
        _ => None,
    }
}

/// E0347 for `value` of parameter `param` of `patch` outside [`patch_param_range`].
fn param_range_error(patch: &str, param: &str, dim: DimType, value: f64) -> Option<PatchErrorKind> {
    let (min, max) = patch_param_range(dim)?;
    (!value.is_nan() && !(min..=max).contains(&value)).then(|| PatchErrorKind::ParamRange {
        patch: patch.to_owned(),
        param: param.to_owned(),
        value,
        min,
        max,
    })
}

fn compile_impl(
    file: &str,
    patch: &PatchDecl,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    extern_data: &PatchExternData,
    instance: Option<&PatchInstance>,
    diagnostics: &mut Vec<Diagnostic>,
) -> CompiledPatch {
    let mut lowerer = PatchLowerer {
        file,
        asset_names,
        global_consts,
        extern_data,
        diagnostics,
        ops: Vec::new(),
        op_spans: Vec::new(),
        expansion: helpers::Expansion::default(),
        cur_span: patch.span,
        state_f32_slots: 0,
        delay_line_slots: 0,
        oversample: 1,
        oversample_span: None,
        feedback_edges: Vec::new(),
        shape_tables: Vec::new(),
        wavetables: Vec::new(),
        sample_zones: Vec::new(),
        env: BTreeMap::new(),
        bound: Vec::new(),
        unfolded: None,
        lists: BTreeMap::new(),
        map_depth: 0,
        map_elements: 0,
        expansion_reported: false,
        element_delays: Vec::new(),
        param_values: BTreeMap::new(),
        compile_time_params: BTreeSet::new(),
        local_consts: BTreeMap::new(),
        node_delay_refs: BTreeMap::new(),
        delay_writes: BTreeMap::new(),
        local_table_exprs: BTreeMap::new(),
        computed_info: computed_tables(patch)
            .into_iter()
            .map(|ct| {
                let key = (ct.expr.span.start, ct.expr.span.end);
                (key, (ct.params, ct.signals))
            })
            .collect(),
        computed_reported: BTreeSet::new(),
    };

    if let Some(inst) = instance {
        for (name, v) in &inst.values {
            if !patch.params.iter().any(|p| &p.name.name == name) {
                let names: Vec<&str> = patch.params.iter().map(|p| p.name.name.as_str()).collect();
                let err = PatchError {
                    kind: PatchErrorKind::UnknownInstanceParam {
                        patch: patch.name.name.clone(),
                        name: name.clone(),
                        candidates: nearest_names(name, names.iter().copied()),
                    },
                    span: v.span,
                };
                lowerer.diagnostics.push(err.to_diagnostic(&v.file));
            }
        }
    }

    // Register typed patch parameters as `Param(ParamIdx(i))`
    let mut param_specs = Vec::with_capacity(patch.params.len());
    let mut instance_overrides = Vec::new();
    for (idx, p) in patch.params.iter().enumerate() {
        let dim =
            p.ty.as_ref()
                .map_or(DimType::Scalar, DimType::from_type_ref);
        let default_val = if let Some(def) = &p.default {
            // A default may read earlier parameters' declared defaults; that does not make
            // them compile-time parameters.
            let (val, def_dim) = match lowerer.const_eval(def) {
                Ok(c) => (c.value, c.dim),
                Err(e) => {
                    lowerer.report_err(e);
                    (0.0, DimType::Any)
                }
            };
            if !def_dim.is_compatible_with(dim) {
                lowerer.error(
                    DiagCode::E0202,
                    def.span,
                    format!(
                        "patch parameter `{}` expects dimension `{dim}`, found `{def_dim}`",
                        p.name.name
                    ),
                );
            } else if let Some(err) = param_range_error(&patch.name.name, &p.name.name, dim, val) {
                lowerer.report(err, def.span);
            }
            val as f32
        } else {
            match dim {
                DimType::Hz => 1000.0,
                DimType::Seconds => 0.1,
                DimType::Ratio => 0.5,
                DimType::Db => 0.0,
                _ => 0.0,
            }
        };
        // The declared type's range: a call-site value outside it is an error
        // (E0347). A frequency may be a sub-audio modulation rate.
        let scale = match dim {
            DimType::Hz => ParamScale::LogHz {
                min_hz: 0.01,
                max_hz: 20_000.0,
            },
            DimType::Db => ParamScale::Decibel {
                min_db: -60.0,
                max_db: 24.0,
            },
            DimType::Ratio => ParamScale::Linear { min: 0.0, max: 1.0 },
            DimType::Seconds => ParamScale::Linear {
                min: 0.0005,
                max: 10.0,
            },
            DimType::Bool => ParamScale::Boolean,
            _ => ParamScale::Linear {
                min: -100.0,
                max: 100.0,
            },
        };
        // Compile-time slots in the body read the call-site value of an instance compile.
        if let Some(v) = instance.and_then(|i| i.values.get(&p.name.name)) {
            if let Some(kind) = v
                .dim
                .is_compatible_with(dim)
                .then(|| param_range_error(&patch.name.name, &p.name.name, dim, v.value))
                .flatten()
            {
                let err = PatchError { kind, span: v.span };
                lowerer.diagnostics.push(err.to_diagnostic(&v.file));
            } else if v.dim.is_compatible_with(dim) {
                instance_overrides.push((p.name.name.clone(), (v.value, dim)));
            } else {
                let err = PatchError {
                    kind: PatchErrorKind::InstanceDimension {
                        param: p.name.name.clone(),
                        expected: dim,
                        found: v.dim,
                    },
                    span: v.span,
                };
                lowerer.diagnostics.push(err.to_diagnostic(&v.file));
            }
        }
        lowerer.cur_span = p.name.span;
        let op_idx = lowerer.push_op(PatchOp::Param(ParamIdx(idx as u16)));
        lowerer.cur_span = patch.span;
        lowerer.bind_name(&p.name, op_idx, dim);
        lowerer
            .param_values
            .insert(p.name.name.clone(), (default_val as f64, dim));
        let domain = match dim {
            DimType::ScoreTick => muz_types::ParamDomain {
                display: muz_types::ParamUnit::Beats,
                ..muz_types::ParamDomain::native(muz_types::ParamUnit::Ticks)
            },
            DimType::Ratio => muz_types::ParamDomain::percent(),
            _ => muz_types::ParamDomain::native(match dim {
                DimType::Hz => muz_types::ParamUnit::Hz,
                DimType::Seconds => muz_types::ParamUnit::Seconds,
                DimType::Db => muz_types::ParamUnit::Db,
                DimType::Semitones => muz_types::ParamUnit::Semitones,
                DimType::Pitch => muz_types::ParamUnit::Pitch,
                DimType::Bpm => muz_types::ParamUnit::Bpm,
                _ => muz_types::ParamUnit::Scalar,
            }),
        };
        param_specs.push(ParamSpec {
            domain,
            index: ParamIdx(idx as u16),
            id: p.name.name.clone(),
            label: p.name.name.clone(),
            scale,
            default_value: default_val,
            automatable: true,
            per_voice: patch.kind == PatchKind::Instrument,
        });
    }

    // Defaults are evaluated against declared defaults; compile-time slots in the body read
    // the call-site values.
    lowerer.param_values.extend(instance_overrides);

    let table_let_indices = collect_table_only_let_indices(&patch.stmts, patch.out_expr.as_ref());

    let mut out_pair: Option<(u16, u16)> = None;
    for (stmt_idx, stmt) in patch.stmts.iter().enumerate() {
        match stmt {
            Stmt::Out(expr, span) | Stmt::Return(Some(expr), span) => {
                let pair = lowerer.lower_out_expr(expr);
                if out_pair.is_some() {
                    lowerer.report(PatchErrorKind::MultipleOut, *span);
                } else {
                    out_pair = Some(pair);
                }
            }
            _ => lowerer.lower_stmt(stmt, table_let_indices.contains(&stmt_idx)),
        }
    }

    let (out_left, out_right) = match out_pair {
        Some(pair) => {
            // A trailing block expression is an output too: after an `out` it is a second one.
            if let Some(tail) = &patch.out_expr {
                lowerer.report(PatchErrorKind::MultipleOut, tail.span);
            }
            pair
        }
        None => {
            if let Some(expr) = &patch.out_expr {
                lowerer.lower_out_expr(expr)
            } else {
                lowerer.error(
                    DiagCode::E0211,
                    patch.span,
                    format!("patch `{}` is missing an `out` expression", patch.name.name),
                );
                let z = lowerer.push_op(PatchOp::Const(0.0));
                (z, z)
            }
        }
    };

    lowerer.check_delay_pairing();

    let compile_time_params = std::mem::take(&mut lowerer.compile_time_params);
    if instance.is_some() {
        for ps in &mut param_specs {
            if compile_time_params.contains(&ps.id) {
                ps.automatable = false;
            }
        }
    }

    let op_spans = std::mem::take(&mut lowerer.op_spans);
    let program = PatchProgram {
        name: patch.name.name.clone(),
        state_f32_slots: lowerer.state_f32_slots,
        delay_line_slots: lowerer.delay_line_slots,
        ops: lowerer.ops,
        out_left,
        out_right,
        is_fx: matches!(patch.kind, PatchKind::Fx),
        oversample: lowerer.oversample,
        feedback_edges: lowerer.feedback_edges,
        shape_tables: lowerer.shape_tables,
        wavetables: lowerer.wavetables,
        sample_zones: lowerer.sample_zones,
    };

    let (audio_in, category) = match patch.kind {
        PatchKind::Instrument => (0, DeviceCategory::Instrument),
        PatchKind::Fx => (2, DeviceCategory::InsertFx),
    };

    let device_spec = DeviceSpec {
        type_id: format!("patch.{}", patch.name.name),
        category,
        audio_in_channels: audio_in,
        audio_out_channels: 2,
        sidechain_in_channels: 0,
        params: param_specs,
        supports_exact_checkpoint: true,
    };

    CompiledPatch {
        program,
        device_spec,
        compile_time_params,
        file: file.to_owned(),
        span: patch.span,
        op_spans,
        helper_spans: lowerer.expansion.definitions,
    }
}

/// Lexical context of an expression, which decides whether stateful operators may appear
/// there (see the module docs for the rule).
#[derive(Clone, Copy, PartialEq, Eq)]
enum StateContext {
    /// Direct top-level RHS of `node <id> = ...`: all stateful ops permitted, including `delay.read`.
    NodeTop,
    /// Nested inside a `node` RHS or inside `out ...`: stateful operators lower in deterministic
    /// left-to-right post-order with distinct monotonic `state_slot`s; `delay.read` remains
    /// restricted to top-level `node <id> = delay.read(...)`.
    StatefulExpr,
    /// Inside `let` bindings and bare statements: stateful ops forbidden (`E0210`).
    PureOnly,
}

impl StateContext {
    fn nested(self) -> Self {
        match self {
            Self::NodeTop | Self::StatefulExpr => Self::StatefulExpr,
            Self::PureOnly => Self::PureOnly,
        }
    }

    fn allows_stateful(self) -> bool {
        !matches!(self, Self::PureOnly)
    }
}

// ---------------------------------------------------------------------------------------
// Operator signatures
// ---------------------------------------------------------------------------------------

/// Dimension accepted by an operator argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgDim {
    /// `Scalar`, `Ratio`, `Signal` or `Bool`.
    Dimless,
    ScoreTime,
    Hz,
    Seconds,
    Bool,
    /// `Db`, or a dimensionless number read as dB.
    DbOrDimless,
    /// `Semitones`/cents, or a bare number read as cents.
    CentsOrScalar,
    /// `Pitch`, or a dimensionless MIDI note number.
    PitchOrDimless,
    /// `Hz`, `Seconds`, or dimensionless.
    HzSecondsOrDimless,
    /// Any numeric dimension.
    AnyNumeric,
}

impl ArgDim {
    fn accepts(self, d: DimType) -> bool {
        use DimType as D;
        let dimless = matches!(d, D::Scalar | D::Ratio | D::Signal | D::Bool);
        if d == D::Any {
            return true;
        }
        match self {
            Self::Dimless => dimless,
            Self::ScoreTime => d == D::ScoreTick,
            Self::Hz => d == D::Hz,
            Self::Seconds => d == D::Seconds,
            Self::Bool => d == D::Bool,
            Self::DbOrDimless => dimless || d == D::Db,
            Self::CentsOrScalar => matches!(d, D::Semitones | D::Scalar),
            Self::PitchOrDimless => dimless || d == D::Pitch,
            Self::HzSecondsOrDimless => dimless || matches!(d, D::Hz | D::Seconds),
            Self::AnyNumeric => !matches!(
                d,
                D::String
                    | D::Device
                    | D::List
                    | D::Record
                    | D::Pattern
                    | D::Curve
                    | D::Fn
                    | D::Stereo
            ),
        }
    }

    fn default_dim(self) -> DimType {
        match self {
            Self::ScoreTime => DimType::ScoreTick,
            Self::Hz => DimType::Hz,
            Self::Seconds => DimType::Seconds,
            Self::Bool => DimType::Bool,
            Self::DbOrDimless => DimType::Db,
            Self::CentsOrScalar => DimType::Scalar,
            _ => DimType::Scalar,
        }
    }
}

impl fmt::Display for ArgDim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Dimless => "a dimensionless value",
            Self::ScoreTime => "a period in beats or ticks",
            Self::Hz => "`Hz`",
            Self::Seconds => "a time (`s`/`ms`)",
            Self::Bool => "`Bool`",
            Self::DbOrDimless => "`Db` or a dimensionless value",
            Self::CentsOrScalar => "an interval (`c`/`st`) or a bare number of cents",
            Self::PitchOrDimless => "a pitch or MIDI note number",
            Self::HzSecondsOrDimless => "`Hz`, a time, or a dimensionless value",
            Self::AnyNumeric => "a number",
        };
        f.write_str(s)
    }
}

#[derive(Clone, Copy)]
enum ChoiceSet {
    Waveform,
    WarpMode,
    DelayInterp,
    ShapeQuality,
}

impl ChoiceSet {
    fn names(self) -> &'static [(&'static str, u8)] {
        match self {
            Self::Waveform => &[
                ("sine", 0),
                ("sin", 0),
                ("saw", 1),
                ("sawtooth", 1),
                ("square", 2),
                ("sq", 2),
                ("pulse", 2),
                ("triangle", 3),
                ("tri", 3),
                ("noise", 4),
                ("white", 4),
            ],
            Self::WarpMode => &[
                ("none", 0),
                ("bend", 1),
                ("asym", 2),
                ("asymmetric", 2),
                ("sync", 3),
                ("mirror", 4),
            ],
            Self::DelayInterp => &[("linear", 0), ("cubic", 1), ("allpass", 2), ("thiran", 2)],
            Self::ShapeQuality => &[("raw", 0), ("adaa", 1)],
        }
    }

    fn max_code(self) -> u8 {
        self.names().iter().map(|(_, c)| *c).max().unwrap_or(0)
    }

    fn expected(self) -> Vec<String> {
        let mut v: Vec<String> = self
            .names()
            .iter()
            .map(|(n, _)| format!("\"{n}\""))
            .collect();
        v.push(format!("an integer from 0 to {}", self.max_code()));
        v
    }
}

#[derive(Clone, Copy)]
enum ArgKind {
    /// Lowered to a signal op.
    Signal(ArgDim),
    /// Evaluated at compile time.
    Const(ArgDim),
    /// An enumerated name (string or bare word) or its integer code.
    Choice(ChoiceSet),
    /// A compile-time table (list literal or named table).
    Table,
    /// A `node` bound to `delay.read(...)`.
    DelayHandle,
}

#[derive(Clone, Copy)]
enum ArgDefault {
    Required,
    Value(f64),
    /// Signal slot defaulting to `note.freq`.
    NoteFreq,
}

#[derive(Clone, Copy)]
struct ArgSig {
    name: &'static str,
    alias: Option<&'static str>,
    kind: ArgKind,
    default: ArgDefault,
    /// The values the engine reads without clamping, in canonical units.
    range: Option<ArgRange>,
}

/// The values an operator argument can mean, inclusive, in canonical units (Hz, seconds).
/// A compile-time value outside them is E0246; a runtime signal is not checked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArgRange {
    pub min: f64,
    pub max: f64,
    pub hint: Option<RangeHint>,
}

impl ArgRange {
    fn contains(self, v: f64) -> bool {
        (self.min..=self.max).contains(&v)
    }
}

/// Why a value outside an [`ArgRange`] is likely a mistake, beyond being out of range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeHint {
    /// `damping` is a retain fraction, not a cutoff frequency (which it once was).
    DampingIsFraction,
}

impl ArgSig {
    fn matches(&self, name: &str) -> bool {
        self.name == name || self.alias == Some(name)
    }
}

const fn req(name: &'static str, kind: ArgKind) -> ArgSig {
    ArgSig {
        name,
        alias: None,
        kind,
        default: ArgDefault::Required,
        range: None,
    }
}

const fn opt(name: &'static str, kind: ArgKind, v: f64) -> ArgSig {
    ArgSig {
        name,
        alias: None,
        kind,
        default: ArgDefault::Value(v),
        range: None,
    }
}

/// `s`, accepting compile-time values from `min` to `max` only.
const fn within(mut s: ArgSig, min: f64, max: f64) -> ArgSig {
    s.range = Some(ArgRange {
        min,
        max,
        hint: None,
    });
    s
}

/// `s`, accepting compile-time values of at least zero only.
const fn non_negative(s: ArgSig) -> ArgSig {
    within(s, 0.0, f64::INFINITY)
}

/// A loop filter's `damping`: a retain fraction from 0 to 1.
const fn damping(v: f64) -> ArgSig {
    let mut s = opt("damping", SIG_DIMLESS, v);
    s.range = Some(ArgRange {
        min: 0.0,
        max: 1.0,
        hint: Some(RangeHint::DampingIsFraction),
    });
    s
}

const fn aliased(mut s: ArgSig, alias: &'static str) -> ArgSig {
    s.alias = Some(alias);
    s
}

struct OpSig {
    args: &'static [ArgSig],
    /// Extra positional arguments after the declared ones (`min`/`max`).
    variadic: Option<ArgKind>,
}

const SIG_DIMLESS: ArgKind = ArgKind::Signal(ArgDim::Dimless);
const SIG_HZ: ArgKind = ArgKind::Signal(ArgDim::Hz);
const SIG_SECONDS: ArgKind = ArgKind::Signal(ArgDim::Seconds);
const SIG_ANY: ArgKind = ArgKind::Signal(ArgDim::AnyNumeric);
const K_DIMLESS: ArgKind = ArgKind::Const(ArgDim::Dimless);
const K_SECONDS: ArgKind = ArgKind::Const(ArgDim::Seconds);
const K_BOOL: ArgKind = ArgKind::Const(ArgDim::Bool);

macro_rules! op_sig {
    ($name:ident, [$($a:expr),* $(,)?]) => {
        static $name: OpSig = OpSig { args: &[$($a),*], variadic: None };
    };
}

op_sig!(
    OSC,
    [
        req("waveform", ArgKind::Choice(ChoiceSet::Waveform)),
        non_negative(req("freq", SIG_HZ)),
        within(opt("duty", SIG_DIMLESS, 0.5), 0.0, 1.0),
        opt("fm", SIG_HZ, 0.0),
        opt("phase", SIG_DIMLESS, 0.0),
    ]
);
op_sig!(OSC_FREQ, [non_negative(req("freq", SIG_HZ))]);
op_sig!(
    OSC_SQUARE,
    [
        non_negative(req("freq", SIG_HZ)),
        within(opt("duty", SIG_DIMLESS, 0.5), 0.0, 1.0)
    ]
);
op_sig!(NO_ARGS, []);
static WAVETABLE: OpSig = OpSig {
    args: &[
        req("frames", ArgKind::Table),
        non_negative(ArgSig {
            name: "freq",
            alias: None,
            kind: SIG_HZ,
            default: ArgDefault::NoteFreq,
            range: None,
        }),
        within(opt("position", SIG_DIMLESS, 0.0), 0.0, 1.0),
        opt("warp_mode", ArgKind::Choice(ChoiceSet::WarpMode), 0.0),
        opt("warp", SIG_DIMLESS, 0.0),
    ],
    variadic: None,
};
op_sig!(
    SHAPE,
    [
        req("src", SIG_DIMLESS),
        req("points", ArgKind::Table),
        opt("adaa", K_BOOL, 1.0),
        opt("quality", ArgKind::Choice(ChoiceSet::ShapeQuality), 1.0),
    ]
);
op_sig!(
    BOW_JUNCTION,
    [
        req("v_h", SIG_DIMLESS),
        opt("v_bow", SIG_DIMLESS, 0.2),
        opt("force", SIG_DIMLESS, 0.5),
        opt("v_hr", SIG_DIMLESS, 0.0),
        // The junction clamps these to the ranges given.
        within(opt("z_eff", SIG_DIMLESS, 1.0), 0.0, 1.0e4),
        within(opt("mu_s", K_DIMLESS, 0.8), 0.0, 20.0),
        within(opt("mu_d", K_DIMLESS, 0.35), 0.0, 10.0),
        within(opt("v0", K_DIMLESS, 0.02), 0.0, 100.0),
        within(opt("noise", K_DIMLESS, 0.02), 0.0, 0.5),
    ]
);
op_sig!(
    RESONATOR,
    [
        req("input", SIG_DIMLESS),
        non_negative(req("freq", SIG_HZ)),
        non_negative(opt("decay", SIG_SECONDS, 0.5)),
    ]
);
op_sig!(
    DELAY_READ,
    [
        non_negative(req("delay_s", SIG_SECONDS)),
        opt("max_s", K_SECONDS, 0.1),
        opt("interp", ArgKind::Choice(ChoiceSet::DelayInterp), 0.0),
    ]
);
op_sig!(
    DELAY_WRITE,
    [
        req("delay", ArgKind::DelayHandle),
        req("input", SIG_DIMLESS),
        within(opt("feedback", SIG_DIMLESS, 1.0), -1.0, 1.0),
        damping(0.0),
    ]
);
op_sig!(
    SVF,
    [
        req("input", SIG_DIMLESS),
        non_negative(opt("cutoff", SIG_HZ, 1000.0)),
        // The filters clamp `q` to this range.
        within(opt("q", SIG_DIMLESS, 0.707), 0.1, 30.0),
    ]
);
op_sig!(
    ONE_POLE_LP,
    [
        req("input", SIG_DIMLESS),
        non_negative(opt("cutoff", SIG_HZ, 1000.0))
    ]
);
op_sig!(
    ONE_POLE_HP,
    [
        req("input", SIG_DIMLESS),
        non_negative(opt("cutoff", SIG_HZ, 30.0))
    ]
);
op_sig!(
    ALLPASS1,
    [
        req("input", SIG_DIMLESS),
        non_negative(opt("freq", SIG_HZ, 1000.0))
    ]
);
op_sig!(
    ENV_ADSR,
    [
        // `env.adsr` clamps its times to these ranges.
        within(opt("attack", K_SECONDS, 0.01), 0.0, 30.0),
        within(opt("decay", K_SECONDS, 0.15), 0.0, 60.0),
        within(opt("sustain", K_DIMLESS, 0.7), 0.0, 1.0),
        within(opt("release", K_SECONDS, 0.2), 0.0, 30.0),
        opt("one_shot", K_BOOL, 0.0),
    ]
);
op_sig!(
    ENV_MSEG,
    [
        req("attack", ArgKind::Table),
        opt("release", ArgKind::Table, 0.0),
        within(opt("sustain", K_DIMLESS, 0.7), 0.0, 1.0),
        opt("one_shot", K_BOOL, 0.0),
    ]
);
op_sig!(
    SLEW,
    [
        req("input", SIG_DIMLESS),
        // `slew` clamps its times to this range.
        within(opt("rise", SIG_SECONDS, 0.01), 0.0, 60.0),
        within(opt("fall", SIG_SECONDS, 0.01), 0.0, 60.0),
    ]
);
op_sig!(
    HOLD,
    [
        req("input", SIG_DIMLESS),
        non_negative(opt("rate_hz", SIG_HZ, 10.0))
    ]
);
op_sig!(
    ZONE_READER,
    [
        req("zones", ArgKind::Table),
        opt("channel", K_DIMLESS, 0.0),
        // The reader clamps its playback speed to this range.
        within(opt("speed", SIG_DIMLESS, 1.0), 0.0, 64.0),
    ]
);
op_sig!(
    WAVEGUIDE_STRING,
    [
        req("excite", SIG_DIMLESS),
        non_negative(req("freq", SIG_HZ)),
        within(opt("feedback", SIG_DIMLESS, 0.992), -1.0, 1.0),
        damping(0.3),
    ]
);
op_sig!(
    LFO_SYNC,
    [
        within(
            opt(
                "period",
                ArgKind::Signal(ArgDim::ScoreTime),
                muz_types::CANONICAL_PPQ as f64
            ),
            1.,
            f64::INFINITY
        ),
        aliased(
            opt("wave", ArgKind::Choice(ChoiceSet::Waveform), 0.0),
            "waveform"
        ),
        opt("phase", SIG_DIMLESS, 0.0),
    ]
);
op_sig!(
    DETUNE,
    [req("cents", ArgKind::Const(ArgDim::CentsOrScalar))]
);
op_sig!(KEYS_HELD, [non_negative(opt("gap", K_SECONDS, 0.05))]);
op_sig!(NOTE_EXPR, [req("slot", K_DIMLESS)]);
op_sig!(X_DIMLESS, [req("x", SIG_DIMLESS)]);
op_sig!(X_ANY, [req("x", SIG_ANY)]);
op_sig!(
    RECIP,
    [req("x", ArgKind::Signal(ArgDim::HzSecondsOrDimless))]
);
op_sig!(
    CLIP,
    [
        req("src", SIG_DIMLESS),
        opt("min", K_DIMLESS, -1.0),
        opt("max", K_DIMLESS, 1.0),
    ]
);
op_sig!(
    CLAMP,
    [
        req("src", SIG_ANY),
        req("min", SIG_ANY),
        req("max", SIG_ANY)
    ]
);
static MIN_MAX: OpSig = OpSig {
    args: &[req("a", SIG_ANY), req("b", SIG_ANY)],
    variadic: Some(SIG_ANY),
};
op_sig!(POW, [req("base", SIG_DIMLESS), req("exp", SIG_DIMLESS)]);
op_sig!(DB_TO_LIN, [req("db", ArgKind::Signal(ArgDim::DbOrDimless))]);
op_sig!(
    MIDI_TO_HZ,
    [req("midi", ArgKind::Signal(ArgDim::PitchOrDimless))]
);
op_sig!(HZ_TO_MIDI, [req("hz", SIG_HZ)]);
op_sig!(OVERSAMPLE, [req("factor", K_DIMLESS)]);

macro_rules! operators {
    ($($($name:literal)|+ => $sig:expr,)+) => {
        const OP_NAMES: &[&str] = &[$($($name,)+)+];
        fn op_signature(path: &str) -> Option<&'static OpSig> {
            match path {
                $($($name)|+ => Some($sig),)+
                _ => None,
            }
        }
    };
}
operators! {
        "osc" => &OSC,
        "osc.sine" | "osc.saw" | "osc.triangle" | "osc.tri" => &OSC_FREQ,
        "osc.square" => &OSC_SQUARE,
        "noise.white" => &NO_ARGS,
        "wavetable" => &WAVETABLE,
        "shape" => &SHAPE,
        "bow_junction" => &BOW_JUNCTION,
        "resonator" => &RESONATOR,
        "delay.read" => &DELAY_READ,
        "delay.write" => &DELAY_WRITE,
        "filter.svf_lp" | "filter.svf_hp" | "filter.svf_bp" | "filter.notch" => &SVF,
        "filter.one_pole_lp" => &ONE_POLE_LP,
        "filter.one_pole_hp" => &ONE_POLE_HP,
        "filter.allpass1" => &ALLPASS1,
        "env.adsr" => &ENV_ADSR,
        "env.mseg" => &ENV_MSEG,
        "slew" => &SLEW,
        "hold" => &HOLD,
        "zone_reader" => &ZONE_READER,
        "waveguide.string" => &WAVEGUIDE_STRING,
        "lfo.sync" => &LFO_SYNC,
        "detune" => &DETUNE,
        "keys_held" => &KEYS_HELD,
        "note.expr" => &NOTE_EXPR,
        "tanh" | "exp2" | "sqrt" | "exp" | "sin" | "cos" | "lin_to_db" | "db_of" => &X_DIMLESS,
        // A logarithm of a dimensioned quantity reads its value in canonical units.
        "abs" | "log2" | "ln" | "log" => &X_ANY,
        "recip" => &RECIP,
        "clip" => &CLIP,
        "clamp" => &CLAMP,
        "min" | "max" => &MIN_MAX,
        "pow" => &POW,
        "db_to_lin" | "gain_of" => &DB_TO_LIN,
        "midi_to_hz" => &MIDI_TO_HZ,
        "hz_to_midi" => &HZ_TO_MIDI,
        "oversample" => &OVERSAMPLE,
}

/// Pure math builtins that may also be evaluated at compile time.
fn is_const_math(path: &str) -> bool {
    matches!(
        path,
        "min"
            | "max"
            | "clamp"
            | "abs"
            | "sqrt"
            | "exp"
            | "exp2"
            | "ln"
            | "log"
            | "log2"
            | "pow"
            | "recip"
            | "db_to_lin"
            | "gain_of"
            | "lin_to_db"
            | "db_of"
            | "midi_to_hz"
            | "hz_to_midi"
            | "sin"
            | "cos"
            | "tanh"
    )
}

/// Arguments of one call bound to an [`OpSig`].
struct Bound<'e> {
    slots: Vec<Option<&'e CallArg>>,
    extra: Vec<&'e CallArg>,
}

/// Binds call arguments to a signature. Named arguments bind first; positional arguments
/// then fill, in order, the parameters not already bound by name.
fn bind_args<'e>(
    op: &str,
    sig: &OpSig,
    args: &'e [CallArg],
    call_span: ByteSpan,
    errors: &mut Vec<PatchError>,
) -> Bound<'e> {
    let mut slots: Vec<Option<&'e CallArg>> = vec![None; sig.args.len()];
    let mut extra = Vec::new();
    for a in args {
        let Some(n) = &a.name else { continue };
        match sig.args.iter().position(|s| s.matches(&n.name)) {
            Some(i) if slots[i].is_some() => errors.push(PatchError {
                kind: PatchErrorKind::DuplicateArgument {
                    op: op.to_owned(),
                    name: sig.args[i].name.to_owned(),
                },
                span: n.span,
            }),
            Some(i) => slots[i] = Some(a),
            None => {
                let names = sig
                    .args
                    .iter()
                    .flat_map(|s| std::iter::once(s.name).chain(s.alias));
                errors.push(PatchError {
                    kind: PatchErrorKind::UnknownArgument {
                        op: op.to_owned(),
                        name: n.name.clone(),
                        candidates: nearest_names(&n.name, names),
                    },
                    span: n.span,
                });
            }
        }
    }
    let mut next = 0usize;
    let mut too_many_reported = false;
    for a in args.iter().filter(|a| a.name.is_none()) {
        while next < slots.len() && slots[next].is_some() {
            next += 1;
        }
        if next < slots.len() {
            slots[next] = Some(a);
            next += 1;
        } else if sig.variadic.is_some() {
            extra.push(a);
        } else if !too_many_reported {
            too_many_reported = true;
            errors.push(PatchError {
                kind: PatchErrorKind::TooManyArguments {
                    op: op.to_owned(),
                    max: sig.args.len(),
                    found: args.len(),
                },
                span: a.span,
            });
        }
    }
    for (s, slot) in sig.args.iter().zip(&slots) {
        if slot.is_none() && matches!(s.default, ArgDefault::Required) {
            errors.push(PatchError {
                kind: PatchErrorKind::MissingArgument {
                    op: op.to_owned(),
                    name: s.name.to_owned(),
                },
                span: call_span,
            });
        }
    }
    Bound { slots, extra }
}

/// Up to three names closest to `target` by edit distance.
fn nearest_names<'a>(target: &str, names: impl Iterator<Item = &'a str>) -> Vec<String> {
    fn lev(a: &str, b: &str) -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut cur = vec![i + 1; b.len() + 1];
            for (j, cb) in b.iter().enumerate() {
                let cost = usize::from(ca != *cb);
                cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
            }
            prev = cur;
        }
        prev[b.len()]
    }
    let limit = (target.chars().count() / 3).max(2);
    let mut scored: Vec<(usize, &str)> = names
        .map(|n| (lev(target, n), n))
        .filter(|(d, _)| *d <= limit)
        .collect();
    scored.sort();
    scored.dedup_by(|a, b| a.1 == b.1);
    scored
        .into_iter()
        .take(3)
        .map(|(_, n)| n.to_owned())
        .collect()
}

fn binary_op_label(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Mod => "modulo `%`",
        BinaryOp::Eq => "comparison `==`",
        BinaryOp::NotEq => "comparison `!=`",
        BinaryOp::Lt => "comparison `<`",
        BinaryOp::LtEq => "comparison `<=`",
        BinaryOp::Gt => "comparison `>`",
        BinaryOp::GtEq => "comparison `>=`",
        BinaryOp::And => "`&&`",
        BinaryOp::Or => "`||`",
        BinaryOp::Range => "range `..`",
        BinaryOp::Arrow => "`->`",
        BinaryOp::SendAt => "`@`",
        BinaryOp::Add => "`+`",
        BinaryOp::Sub => "`-`",
        BinaryOp::Mul => "`*`",
        BinaryOp::Div => "`/`",
    }
}

fn expr_kind_label(kind: &ExprKind) -> &'static str {
    match kind {
        ExprKind::StringLit(_) => "a string literal",
        ExprKind::Index { .. } => "indexing",
        ExprKind::List(_) => "a list literal",
        ExprKind::Spread(_) => "a spread `...`",
        ExprKind::Record(_) => "a record literal",
        ExprKind::Lambda { .. } => "a lambda",
        ExprKind::Score(_) => "a `score` block",
        ExprKind::Drums(_) => "a `drums` block",
        ExprKind::PrefixCmp { .. } => "a prefix comparison",
        ExprKind::Block { .. } => "a block expression",
        ExprKind::If { .. } => "an `if` expression",
        _ => "this expression",
    }
}

/// A compile-time value and the patch parameters it was computed from.
///
/// `unknown` marks a value computed from a module constant whose value is not known in
/// this compile (see [`compile_patch`]); its `value` is NaN and its domain is not checked.
#[derive(Clone, Debug)]
struct ConstVal {
    value: f64,
    dim: DimType,
    params: BTreeSet<String>,
    unknown: bool,
}

impl ConstVal {
    fn leaf(value: f64, dim: DimType) -> Self {
        Self {
            value,
            dim,
            params: BTreeSet::new(),
            unknown: false,
        }
    }

    /// A module constant; a NaN value means "not known in this compile".
    fn module_const(value: f64, dim: DimType) -> Self {
        Self {
            unknown: value.is_nan(),
            ..Self::leaf(value, dim)
        }
    }
}

struct PatchLowerer<'a> {
    expansion: helpers::Expansion,
    file: &'a str,
    asset_names: &'a BTreeSet<String>,
    global_consts: &'a BTreeMap<String, (f64, DimType)>,
    extern_data: &'a PatchExternData,
    diagnostics: &'a mut Vec<Diagnostic>,
    ops: Vec<PatchOp>,
    /// Span of the expression each instruction of `ops` was lowered from.
    op_spans: Vec<ByteSpan>,
    /// Span of the expression being lowered.
    cur_span: ByteSpan,
    state_f32_slots: u16,
    delay_line_slots: u16,
    oversample: u8,
    oversample_span: Option<ByteSpan>,
    feedback_edges: Vec<(u16, u16)>,
    shape_tables: Vec<Vec<[f32; 2]>>,
    wavetables: Vec<Vec<Vec<f32>>>,
    sample_zones: Vec<SampleZoneSpec>,
    env: BTreeMap<String, (u16, DimType)>,
    /// The names in `env` and `local_table_exprs`, in the order they were bound, each with
    /// the binding that it hides until the `map` element ends.
    bound: Vec<(String, Option<lists::Binding>)>,
    /// The innermost expression that `map` could not fold in this element. What contains it
    /// is not folded either.
    unfolded: Option<ByteSpan>,
    /// `let`/`node` bindings of a list, which are in `env` as well.
    lists: BTreeMap<String, lists::Elements>,
    /// How many `map` functions enclose the expression being lowered.
    map_depth: usize,
    /// How many elements `map` has lowered so far.
    map_elements: usize,
    /// Whether the limit on what `map` expands to has been reported.
    expansion_reported: bool,
    /// The `delay.read` nodes bound inside `map` functions, one entry per element.
    element_delays: Vec<(String, (u16, u16, ByteSpan))>,
    /// Value each parameter has in compile-time slots (default or call-site value).
    param_values: BTreeMap<String, (f64, DimType)>,
    compile_time_params: BTreeSet<String>,
    /// Patch-local `let`/`node` bindings whose value is a compile-time constant.
    local_consts: BTreeMap<String, ConstVal>,
    /// `node <name> = delay.read(...)`: (delay slot, read op, name span).
    node_delay_refs: BTreeMap<String, (u16, u16, ByteSpan)>,
    /// Spans of the `delay.write` calls per delay slot.
    delay_writes: BTreeMap<u16, Vec<ByteSpan>>,
    local_table_exprs: BTreeMap<String, Expr>,
    /// Computed tables of this patch by call span: (parameters read, signals read).
    computed_info: BTreeMap<(u32, u32), ComputedInfo>,
    /// Spans of the signal reads already reported as E0248.
    computed_reported: BTreeSet<(u32, u32)>,
}

impl<'a> PatchLowerer<'a> {
    fn error(&mut self, code: DiagCode, span: ByteSpan, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            code: code.to_owned(),
            severity: DiagnosticSeverity::Error,
            file: self.file.to_owned(),
            span,
            message: msg.into(),
        });
    }

    fn report(&mut self, kind: PatchErrorKind, span: ByteSpan) {
        let d = PatchError { kind, span }.to_diagnostic(self.file);
        self.diagnostics.push(d);
    }

    fn report_err(&mut self, err: PatchError) {
        let d = err.to_diagnostic(self.file);
        self.diagnostics.push(d);
    }

    fn push_op(&mut self, op: PatchOp) -> u16 {
        let idx = self.ops.len() as u16;
        self.ops.push(op);
        if let Some(call) = self.expansion.caller() {
            self.op_spans.push(call);
            self.expansion.definitions.insert(idx, self.cur_span);
        } else {
            self.op_spans.push(self.cur_span);
        }
        idx
    }

    fn alloc_state(&mut self, count: u16) -> u16 {
        let slot = self.state_f32_slots;
        self.state_f32_slots = self.state_f32_slots.saturating_add(count);
        slot
    }

    fn alloc_delay(&mut self) -> u16 {
        let slot = self.delay_line_slots;
        self.delay_line_slots = self.delay_line_slots.saturating_add(1);
        slot
    }

    fn is_bound(&self, name: &str) -> bool {
        self.env.contains_key(name) || self.local_table_exprs.contains_key(name)
    }

    /// Binds a parameter, `node` or `let` name; a name may be bound once per patch.
    fn bind_name(&mut self, ident: &Ident, idx: u16, mut dim: DimType) {
        if self.is_bound(&ident.name) {
            self.report(
                PatchErrorKind::DuplicateBinding {
                    name: ident.name.clone(),
                },
                ident.span,
            );
            // Reads of a name bound twice are not checked against either value.
            if self.map_depth > 0 {
                dim = DimType::Any;
            }
        }
        self.log_binding(&ident.name);
        self.env.insert(ident.name.clone(), (idx, dim));
    }

    fn record_local_const(&mut self, name: &str, value: &Expr) {
        if let Ok(c) = self.const_eval(value) {
            self.local_consts.insert(name.to_owned(), c);
        } else {
            self.local_consts.remove(name);
        }
    }

    /// Lowers one statement of a patch body or of a `map` function in it. `table_only`
    /// marks a `let` read only as a table argument.
    fn lower_stmt(&mut self, stmt: &Stmt, table_only: bool) {
        match stmt {
            Stmt::Node(ns) if self.is_list(&ns.value) => {
                let elements = self.lower_list(&ns.value, StateContext::StatefulExpr);
                self.bind_list(&ns.name, elements);
            }
            Stmt::Node(ns) => {
                let before_delays = self.delay_line_slots;
                let (idx, dim) = self.lower_expr(&ns.value, StateContext::NodeTop);
                self.bind_name(&ns.name, idx, dim);
                self.record_local_const(&ns.name.name, &ns.value);
                self.record_unseen_list(&ns.name.name, &ns.value);
                if self.delay_line_slots > before_delays
                    && let Some(PatchOp::DelayRead { delay_slot, .. }) =
                        self.ops.get(idx as usize).cloned()
                {
                    self.node_delay_refs
                        .insert(ns.name.name.clone(), (delay_slot, idx, ns.name.span));
                }
            }
            Stmt::Let(ld) => {
                if ld.name.name == "oversample" {
                    self.set_oversample(&ld.value, ld.span);
                }
                if table_only {
                    if let Some(ty) = &ld.ty {
                        let expected = DimType::from_type_ref(ty);
                        if !DimType::List.is_compatible_with(expected) {
                            self.error(
                                DiagCode::E0202,
                                ld.value.span,
                                format!(
                                    "binding `{}` declared as `{expected}`, found `List`",
                                    ld.name.name
                                ),
                            );
                        }
                    }
                    if self.is_bound(&ld.name.name) {
                        self.report(
                            PatchErrorKind::DuplicateBinding {
                                name: ld.name.name.clone(),
                            },
                            ld.name.span,
                        );
                    }
                    self.log_binding(&ld.name.name);
                    self.local_table_exprs
                        .insert(ld.name.name.clone(), ld.value.clone());
                    return;
                }
                let (idx, dim, elements) = if self.is_list(&ld.value) {
                    let elements = self.lower_list(&ld.value, StateContext::PureOnly);
                    (0, DimType::List, Some(elements))
                } else {
                    let (idx, dim) = self.lower_expr(&ld.value, StateContext::PureOnly);
                    (idx, dim, None)
                };
                if let Some(ty) = &ld.ty {
                    let expected = DimType::from_type_ref(ty);
                    if !dim.is_compatible_with(expected) {
                        self.error(
                            DiagCode::E0202,
                            ld.value.span,
                            format!(
                                "binding `{}` declared as `{expected}`, found `{dim}`",
                                ld.name.name
                            ),
                        );
                    }
                }
                if let Some(elements) = elements {
                    self.bind_list(&ld.name, elements);
                    return;
                }
                self.bind_name(&ld.name, idx, dim);
                self.record_local_const(&ld.name.name, &ld.value);
                self.record_unseen_list(&ld.name.name, &ld.value);
            }
            Stmt::Expr(e) => {
                // Allow bare `oversample(2)` and `delay.write(...)` statements inside `patch`.
                if let ExprKind::Call { callee, args } = &e.kind
                    && let Some(path) = expr_dotted_name(callee)
                {
                    if path == "oversample" {
                        let b = self.bind(&path, &OVERSAMPLE, args, e.span);
                        if let Some(a) = b.slots[0] {
                            self.set_oversample(&a.value, e.span);
                        }
                        return;
                    }
                    if path == "delay.write" {
                        self.lower_expr(e, StateContext::StatefulExpr);
                        return;
                    }
                }
                self.lower_expr(e, StateContext::PureOnly);
            }
            // The caller, which knows what an output means there, handles it.
            Stmt::Out(..) | Stmt::Return(..) => {}
        }
    }

    fn set_oversample(&mut self, expr: &Expr, span: ByteSpan) {
        if self.map_depth > 0 {
            let detail = "`oversample` sets the rate of the whole patch; write it outside `map`";
            self.list_error("map", detail, span);
            return;
        }
        if self.oversample_span.is_some() {
            self.report(PatchErrorKind::InvalidOversample { found: None }, span);
            return;
        }
        self.oversample_span = Some(span);
        let (v, dim) = self.const_value(expr);
        if dim == DimType::Any || v.is_nan() {
            return; // already reported, or not known in this compile
        }
        if !ArgDim::Dimless.accepts(dim) {
            self.report(
                PatchErrorKind::ArgDimension {
                    op: "oversample".to_owned(),
                    arg: "factor".to_owned(),
                    expected: ArgDim::Dimless,
                    found: dim,
                },
                expr.span,
            );
            return;
        }
        self.oversample = if let Some(n) = [1u8, 2, 4].into_iter().find(|&n| f64::from(n) == v) {
            n
        } else {
            self.report(
                PatchErrorKind::InvalidOversample { found: Some(v) },
                expr.span,
            );
            1
        };
    }

    /// Every `node <name> = delay.read(...)` must be written by exactly one `delay.write`.
    fn check_delay_pairing(&mut self) {
        let refs: Vec<(String, (u16, u16, ByteSpan))> = self
            .node_delay_refs
            .iter()
            .map(|(n, &delay)| (n.clone(), delay))
            .collect();
        // The same mistake in every element of a `map` is reported once.
        let mut reported = BTreeSet::new();
        for (name, (slot, _, span)) in refs.into_iter().chain(self.element_delays.clone()) {
            let writes = self.delay_writes.get(&slot).cloned().unwrap_or_default();
            if writes.len() != 1 && !reported.insert((span.start, span.end)) {
                continue;
            }
            if writes.is_empty() {
                self.report(PatchErrorKind::DelayNotWritten { name }, span);
            } else if writes.len() > 1 {
                self.report(PatchErrorKind::DelayWrittenTwice { name }, writes[1]);
            }
        }
    }

    // -----------------------------------------------------------------------------------
    // Compile-time evaluation
    // -----------------------------------------------------------------------------------

    /// Evaluates a compile-time expression, reporting any error. On error returns
    /// `(0.0, DimType::Any)`; compilation has then already failed.
    fn const_value(&mut self, expr: &Expr) -> (f64, DimType) {
        match self.const_eval(expr) {
            Ok(c) => {
                self.compile_time_params.extend(c.params);
                (c.value, c.dim)
            }
            Err(e) => {
                self.report_err(e);
                (0.0, DimType::Any)
            }
        }
    }

    fn const_eval(&self, expr: &Expr) -> Result<ConstVal, PatchError> {
        self.const_eval_from(expr, &mut |operand| self.const_eval(operand))
    }

    /// Evaluates `expr` from the values `operand` gives its operands.
    fn const_eval_from(
        &self,
        expr: &Expr,
        operand: &mut dyn FnMut(&Expr) -> Result<ConstVal, PatchError>,
    ) -> Result<ConstVal, PatchError> {
        #[cfg(test)]
        lists::W_patch_fold_cost::EVALUATED.set(lists::W_patch_fold_cost::EVALUATED.get() + 1);
        let err = |kind: PatchErrorKind| PatchError {
            kind,
            span: expr.span,
        };
        match &expr.kind {
            ExprKind::Number { value, unit, .. } => Ok(ConstVal::leaf(
                normalize_unit_value(*value, *unit),
                DimType::from_unit(*unit),
            )),
            ExprKind::Bool(b) => Ok(ConstVal::leaf(if *b { 1.0 } else { 0.0 }, DimType::Bool)),
            ExprKind::PitchLit { midi, .. } => Ok(ConstVal::leaf(*midi, DimType::Pitch)),
            ExprKind::Ident(name) => self.const_ident(name, expr.span),
            ExprKind::Field { base, field } => {
                if let ExprKind::Ident(root) = &base.kind
                    && matches!(root.as_str(), "note" | "audio" | "song")
                {
                    return Err(err(PatchErrorKind::NotConstant {
                        what: format!("runtime signal `{root}.{}`", field.name),
                    }));
                }
                if let Some(full) = expr_dotted_name(expr)
                    && let Some(&(v, d)) = self.global_consts.get(&full)
                {
                    return Ok(ConstVal::module_const(v, d));
                }
                if self.unseen_import_path(expr) {
                    return Ok(ConstVal::module_const(f64::NAN, DimType::Any));
                }
                if let ExprKind::Ident(root) = &base.kind
                    && (self.env.contains_key(root) || self.param_values.contains_key(root))
                {
                    return Err(err(PatchErrorKind::UnknownField {
                        base: root.clone(),
                        field: field.name.clone(),
                    }));
                }
                Err(err(self.unknown_field_kind(base, field)))
            }
            ExprKind::Unary { op, expr: inner } => {
                let mut v = operand(inner)?;
                match op {
                    UnaryOp::Pos => {}
                    UnaryOp::Neg => v.value = -v.value,
                    UnaryOp::Not => {
                        if !ArgDim::Dimless.accepts(v.dim) {
                            return Err(err(PatchErrorKind::Dimension {
                                message: format!("`!` expects `Bool`, found `{}`", v.dim),
                            }));
                        }
                        if !v.unknown {
                            v.value = if v.value != 0.0 { 0.0 } else { 1.0 };
                        }
                        v.dim = DimType::Bool;
                    }
                }
                Ok(v)
            }
            ExprKind::Binary { op, lhs, rhs } => {
                if !matches!(
                    op,
                    BinaryOp::Add
                        | BinaryOp::Sub
                        | BinaryOp::Mul
                        | BinaryOp::Div
                        | BinaryOp::And
                        | BinaryOp::Or
                ) {
                    return Err(err(PatchErrorKind::Unsupported {
                        what: binary_op_label(*op).to_owned(),
                    }));
                }
                let l = operand(lhs)?;
                let r = operand(rhs)?;
                let dim_err = |m: String| err(PatchErrorKind::Dimension { message: m });
                let (value, dim) = match op {
                    BinaryOp::Add => (
                        l.value + r.value,
                        crate::quantities::arithmetic(*op, l.dim, r.dim).map_err(dim_err)?,
                    ),
                    BinaryOp::Sub => (
                        l.value - r.value,
                        crate::quantities::arithmetic(*op, l.dim, r.dim).map_err(dim_err)?,
                    ),
                    BinaryOp::Mul => (
                        l.value * r.value,
                        crate::quantities::arithmetic(*op, l.dim, r.dim).map_err(dim_err)?,
                    ),
                    BinaryOp::Div => {
                        let dim =
                            crate::quantities::arithmetic(*op, l.dim, r.dim).map_err(dim_err)?;
                        if r.value == 0.0 {
                            return Err(err(PatchErrorKind::ConstDomain {
                                op: "/".to_owned(),
                                detail: "division by zero".to_owned(),
                            }));
                        }
                        (l.value / r.value, dim)
                    }
                    _ => {
                        let dim = bool_op_dim(*op, l.dim, r.dim).map_err(dim_err)?;
                        let (a, b) = (l.value != 0.0, r.value != 0.0);
                        // (Unknown operands are replaced by NaN below.)
                        let v = if *op == BinaryOp::And { a && b } else { a || b };
                        (if v { 1.0 } else { 0.0 }, dim)
                    }
                };
                let unknown = l.unknown || r.unknown;
                let mut params = l.params;
                params.extend(r.params);
                Ok(ConstVal {
                    value: if unknown { f64::NAN } else { value },
                    dim,
                    params,
                    unknown,
                })
            }
            ExprKind::Call { callee, args } => {
                let path = expr_dotted_name(callee).unwrap_or_default();
                self.const_call(&path, args, expr.span, operand)
            }
            ExprKind::Index { base, index } => self.const_index(base, index, expr.span),
            other => Err(err(PatchErrorKind::Unsupported {
                what: expr_kind_label(other).to_owned(),
            })),
        }
    }

    fn const_ident(&self, name: &str, span: ByteSpan) -> Result<ConstVal, PatchError> {
        let err = |kind: PatchErrorKind| PatchError { kind, span };
        if self.expansion.caller().is_some() {
            return Err(err(PatchErrorKind::NotConstant {
                what: format!("signal helper argument {name}"),
            }));
        }
        if let Some(&(v, d)) = self.param_values.get(name) {
            let mut c = ConstVal::leaf(v, d);
            c.params.insert(name.to_owned());
            return Ok(c);
        }
        if let Some(c) = self.local_consts.get(name) {
            return Ok(c.clone());
        }
        if self.env.contains_key(name) {
            return Err(err(PatchErrorKind::NotConstant {
                what: format!("signal `{name}`"),
            }));
        }
        if self.local_table_exprs.contains_key(name) {
            return Err(err(PatchErrorKind::NotConstant {
                what: format!("table `{name}`"),
            }));
        }
        if self.asset_names.contains(name) {
            return Err(err(PatchErrorKind::NotConstant {
                what: format!("asset `{name}`"),
            }));
        }
        if let Some(&(v, d)) = self.global_consts.get(name) {
            return Ok(ConstVal::module_const(v, d));
        }
        match name {
            "pi" | "PI" => Ok(ConstVal::leaf(std::f64::consts::PI, DimType::Scalar)),
            "tau" | "TAU" => Ok(ConstVal::leaf(std::f64::consts::TAU, DimType::Scalar)),
            "tempo" | "sample_rate" => Err(err(PatchErrorKind::NotConstant {
                what: format!("runtime signal `{name}`"),
            })),
            _ => Err(err(PatchErrorKind::UndefinedIdent {
                name: name.to_owned(),
            })),
        }
    }

    fn const_call(
        &self,
        path: &str,
        args: &[CallArg],
        span: ByteSpan,
        operand: &mut dyn FnMut(&Expr) -> Result<ConstVal, PatchError>,
    ) -> Result<ConstVal, PatchError> {
        let err = |kind: PatchErrorKind| PatchError { kind, span };
        let Some(sig) = op_signature(path) else {
            return Err(err(PatchErrorKind::UnknownCall {
                name: if path.is_empty() {
                    "<expr>".to_owned()
                } else {
                    path.to_owned()
                },
            }));
        };
        if !is_const_math(path) {
            return Err(err(PatchErrorKind::NotConstant {
                what: format!("`{path}(...)`"),
            }));
        }
        let mut errors = Vec::new();
        let bound = bind_args(path, sig, args, span, &mut errors);
        if let Some(e) = errors.into_iter().next() {
            return Err(e);
        }
        let mut vals = Vec::new();
        let mut params = BTreeSet::new();
        let mut unknown = false;
        let arg_list = bound
            .slots
            .iter()
            .flatten()
            .copied()
            .zip(sig.args.iter().map(|s| s.kind));
        let extra_kind = sig.variadic.unwrap_or(SIG_ANY);
        for (a, kind) in arg_list.chain(bound.extra.iter().map(|a| (*a, extra_kind))) {
            let c = operand(&a.value)?;
            let want = match kind {
                ArgKind::Signal(d) | ArgKind::Const(d) => d,
                _ => ArgDim::AnyNumeric,
            };
            if !want.accepts(c.dim) {
                let name = a.name.as_ref().map_or_else(
                    || sig.args.get(vals.len()).map_or("x", |s| s.name).to_owned(),
                    |n| n.name.clone(),
                );
                return Err(PatchError {
                    kind: PatchErrorKind::ArgDimension {
                        op: path.to_owned(),
                        arg: name,
                        expected: want,
                        found: c.dim,
                    },
                    span: a.value.span,
                });
            }
            params.extend(c.params.iter().cloned());
            unknown |= c.unknown;
            vals.push((c.value, c.dim));
        }
        let domain = |detail: &str| {
            Err(err(PatchErrorKind::ConstDomain {
                op: path.to_owned(),
                detail: detail.to_owned(),
            }))
        };
        let dim_err = |m: String| {
            err(PatchErrorKind::Dimension {
                message: format!("`{path}`: {m}"),
            })
        };
        let (v0, d0) = vals[0];
        let (value, dim) = match path {
            "min" | "max" => {
                let mut acc = (v0, d0);
                for &(v, d) in &vals[1..] {
                    let dim = crate::quantities::comparable(acc.1, d).map_err(dim_err)?;
                    let value = if path == "max" {
                        acc.0.max(v)
                    } else {
                        acc.0.min(v)
                    };
                    acc = (value, dim);
                }
                acc
            }
            "clamp" => {
                let (lo, lo_d) = vals[1];
                let (hi, hi_d) = vals[2];
                crate::quantities::comparable(d0, lo_d).map_err(dim_err)?;
                crate::quantities::comparable(d0, hi_d).map_err(dim_err)?;
                if lo > hi {
                    return domain("lower bound exceeds upper bound");
                }
                (v0.clamp(lo, hi), d0)
            }
            "abs" => (v0.abs(), d0),
            "sqrt" => {
                if v0 < 0.0 {
                    return domain("square root of a negative number");
                }
                (v0.sqrt(), DimType::Scalar)
            }
            "exp" => (v0.exp(), DimType::Scalar),
            "exp2" => (v0.exp2(), DimType::Scalar),
            "ln" | "log" | "log2" => {
                if v0 <= 0.0 {
                    return domain("logarithm of a non-positive number");
                }
                (
                    if path == "log2" { v0.log2() } else { v0.ln() },
                    DimType::Scalar,
                )
            }
            "pow" => (v0.powf(vals[1].0), DimType::Scalar),
            "recip" => {
                if v0 == 0.0 {
                    return domain("reciprocal of zero");
                }
                let dim = match d0 {
                    DimType::Hz => DimType::Seconds,
                    DimType::Seconds => DimType::Hz,
                    other => other,
                };
                (v0.recip(), dim)
            }
            "db_to_lin" | "gain_of" => (10.0_f64.powf(v0 / 20.0), DimType::Scalar),
            "lin_to_db" | "db_of" => {
                if v0 <= 0.0 {
                    return domain("level of a non-positive amplitude");
                }
                (20.0 * v0.log10(), DimType::Db)
            }
            "midi_to_hz" => (440.0 * 2.0_f64.powf((v0 - 69.0) / 12.0), DimType::Hz),
            "hz_to_midi" => {
                if v0 <= 0.0 {
                    return domain("non-positive frequency");
                }
                (69.0 + 12.0 * (v0 / 440.0).log2(), DimType::Scalar)
            }
            "sin" => (v0.sin(), DimType::Scalar),
            "cos" => (v0.cos(), DimType::Scalar),
            "tanh" => (v0.tanh(), DimType::Scalar),
            _ => unreachable!("is_const_math covers every arm"),
        };
        // An unknown operand is NaN, and NaN fails every domain comparison above, so only
        // known operands were checked.
        if unknown {
            return Ok(ConstVal {
                value: f64::NAN,
                dim,
                params,
                unknown,
            });
        }
        if !value.is_finite() {
            return domain("result is not a finite number");
        }
        Ok(ConstVal {
            value,
            dim,
            params,
            unknown,
        })
    }

    /// True in the first pass (`extern_data.complete == false`) for a dotted name
    /// `alias.name` whose root nothing in this compile binds: it may name a binding of an
    /// imported module, which only the complete compile can see (and reports when it does
    /// not exist), so the first pass reads it as a constant whose value is not known.
    fn unseen_import_path(&self, expr: &Expr) -> bool {
        if self.extern_data.complete {
            return false;
        }
        let Some(full) = expr_dotted_name(expr) else {
            return false;
        };
        let root = full.split('.').next().unwrap_or_default();
        let prefix = format!("{root}.");
        !matches!(root, "note" | "audio" | "song")
            && !self.is_bound(root)
            && !self.param_values.contains_key(root)
            && !self.asset_names.contains(root)
            && !self.global_consts.contains_key(root)
            && !self.global_consts.keys().any(|k| k.starts_with(&prefix))
    }

    fn unknown_field_kind(&self, base: &Expr, field: &Ident) -> PatchErrorKind {
        match expr_dotted_name(base) {
            Some(b) => {
                let root = b.split('.').next().unwrap_or_default().to_owned();
                if b == root
                    && !self.is_bound(&root)
                    && !self
                        .global_consts
                        .keys()
                        .any(|k| k.starts_with(&format!("{root}.")))
                {
                    PatchErrorKind::UndefinedIdent { name: root }
                } else {
                    PatchErrorKind::UnknownField {
                        base: b,
                        field: field.name.clone(),
                    }
                }
            }
            None => PatchErrorKind::UnknownField {
                base: "<expr>".to_owned(),
                field: field.name.clone(),
            },
        }
    }

    // -----------------------------------------------------------------------------------
    // Argument lowering
    // -----------------------------------------------------------------------------------

    fn bind<'e>(
        &mut self,
        path: &str,
        sig: &OpSig,
        args: &'e [CallArg],
        span: ByteSpan,
    ) -> Bound<'e> {
        let mut errors = Vec::new();
        let b = bind_args(path, sig, args, span, &mut errors);
        for e in errors {
            self.report_err(e);
        }
        b
    }

    /// Lowers signal argument `i`, checking its dimension; absent → its default.
    fn sig_arg(
        &mut self,
        path: &str,
        sig: &OpSig,
        b: &Bound<'_>,
        i: usize,
        ctx: StateContext,
    ) -> (u16, DimType) {
        let spec = sig.args[i];
        let ArgKind::Signal(want) = spec.kind else {
            unreachable!("sig_arg on a non-signal slot");
        };
        match b.slots[i] {
            Some(a) => {
                let (idx, dim) = self.lower_expr(&a.value, ctx);
                if !want.accepts(dim) {
                    self.report(
                        PatchErrorKind::ArgDimension {
                            op: path.to_owned(),
                            arg: spec.name.to_owned(),
                            expected: want,
                            found: dim,
                        },
                        a.value.span,
                    );
                } else if let Ok(c) = self.const_eval(&a.value)
                    && c.params.is_empty()
                    && !c.unknown
                {
                    // A signal that reads a parameter is not checked here: automation
                    // moves it at run time. Its written values are checked against the
                    // parameter type's range only.
                    self.check_range(path, spec, c.value, a.value.span);
                }
                (idx, dim)
            }
            None => match spec.default {
                ArgDefault::Value(v) => {
                    (self.push_op(PatchOp::Const(v as f32)), want.default_dim())
                }
                ArgDefault::NoteFreq => (self.push_op(PatchOp::NoteFreq), DimType::Hz),
                // Missing required argument: already reported by the binder.
                ArgDefault::Required => (self.push_op(PatchOp::Const(0.0)), DimType::Any),
            },
        }
    }

    /// Evaluates compile-time argument `i`, checking its dimension; absent → its default.
    fn const_arg(&mut self, path: &str, sig: &OpSig, b: &Bound<'_>, i: usize) -> (f64, DimType) {
        let spec = sig.args[i];
        let ArgKind::Const(want) = spec.kind else {
            unreachable!("const_arg on a non-constant slot");
        };
        match b.slots[i] {
            Some(a) => {
                let (v, dim) = self.const_value(&a.value);
                if !want.accepts(dim) {
                    self.report(
                        PatchErrorKind::ArgDimension {
                            op: path.to_owned(),
                            arg: spec.name.to_owned(),
                            expected: want,
                            found: dim,
                        },
                        a.value.span,
                    );
                } else if dim != DimType::Any {
                    self.check_range(path, spec, v, a.value.span);
                }
                (v, dim)
            }
            None => match spec.default {
                ArgDefault::Value(v) => (v, want.default_dim()),
                _ => (0.0, DimType::Any),
            },
        }
    }

    /// Reports compile-time `value` of argument `spec` of `path` when it lies outside the
    /// argument's range. A value not known in this compile (NaN) is not checked.
    fn check_range(&mut self, path: &str, spec: ArgSig, value: f64, span: ByteSpan) {
        if let Some(range) = spec.range
            && !value.is_nan()
            && !range.contains(value)
        {
            self.report(
                PatchErrorKind::ArgRange {
                    op: path.to_owned(),
                    arg: spec.name.to_owned(),
                    value,
                    range,
                },
                span,
            );
        }
    }

    /// Compile-time argument `i` that must be a whole number in `lo..=hi`.
    fn const_int_arg(
        &mut self,
        path: &str,
        sig: &OpSig,
        b: &Bound<'_>,
        i: usize,
        lo: f64,
        hi: f64,
    ) -> f64 {
        let (v, dim) = self.const_arg(path, sig, b, i);
        if v.is_nan() {
            return lo; // not known in this compile
        }
        if dim != DimType::Any && (v.fract() != 0.0 || v < lo || v > hi) {
            let span = b.slots[i].map_or(ByteSpan::default(), |a| a.value.span);
            self.report(
                PatchErrorKind::ConstDomain {
                    op: path.to_owned(),
                    detail: format!(
                        "argument `{}` must be a whole number from {lo} to {hi}, found {v}",
                        sig.args[i].name
                    ),
                },
                span,
            );
            return lo;
        }
        v
    }

    /// Enumerated argument `i`: a name from its set (string or bare word) or an integer code.
    fn choice_arg(&mut self, path: &str, sig: &OpSig, b: &Bound<'_>, i: usize) -> u8 {
        let spec = sig.args[i];
        let ArgKind::Choice(set) = spec.kind else {
            unreachable!("choice_arg on a non-choice slot");
        };
        let default = match spec.default {
            ArgDefault::Value(v) => v as u8,
            _ => 0,
        };
        let Some(a) = b.slots[i] else {
            return default;
        };
        let invalid = |this: &mut Self, found: String| {
            this.report(
                PatchErrorKind::InvalidChoice {
                    op: path.to_owned(),
                    arg: spec.name.to_owned(),
                    found,
                    expected: set.expected(),
                },
                a.value.span,
            );
            default
        };
        let word = match &a.value.kind {
            ExprKind::StringLit(s) => Some(s.clone()),
            ExprKind::Ident(s)
                if set.names().iter().any(|(n, _)| n.eq_ignore_ascii_case(s))
                    || !(self.is_bound(s) || self.global_consts.contains_key(s)) =>
            {
                Some(s.clone())
            }
            _ => None,
        };
        if let Some(w) = word {
            return match set.names().iter().find(|(n, _)| n.eq_ignore_ascii_case(&w)) {
                Some((_, code)) => *code,
                None => invalid(self, format!("\"{w}\"")),
            };
        }
        let (v, dim) = self.const_value(&a.value);
        if dim == DimType::Any || v.is_nan() {
            return default;
        }
        if !ArgDim::Dimless.accepts(dim)
            || v.fract() != 0.0
            || v < 0.0
            || v > f64::from(set.max_code())
        {
            return invalid(self, format!("{v}"));
        }
        v as u8
    }

    fn table_expr<'e>(b: &Bound<'e>, i: usize) -> Option<&'e Expr> {
        b.slots[i].map(|a| &a.value)
    }

    fn lower_out_expr(&mut self, expr: &Expr) -> (u16, u16) {
        if let ExprKind::Call { callee, args } = &expr.kind
            && let Some(path) = expr_dotted_name(callee)
            && path == "stereo"
        {
            for a in args {
                if let Some(n) = &a.name {
                    self.report(
                        PatchErrorKind::UnknownArgument {
                            op: "stereo".to_owned(),
                            name: n.name.clone(),
                            candidates: Vec::new(),
                        },
                        n.span,
                    );
                }
            }
            let positional: Vec<&CallArg> = args.iter().filter(|a| a.name.is_none()).collect();
            if positional.len() == 1 {
                let (m, _) = self.lower_expr(&positional[0].value, StateContext::StatefulExpr);
                return (m, m);
            } else if positional.len() == 2 {
                let (l, _) = self.lower_expr(&positional[0].value, StateContext::StatefulExpr);
                let (r, _) = self.lower_expr(&positional[1].value, StateContext::StatefulExpr);
                return (l, r);
            } else {
                self.error(
                            DiagCode::E0212,
                            expr.span,
                            format!(
                                "`stereo(...)` expects 1 (mono-to-stereo) or 2 (left, right) arguments, found {}",
                                positional.len()
                            ),
                        );
                let z = self.push_op(PatchOp::Const(0.0));
                return (z, z);
            }
        }
        let (m, _) = self.lower_expr(expr, StateContext::StatefulExpr);
        (m, m)
    }

    fn lower_expr(&mut self, expr: &Expr, ctx: StateContext) -> (u16, DimType) {
        let outer = std::mem::replace(&mut self.cur_span, expr.span);
        let lowered = self.lower_expr_here(expr, ctx);
        self.cur_span = outer;
        lowered
    }

    fn lower_expr_here(&mut self, expr: &Expr, ctx: StateContext) -> (u16, DimType) {
        if let Some(value) = self.helper_expr(expr) {
            return value;
        }
        if let Some(value) = self.folded(expr) {
            return value;
        }
        match &expr.kind {
            ExprKind::Number { value, unit, .. } => {
                let norm = normalize_unit_value(*value, *unit);
                let dim = DimType::from_unit(*unit);
                let idx = self.push_op(PatchOp::Const(norm as f32));
                (idx, dim)
            }
            ExprKind::Bool(b) => {
                let idx = self.push_op(PatchOp::Const(if *b { 1.0 } else { 0.0 }));
                (idx, DimType::Bool)
            }
            ExprKind::PitchLit { midi, .. } => {
                let idx = self.push_op(PatchOp::Const(*midi as f32));
                (idx, DimType::Pitch)
            }
            ExprKind::Ident(name) => {
                if self.asset_names.contains(name) {
                    self.error(
                        DiagCode::E0221,
                        expr.span,
                        format!("cannot reference module asset `{name}` directly inside a real-time `patch`"),
                    );
                    let idx = self.push_op(PatchOp::Const(0.0));
                    return (idx, DimType::Any);
                }
                if matches!(self.env.get(name), Some((_, DimType::List))) {
                    return self.list_as_signal(&format!("list `{name}`"), expr.span);
                }
                if let Some(&(idx, dim)) = self.env.get(name) {
                    return (idx, dim);
                }
                if self.local_table_exprs.contains_key(name) {
                    self.report(
                        PatchErrorKind::Unsupported {
                            what: format!("using table `{name}` as a signal"),
                        },
                        expr.span,
                    );
                    return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
                }
                if let Some(&(val, dim)) = self.global_consts.get(name) {
                    if dim == DimType::List && self.extern_data.complete {
                        self.report(
                            PatchErrorKind::Unsupported {
                                what: format!("using module table `{name}` as a signal"),
                            },
                            expr.span,
                        );
                        return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
                    }
                    let idx = self.push_op(PatchOp::Const(val as f32));
                    return (idx, dim);
                }
                match name.as_str() {
                    "tempo" => return (self.push_op(PatchOp::Tempo), DimType::Bpm),
                    "sample_rate" => return (self.push_op(PatchOp::SampleRate), DimType::Hz),
                    "pi" | "PI" => {
                        return (
                            self.push_op(PatchOp::Const(std::f32::consts::PI)),
                            DimType::Scalar,
                        );
                    }
                    "tau" | "TAU" => {
                        return (
                            self.push_op(PatchOp::Const(std::f32::consts::TAU)),
                            DimType::Scalar,
                        );
                    }
                    _ => {}
                }
                self.report(
                    PatchErrorKind::UndefinedIdent { name: name.clone() },
                    expr.span,
                );
                let idx = self.push_op(PatchOp::Const(0.0));
                (idx, DimType::Any)
            }
            ExprKind::Field { base, field } => {
                if let ExprKind::Ident(root) = &base.kind
                    && let Some(fields) = context_fields(root)
                {
                    if let Some((_, op, dim)) =
                        fields.iter().find(|(name, _, _)| *name == field.name)
                    {
                        return (self.push_op(op.clone()), *dim);
                    }
                    let names = fields
                        .iter()
                        .map(|(name, _, _)| *name)
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.error(DiagCode::E0203, field.span,
                            format!("unknown `{root}` field `{}`. Choose from {names}. See `mz docs fields`.",field.name));
                    return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
                }
                // Check qualified constant lookup `alias.name`
                if let Some(full) = expr_dotted_name(expr)
                    && let Some(&(val, dim)) = self.global_consts.get(&full)
                {
                    return (self.push_op(PatchOp::Const(val as f32)), dim);
                }
                if self.unseen_import_path(expr) {
                    return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
                }
                let kind = self.unknown_field_kind(base, field);
                let span = if matches!(kind, PatchErrorKind::UndefinedIdent { .. }) {
                    base.span
                } else {
                    field.span
                };
                self.report(kind, span);
                (self.push_op(PatchOp::Const(0.0)), DimType::Any)
            }
            ExprKind::Unary { op, expr: inner } => match op {
                UnaryOp::Pos => self.lower_expr(inner, ctx.nested()),
                UnaryOp::Neg => {
                    let (v, dim) = self.lower_expr(inner, ctx.nested());
                    let zero = self.push_op(PatchOp::Const(0.0));
                    let sub = self.push_op(PatchOp::Sub(zero, v));
                    (sub, dim)
                }
                UnaryOp::Not => {
                    let (v, dim) = self.lower_expr(inner, ctx.nested());
                    if !ArgDim::Dimless.accepts(dim) {
                        self.report(
                            PatchErrorKind::Dimension {
                                message: format!("`!` expects `Bool`, found `{dim}`"),
                            },
                            expr.span,
                        );
                    }
                    let one = self.push_op(PatchOp::Const(1.0));
                    let sub = self.push_op(PatchOp::Sub(one, v));
                    (sub, DimType::Bool)
                }
            },
            ExprKind::Binary { op, lhs, rhs } => {
                if !matches!(
                    op,
                    BinaryOp::Add
                        | BinaryOp::Sub
                        | BinaryOp::Mul
                        | BinaryOp::Div
                        | BinaryOp::And
                        | BinaryOp::Or
                ) {
                    self.report(
                        PatchErrorKind::Unsupported {
                            what: binary_op_label(*op).to_owned(),
                        },
                        expr.span,
                    );
                    return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
                }
                let sub_ctx = ctx.nested();
                let (l_idx, l_dim) = self.lower_expr(lhs, sub_ctx);
                let (r_idx, r_dim) = self.lower_expr(rhs, sub_ctx);
                // A divisor that is zero whatever the parameters are is an error here too.
                if *op == BinaryOp::Div
                    && let Ok(c) = self.const_eval(rhs)
                    && c.params.is_empty()
                    && !c.unknown
                    && c.value == 0.0
                {
                    self.report(
                        PatchErrorKind::ConstDomain {
                            op: "/".to_owned(),
                            detail: "division by zero".to_owned(),
                        },
                        rhs.span,
                    );
                }
                let checked = match op {
                    BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                        crate::quantities::arithmetic(*op, l_dim, r_dim)
                    }
                    _ => bool_op_dim(*op, l_dim, r_dim),
                };
                let dim = match checked {
                    Ok(d) => d,
                    Err(message) => {
                        self.report(PatchErrorKind::Dimension { message }, expr.span);
                        DimType::Any
                    }
                };
                let idx = match op {
                    BinaryOp::Add => self.push_op(PatchOp::Add(l_idx, r_idx)),
                    BinaryOp::Sub => self.push_op(PatchOp::Sub(l_idx, r_idx)),
                    BinaryOp::Mul => self.push_op(PatchOp::Mul(l_idx, r_idx)),
                    BinaryOp::Div => self.push_op(PatchOp::Div(l_idx, r_idx)),
                    // On `Bool` (0/1) operands: `a && b` = a·b, `a || b` = a + b − a·b.
                    BinaryOp::And => self.push_op(PatchOp::Mul(l_idx, r_idx)),
                    _ => {
                        let sum = self.push_op(PatchOp::Add(l_idx, r_idx));
                        let prod = self.push_op(PatchOp::Mul(l_idx, r_idx));
                        self.push_op(PatchOp::Sub(sum, prod))
                    }
                };
                (idx, dim)
            }
            ExprKind::Call { callee, args } => {
                let path = expr_dotted_name(callee).unwrap_or_default();
                self.lower_patch_call(&path, args, expr.span, ctx)
            }
            ExprKind::Index { base, index } => self.lower_index(base, index),
            ExprKind::List(_) => self.list_as_signal("a list", expr.span),
            other => {
                self.report(
                    PatchErrorKind::Unsupported {
                        what: expr_kind_label(other).to_owned(),
                    },
                    expr.span,
                );
                (self.push_op(PatchOp::Const(0.0)), DimType::Any)
            }
        }
    }

    fn list_as_signal(&mut self, what: &str, span: ByteSpan) -> (u16, DimType) {
        self.report(
            PatchErrorKind::Unsupported {
                what: format!("reading {what} as one signal (use `sum(xs)` or an element `xs[0]`)"),
            },
            span,
        );
        (self.push_op(PatchOp::Const(0.0)), DimType::Any)
    }

    /// Implements the stateful-operator placement rule from the module docs.
    fn check_state_context(&mut self, path: &str, span: ByteSpan, ctx: StateContext) {
        if path == "delay.read" {
            if ctx != StateContext::NodeTop {
                self.error(
                    DiagCode::E0210,
                    span,
                    "stateful operator `delay.read` must be bound directly to a `node`; write `node <id> = delay.read(...)`",
                );
            }
        } else if is_stateful_op(path) && !ctx.allows_stateful() {
            self.error(
                DiagCode::E0210,
                span,
                format!(
                    "stateful operator `{path}` cannot appear in a `let` binding or bare statement; write `node <id> = {path}(...)` or use it inside a `node` or `out` expression"
                ),
            );
        }
    }

    fn lower_patch_call(
        &mut self,
        path: &str,
        args: &[CallArg],
        span: ByteSpan,
        ctx: StateContext,
    ) -> (u16, DimType) {
        self.check_state_context(path, span, ctx);
        let c = ctx.nested();

        if path == "stereo" {
            self.error(
                DiagCode::E0212,
                span,
                "`stereo(...)` is only valid as the top-level expression of `out stereo(left, right)`; process each channel separately inside `out stereo(left, right)`",
            );
            let src = args
                .first()
                .map(|a| self.lower_expr(&a.value, c).0)
                .unwrap_or_else(|| self.push_op(PatchOp::Const(0.0)));
            return (src, DimType::Stereo);
        }
        let sig = match op_signature(path) {
            Some(sig) if path != "oversample" => sig,
            Some(_) => {
                self.report(
                    PatchErrorKind::Unsupported {
                        what: "using `oversample(...)` as an expression".to_owned(),
                    },
                    span,
                );
                return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
            }
            None => {
                if let Some(value) = self.inline_helper(path, args, span, ctx) {
                    return value;
                }
                match path {
                    "sum" => return self.lower_sum(args, span, ctx),
                    "map" | "range" => {
                        return self.list_as_signal(&format!("the list `{path}(...)`"), span);
                    }
                    _ => {}
                }
                let label = if path.is_empty() { "<expr>" } else { path };
                self.report(
                    PatchErrorKind::UnknownCall {
                        name: label.to_owned(),
                    },
                    span,
                );
                for a in args {
                    self.lower_expr(&a.value, c);
                }
                return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
            }
        };
        let b = self.bind(path, sig, args, span);

        match path {
            "detune" => {
                let (val, dim) = self.const_arg(path, sig, &b, 0);
                let cents = if dim == DimType::Semitones {
                    val * 100.0
                } else {
                    val
                };
                (
                    self.push_op(PatchOp::DetuneRatio {
                        cents: cents as f32,
                    }),
                    DimType::Scalar,
                )
            }
            "keys_held" => {
                let (gap_s, _) = self.const_arg(path, sig, &b, 0);
                (
                    self.push_op(PatchOp::KeysHeld {
                        gap_s: gap_s as f32,
                    }),
                    DimType::Scalar,
                )
            }
            "note.expr" => {
                let slot = self.const_int_arg(path, sig, &b, 0, 0.0, 255.0);
                (
                    self.push_op(PatchOp::NoteExpr { slot: slot as u8 }),
                    DimType::Signal,
                )
            }
            "tanh" => {
                let (src, _) = self.sig_arg(path, sig, &b, 0, c);
                (self.push_op(PatchOp::Tanh(src)), DimType::Signal)
            }
            "clip" => {
                let (src, _) = self.sig_arg(path, sig, &b, 0, c);
                let (min, _) = self.const_arg(path, sig, &b, 1);
                let (max, _) = self.const_arg(path, sig, &b, 2);
                if min > max {
                    self.report(
                        PatchErrorKind::ConstDomain {
                            op: path.to_owned(),
                            detail: "lower bound exceeds upper bound".to_owned(),
                        },
                        span,
                    );
                }
                (
                    self.push_op(PatchOp::Clip {
                        src,
                        min: min as f32,
                        max: max as f32,
                    }),
                    DimType::Signal,
                )
            }
            "clamp" => {
                let (src, sdim) = self.sig_arg(path, sig, &b, 0, c);
                let (min, min_dim) = self.sig_arg(path, sig, &b, 1, c);
                let (max, max_dim) = self.sig_arg(path, sig, &b, 2, c);
                for d in [min_dim, max_dim] {
                    if let Err(msg) = crate::quantities::comparable(sdim, d) {
                        self.report(
                            PatchErrorKind::Dimension {
                                message: format!("`clamp`: {msg}"),
                            },
                            span,
                        );
                    }
                }
                (self.push_op(PatchOp::Clamp { src, min, max }), sdim)
            }
            "max" | "min" => {
                let (mut acc, mut acc_dim) = self.sig_arg(path, sig, &b, 0, c);
                let mut rhs_list = vec![self.sig_arg(path, sig, &b, 1, c)];
                for extra in &b.extra {
                    rhs_list.push(self.lower_expr(&extra.value, c));
                }
                for (rhs, rhs_dim) in rhs_list {
                    acc_dim = match crate::quantities::comparable(acc_dim, rhs_dim) {
                        Ok(d) => d,
                        Err(msg) => {
                            self.error(DiagCode::E0201, span, format!("`{path}`: {msg}"));
                            DimType::Any
                        }
                    };
                    acc = if path == "max" {
                        let hi = self.push_op(PatchOp::Const(f32::MAX));
                        self.push_op(PatchOp::Clamp {
                            src: acc,
                            min: rhs,
                            max: hi,
                        })
                    } else {
                        let lo = self.push_op(PatchOp::Const(-f32::MAX));
                        self.push_op(PatchOp::Clamp {
                            src: acc,
                            min: lo,
                            max: rhs,
                        })
                    };
                }
                (acc, acc_dim)
            }
            "abs" => {
                let (src, dim) = self.sig_arg(path, sig, &b, 0, c);
                (self.push_op(PatchOp::Abs(src)), dim)
            }
            "recip" => {
                let (src, dim) = self.sig_arg(path, sig, &b, 0, c);
                let out_dim = match dim {
                    DimType::Hz => DimType::Seconds,
                    DimType::Seconds => DimType::Hz,
                    other => other,
                };
                (self.push_op(PatchOp::Recip(src)), out_dim)
            }
            "exp2" => {
                let (src, _) = self.sig_arg(path, sig, &b, 0, c);
                (self.push_op(PatchOp::Exp2(src)), DimType::Signal)
            }
            "log2" => {
                let (src, _) = self.sig_arg(path, sig, &b, 0, c);
                (self.push_op(PatchOp::Log2(src)), DimType::Signal)
            }
            "sqrt" => {
                let (src, _) = self.sig_arg(path, sig, &b, 0, c);
                (self.push_op(PatchOp::Sqrt(src)), DimType::Signal)
            }
            "exp" => {
                let (x, _) = self.sig_arg(path, sig, &b, 0, c);
                let log2_e = self.push_op(PatchOp::Const(std::f32::consts::LOG2_E));
                let scaled = self.push_op(PatchOp::Mul(x, log2_e));
                (self.push_op(PatchOp::Exp2(scaled)), DimType::Signal)
            }
            "ln" | "log" => {
                let (x, _) = self.sig_arg(path, sig, &b, 0, c);
                let l2 = self.push_op(PatchOp::Log2(x));
                let ln_2 = self.push_op(PatchOp::Const(std::f32::consts::LN_2));
                (self.push_op(PatchOp::Mul(l2, ln_2)), DimType::Signal)
            }
            "pow" => {
                let (base, _) = self.sig_arg(path, sig, &b, 0, c);
                let (exp, _) = self.sig_arg(path, sig, &b, 1, c);
                (self.push_op(PatchOp::Pow(base, exp)), DimType::Signal)
            }
            "db_to_lin" | "gain_of" => {
                let (db, _) = self.sig_arg(path, sig, &b, 0, c);
                let scale = self.push_op(PatchOp::Const(std::f32::consts::LOG2_10 / 20.0));
                let prod = self.push_op(PatchOp::Mul(db, scale));
                (self.push_op(PatchOp::Exp2(prod)), DimType::Scalar)
            }
            "lin_to_db" | "db_of" => {
                let (x, _) = self.sig_arg(path, sig, &b, 0, c);
                let l2 = self.push_op(PatchOp::Log2(x));
                let scale = self.push_op(PatchOp::Const(20.0 / std::f32::consts::LOG2_10));
                (self.push_op(PatchOp::Mul(l2, scale)), DimType::Db)
            }
            "midi_to_hz" => {
                let (m, _) = self.sig_arg(path, sig, &b, 0, c);
                let c69 = self.push_op(PatchOp::Const(69.0));
                let diff = self.push_op(PatchOp::Sub(m, c69));
                let inv12 = self.push_op(PatchOp::Const(1.0 / 12.0));
                let oct = self.push_op(PatchOp::Mul(diff, inv12));
                let ratio = self.push_op(PatchOp::Exp2(oct));
                let c440 = self.push_op(PatchOp::Const(440.0));
                (self.push_op(PatchOp::Mul(c440, ratio)), DimType::Hz)
            }
            "hz_to_midi" => {
                let (hz, _) = self.sig_arg(path, sig, &b, 0, c);
                let inv440 = self.push_op(PatchOp::Const(1.0 / 440.0));
                let ratio = self.push_op(PatchOp::Mul(hz, inv440));
                let oct = self.push_op(PatchOp::Log2(ratio));
                let c12 = self.push_op(PatchOp::Const(12.0));
                let semi = self.push_op(PatchOp::Mul(oct, c12));
                let c69 = self.push_op(PatchOp::Const(69.0));
                (self.push_op(PatchOp::Add(c69, semi)), DimType::Scalar)
            }
            "sin" | "cos" => {
                let (x, _) = self.sig_arg(path, sig, &b, 0, c);
                let inv_tau = self.push_op(PatchOp::Const(1.0 / std::f32::consts::TAU));
                let scaled = self.push_op(PatchOp::Mul(x, inv_tau));
                let phase = if path == "cos" {
                    let quarter = self.push_op(PatchOp::Const(0.25));
                    self.push_op(PatchOp::Add(scaled, quarter))
                } else {
                    scaled
                };
                let zero = self.push_op(PatchOp::Const(0.0));
                let duty = self.push_op(PatchOp::Const(0.5));
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform: 0,
                        freq: zero,
                        duty,
                        fm: zero,
                        phase,
                    }),
                    DimType::Signal,
                )
            }
            "lfo.sync" => {
                let (period, _) = self.sig_arg(path, sig, &b, 0, c);
                let waveform = self.choice_arg(path, sig, &b, 1);
                let (phase_off, _) = self.sig_arg(path, sig, &b, 2, c);
                let beats = self.push_op(PatchOp::SongBeats);
                // Patch score-time signals are stored in ticks. Protect an
                // automated period at zero just as the literal range does.
                let min = self.push_op(PatchOp::Const(1.0));
                let max = self.push_op(PatchOp::Const(f32::MAX));
                let ticks = self.push_op(PatchOp::Clamp {
                    src: period,
                    min,
                    max,
                });
                let ppq = self.push_op(PatchOp::Const(muz_types::CANONICAL_PPQ as f32));
                let beats_per_cycle = self.push_op(PatchOp::Div(ticks, ppq));
                let cycles = self.push_op(PatchOp::Div(beats, beats_per_cycle));
                let total_phase = self.push_op(PatchOp::Add(cycles, phase_off));
                let zero = self.push_op(PatchOp::Const(0.0));
                let duty = self.push_op(PatchOp::Const(0.5));
                if waveform == 3 {
                    // Exact stateless bipolar triangle (`0 -> +1 -> 0 -> -1 -> 0`) from phase-shifted saw
                    // so `freq = 0Hz` does not zero out the leaky-integrator bandlimited triangle.
                    let quarter = self.push_op(PatchOp::Const(0.25));
                    let tri_phase = self.push_op(PatchOp::Add(total_phase, quarter));
                    let state_slot = self.alloc_state(1);
                    let saw = self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform: 1,
                        freq: zero,
                        duty,
                        fm: zero,
                        phase: tri_phase,
                    });
                    let abs_saw = self.push_op(PatchOp::Abs(saw));
                    let two = self.push_op(PatchOp::Const(2.0));
                    let two_abs = self.push_op(PatchOp::Mul(two, abs_saw));
                    let one = self.push_op(PatchOp::Const(1.0));
                    (self.push_op(PatchOp::Sub(one, two_abs)), DimType::Signal)
                } else {
                    let state_slot = self.alloc_state(1);
                    (
                        self.push_op(PatchOp::Osc {
                            state_slot,
                            waveform,
                            freq: zero,
                            duty,
                            fm: zero,
                            phase: total_phase,
                        }),
                        DimType::Signal,
                    )
                }
            }
            "osc" => {
                let waveform = self.choice_arg(path, sig, &b, 0);
                let (freq, _) = self.sig_arg(path, sig, &b, 1, c);
                let (duty, _) = self.sig_arg(path, sig, &b, 2, c);
                let (fm, _) = self.sig_arg(path, sig, &b, 3, c);
                let (phase, _) = self.sig_arg(path, sig, &b, 4, c);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform,
                        freq,
                        duty,
                        fm,
                        phase,
                    }),
                    DimType::Signal,
                )
            }
            "osc.sine" | "osc.saw" => {
                let (freq, _) = self.sig_arg(path, sig, &b, 0, c);
                let state_slot = self.alloc_state(1);
                let op = match path {
                    "osc.sine" => PatchOp::OscSine { state_slot, freq },
                    _ => PatchOp::OscSaw { state_slot, freq },
                };
                (self.push_op(op), DimType::Signal)
            }
            "osc.triangle" | "osc.tri" => {
                let (freq, _) = self.sig_arg(path, sig, &b, 0, c);
                let duty = self.push_op(PatchOp::Const(0.5));
                let fm = self.push_op(PatchOp::Const(0.0));
                let phase = self.push_op(PatchOp::Const(0.0));
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform: 3,
                        freq,
                        duty,
                        fm,
                        phase,
                    }),
                    DimType::Signal,
                )
            }
            "osc.square" => {
                let (freq, _) = self.sig_arg(path, sig, &b, 0, c);
                let (duty, _) = self.sig_arg(path, sig, &b, 1, c);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::OscSquare {
                        state_slot,
                        freq,
                        duty,
                    }),
                    DimType::Signal,
                )
            }
            "wavetable" => {
                let frames = Self::table_expr(&b, 0)
                    .map(|e| self.extract_wavetable_frames(e))
                    .unwrap_or_else(|| vec![vec![0.0, 1.0, 0.0, -1.0]]);
                let table_idx = self.wavetables.len() as u16;
                self.wavetables.push(frames);
                let (freq, _) = self.sig_arg(path, sig, &b, 1, c);
                let (position, _) = self.sig_arg(path, sig, &b, 2, c);
                let warp_mode = self.choice_arg(path, sig, &b, 3);
                let (warp, _) = self.sig_arg(path, sig, &b, 4, c);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Wavetable {
                        state_slot,
                        table_idx,
                        freq,
                        position,
                        warp_mode,
                        warp,
                    }),
                    DimType::Signal,
                )
            }
            "shape" => {
                let (src, _) = self.sig_arg(path, sig, &b, 0, c);
                let points = Self::table_expr(&b, 1)
                    .map(|e| self.extract_shape_points(e))
                    .unwrap_or_else(|| vec![[-1.0, -1.0], [1.0, 1.0]]);
                let table_idx = self.shape_tables.len() as u16;
                self.shape_tables.push(points);
                let adaa = match (b.slots[2], b.slots[3]) {
                    (Some(_), Some(q)) => {
                        self.report(
                            PatchErrorKind::DuplicateArgument {
                                op: path.to_owned(),
                                name: "adaa` / `quality".to_owned(),
                            },
                            q.span,
                        );
                        true
                    }
                    (_, Some(_)) => self.choice_arg(path, sig, &b, 3) != 0,
                    _ => self.const_arg(path, sig, &b, 2).0 != 0.0,
                };
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Shape {
                        state_slot,
                        table_idx,
                        src,
                        adaa,
                    }),
                    DimType::Signal,
                )
            }
            "bow_junction" => {
                let (v_h, _) = self.sig_arg(path, sig, &b, 0, c);
                let (v_bow, _) = self.sig_arg(path, sig, &b, 1, c);
                let (force, _) = self.sig_arg(path, sig, &b, 2, c);
                let (v_hr, _) = self.sig_arg(path, sig, &b, 3, c);
                let (z_eff, _) = self.sig_arg(path, sig, &b, 4, c);
                let (mu_s, _) = self.const_arg(path, sig, &b, 5);
                let (mu_d, _) = self.const_arg(path, sig, &b, 6);
                let (v0, _) = self.const_arg(path, sig, &b, 7);
                let (noise, _) = self.const_arg(path, sig, &b, 8);
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::BowJunction {
                        state_slot,
                        v_h,
                        v_bow,
                        force,
                        v_hr,
                        z_eff,
                        mu_s: mu_s as f32,
                        mu_d: mu_d as f32,
                        v0: v0 as f32,
                        noise: noise as f32,
                    }),
                    DimType::Signal,
                )
            }
            "resonator" => {
                let (input, _) = self.sig_arg(path, sig, &b, 0, c);
                let (freq_hz, _) = self.sig_arg(path, sig, &b, 1, c);
                let (decay_s, _) = self.sig_arg(path, sig, &b, 2, c);
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Resonator {
                        state_slot,
                        input,
                        freq_hz,
                        decay_s,
                    }),
                    DimType::Signal,
                )
            }
            "delay.read" => {
                let (delay_s, _) = self.sig_arg(path, sig, &b, 0, c);
                let (max_s, max_dim) = self.const_arg(path, sig, &b, 1);
                let max_span = b.slots[1].map_or(span, |a| a.value.span);
                if max_dim != DimType::Any && max_s <= 0.0 {
                    self.report(
                        PatchErrorKind::ConstDomain {
                            op: path.to_owned(),
                            detail: format!("`max_s` must be positive, found {max_s}"),
                        },
                        max_span,
                    );
                } else if max_s > MAX_DELAY_READ_S {
                    self.report(
                        PatchErrorKind::ConstDomain {
                            op: path.to_owned(),
                            detail: format!(
                                "`max_s` must be at most {MAX_DELAY_READ_S} s, found {max_s} s"
                            ),
                        },
                        max_span,
                    );
                }
                let interp = self.choice_arg(path, sig, &b, 2);
                let delay_slot = self.alloc_delay();
                (
                    self.push_op(PatchOp::DelayRead {
                        delay_slot,
                        delay_s,
                        max_s: max_s as f32,
                        interp,
                    }),
                    DimType::Signal,
                )
            }
            "delay.write" => {
                let target = b.slots[0].and_then(|a| self.resolve_delay_target(&a.value));
                let (input, _) = self.sig_arg(path, sig, &b, 1, c);
                let (feedback, _) = self.sig_arg(path, sig, &b, 2, c);
                let (damping, _) = self.sig_arg(path, sig, &b, 3, c);
                let Some((delay_slot, read_op_idx)) = target else {
                    // Unresolved target: already reported; emit no write and no feedback edge.
                    return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
                };
                let write_idx = self.push_op(PatchOp::DelayWrite {
                    delay_slot,
                    input,
                    feedback,
                    damping,
                });
                self.delay_writes.entry(delay_slot).or_default().push(span);
                self.feedback_edges.push((write_idx, read_op_idx));
                (write_idx, DimType::Signal)
            }
            "noise.white" => {
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::NoiseWhite { state_slot }),
                    DimType::Signal,
                )
            }
            "filter.svf_lp" | "filter.svf_hp" | "filter.svf_bp" | "filter.notch" => {
                let (input, _) = self.sig_arg(path, sig, &b, 0, c);
                let (cutoff_hz, _) = self.sig_arg(path, sig, &b, 1, c);
                let (q, _) = self.sig_arg(path, sig, &b, 2, c);
                let state_slot = self.alloc_state(2);
                let op = match path {
                    "filter.svf_lp" => PatchOp::FilterSvfLp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    "filter.svf_hp" => PatchOp::FilterSvfHp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    "filter.svf_bp" => PatchOp::FilterSvfBp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    _ => PatchOp::FilterNotch {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                };
                (self.push_op(op), DimType::Signal)
            }
            "filter.one_pole_lp" => {
                let (input, _) = self.sig_arg(path, sig, &b, 0, c);
                let (cutoff_hz, _) = self.sig_arg(path, sig, &b, 1, c);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::OnePoleLp {
                        state_slot,
                        input,
                        cutoff_hz,
                    }),
                    DimType::Signal,
                )
            }
            "filter.one_pole_hp" => {
                let (input, _) = self.sig_arg(path, sig, &b, 0, c);
                let (cutoff_hz, _) = self.sig_arg(path, sig, &b, 1, c);
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::OnePoleHp {
                        state_slot,
                        input,
                        cutoff_hz,
                    }),
                    DimType::Signal,
                )
            }
            "filter.allpass1" => {
                let (input, _) = self.sig_arg(path, sig, &b, 0, c);
                let (freq_hz, _) = self.sig_arg(path, sig, &b, 1, c);
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Allpass1 {
                        state_slot,
                        input,
                        freq_hz,
                    }),
                    DimType::Signal,
                )
            }
            "env.adsr" => {
                let (attack_s, _) = self.const_arg(path, sig, &b, 0);
                let (decay_s, _) = self.const_arg(path, sig, &b, 1);
                let (sustain, _) = self.const_arg(path, sig, &b, 2);
                let (release_s, _) = self.const_arg(path, sig, &b, 3);
                let (one_shot, _) = self.const_arg(path, sig, &b, 4);
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::EnvAdsr {
                        state_slot,
                        attack_s: attack_s as f32,
                        decay_s: decay_s as f32,
                        sustain: sustain as f32,
                        release_s: release_s as f32,
                        one_shot: one_shot != 0.0,
                    }),
                    DimType::Signal,
                )
            }
            "env.mseg" => {
                let attack = Self::table_expr(&b, 0)
                    .map(|e| self.extract_mseg_segments("attack", e))
                    .unwrap_or_default();
                let release = Self::table_expr(&b, 1)
                    .map(|e| self.extract_mseg_segments("release", e))
                    .unwrap_or_default();
                let (sustain, _) = self.const_arg(path, sig, &b, 2);
                let (one_shot, _) = self.const_arg(path, sig, &b, 3);
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::Mseg {
                        state_slot,
                        attack,
                        release,
                        sustain: sustain as f32,
                        one_shot: one_shot != 0.0,
                    }),
                    DimType::Signal,
                )
            }
            "slew" => {
                let (input, _) = self.sig_arg(path, sig, &b, 0, c);
                let (rise_s, _) = self.sig_arg(path, sig, &b, 1, c);
                let (fall_s, _) = self.sig_arg(path, sig, &b, 2, c);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Slew {
                        state_slot,
                        input,
                        rise_s,
                        fall_s,
                    }),
                    DimType::Signal,
                )
            }
            "hold" => {
                let (input, _) = self.sig_arg(path, sig, &b, 0, c);
                let (rate_hz, _) = self.sig_arg(path, sig, &b, 1, c);
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Hold {
                        state_slot,
                        input,
                        rate_hz,
                    }),
                    DimType::Signal,
                )
            }
            "zone_reader" => {
                let zones = Self::table_expr(&b, 0)
                    .map_or_else(Vec::new, |ze| self.extract_sample_zones(ze));
                let zone_count = zones.len() as u32;
                // Readers of equal lists read one copy.
                let stored = &mut self.sample_zones;
                let copy = stored.windows(zones.len().max(1)).position(|w| w == zones);
                let first_zone = copy.unwrap_or(stored.len()) as u32;
                if copy.is_none() {
                    stored.extend(zones);
                }
                let ch = self.const_int_arg(path, sig, &b, 1, 0.0, 2.0);
                let (speed, _) = self.sig_arg(path, sig, &b, 2, c);
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::ZoneReader {
                        state_slot,
                        first_zone,
                        zone_count,
                        channel: ch as u8,
                        speed,
                    }),
                    DimType::Signal,
                )
            }
            "waveguide.string" => {
                let (excite, _) = self.sig_arg(path, sig, &b, 0, c);
                let (freq_hz, _) = self.sig_arg(path, sig, &b, 1, c);
                let (feedback, _) = self.sig_arg(path, sig, &b, 2, c);
                let (damping, _) = self.sig_arg(path, sig, &b, 3, c);
                let delay_slot = self.alloc_delay();
                (
                    self.push_op(PatchOp::WaveguideString {
                        delay_slot,
                        excite,
                        freq_hz,
                        feedback,
                        damping,
                    }),
                    DimType::Signal,
                )
            }
            other => unreachable!("op_signature lists `{other}` without a lowering"),
        }
    }

    /// Resolves a `delay.write` target to (delay slot, read op), reporting failures.
    fn resolve_delay_target(&mut self, expr: &Expr) -> Option<(u16, u16)> {
        if let ExprKind::Ident(name) = &expr.kind {
            if let Some(&(slot, read, _)) = self.node_delay_refs.get(name) {
                return Some((slot, read));
            }
            if !self.is_bound(name) && !self.global_consts.contains_key(name) {
                self.report(
                    PatchErrorKind::UndefinedIdent { name: name.clone() },
                    expr.span,
                );
                return None;
            }
            self.report(
                PatchErrorKind::DelayTarget {
                    found: format!("`{name}`"),
                },
                expr.span,
            );
            return None;
        }
        self.report(
            PatchErrorKind::DelayTarget {
                found: "expression".to_owned(),
            },
            expr.span,
        );
        None
    }

    fn eval_string_arg(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::StringLit(s) => Some(s.clone()),
            ExprKind::Ident(s) => Some(s.clone()),
            _ => None,
        }
    }

    fn resolve_local_table_expr(&self, expr: &Expr) -> Expr {
        let mut cur = expr.clone();
        for _ in 0..8 {
            if let ExprKind::Ident(name) = &cur.kind
                && let Some(next) = self.local_table_exprs.get(name)
            {
                cur = next.clone();
                continue;
            }
            break;
        }
        cur
    }

    /// Resolves a table argument of `op` (already following patch-local table `let`s) to
    /// the list literal to read. Returns `None` when there is nothing to read here: an
    /// error was reported, or (in the first pass, `extern_data.complete == false`) the
    /// table is a module table, an imported name or a computed table that this compile
    /// cannot see. `module_tables` false makes those an error in every pass. `form`
    /// describes the valid table form, for errors.
    fn table_list(
        &mut self,
        op: &str,
        arg: &str,
        resolved: &Expr,
        module_tables: bool,
        form: &str,
    ) -> Option<Vec<Expr>> {
        let complete = self.extern_data.complete;
        let expected = if module_tables {
            "a table (a list literal, a table `let`, or a module table)"
        } else {
            "a list literal or a local table `let`"
        };
        let found = match &resolved.kind {
            ExprKind::List(items) => return Some(items.clone()),
            ExprKind::Ident(name) => {
                if self.env.contains_key(name) {
                    format!("signal `{name}`")
                } else if self.asset_names.contains(name) {
                    format!("asset `{name}`")
                } else {
                    match self.global_consts.get(name) {
                        Some(_) if !module_tables => format!("module binding `{name}`"),
                        // A module table the caller could not read as this kind of table.
                        Some(&(_, DimType::List | DimType::Any)) if complete => {
                            let detail = format!("module table `{name}` is not {form}");
                            self.table_entry_error(op, arg, &detail, resolved.span);
                            return None;
                        }
                        // A module list, or a binding whose type this compile does not know.
                        Some(&(_, DimType::List | DimType::Any)) => return None,
                        Some(&(_, d)) => format!("`{name}` of type `{d}`"),
                        None => {
                            self.report(
                                PatchErrorKind::UndefinedIdent { name: name.clone() },
                                resolved.span,
                            );
                            return None;
                        }
                    }
                }
            }
            ExprKind::Field { .. } if module_tables => {
                // `alias.table` / `alias.record.table`: the caller's extern data supplies it.
                if !complete {
                    return None;
                }
                let name = expr_dotted_name(resolved).unwrap_or_default();
                match self.global_consts.get(&name) {
                    Some(&(_, DimType::List | DimType::Any)) => {
                        let detail = format!("module table `{name}` is not {form}");
                        self.table_entry_error(op, arg, &detail, resolved.span);
                        return None;
                    }
                    Some(&(_, d)) => format!("`{name}` of type `{d}`"),
                    None => {
                        self.report(PatchErrorKind::UndefinedIdent { name }, resolved.span);
                        return None;
                    }
                }
            }
            // A computed table is resolved by `computed_table` before this point.
            ExprKind::Call { .. } if module_tables => return None,
            ExprKind::Field { .. } => "a module table".to_owned(),
            ExprKind::Call { .. } => "a computed table".to_owned(),
            other => expr_kind_label(other).to_owned(),
        };
        self.report(
            PatchErrorKind::InvalidTable {
                op: op.to_owned(),
                arg: arg.to_owned(),
                detail: format!("expected {expected}, found {found}"),
            },
            resolved.span,
        );
        None
    }

    /// The caller-evaluated value of the computed table `call` (see [`computed_tables`]).
    /// The parameters it reads become compile-time parameters. `None` when it reads a
    /// signal (E0248), or in the first pass, where computed tables are not evaluated.
    fn computed_table(&mut self, op: &str, arg: &str, call: &Expr) -> Option<PatchTableValue> {
        let key = (call.span.start, call.span.end);
        let (params, signals) = self.computed_info.get(&key).cloned().unwrap_or_default();
        self.compile_time_params.extend(params);
        if !signals.is_empty() {
            // Each read is reported once, also when several tables read it.
            for (name, span) in signals {
                if self.computed_reported.insert((span.start, span.end)) {
                    self.report(PatchErrorKind::TableReadsSignal { name }, span);
                }
            }
            return None;
        }
        if let Some(v) = self.extern_data.computed_tables.get(&key) {
            return Some(v.clone());
        }
        if self.extern_data.complete {
            self.table_entry_error(op, arg, "computed table could not be evaluated", call.span);
        }
        None
    }

    fn table_entry_error(&mut self, op: &str, arg: &str, detail: &str, span: ByteSpan) {
        self.report(
            PatchErrorKind::InvalidTable {
                op: op.to_owned(),
                arg: arg.to_owned(),
                detail: detail.to_owned(),
            },
            span,
        );
    }

    fn extract_shape_points(&mut self, expr: &Expr) -> Vec<[f32; 2]> {
        let default = vec![[-1.0, -1.0], [1.0, 1.0]];
        let resolved = self.resolve_local_table_expr(expr);
        const FORM: &str = "a list of at least 2 `[x, y]` points";
        if let Some(name) = expr_dotted_name(&resolved)
            && let Some(tbl) = self.extern_data.shape_tables.get(&name)
        {
            return tbl.clone();
        }
        if matches!(resolved.kind, ExprKind::Call { .. }) {
            let value = self.computed_table("shape", "points", &resolved);
            return match value.map(|v| v.shape) {
                Some(Some(points)) => points,
                Some(None) => {
                    let detail = format!("the computed table is not {FORM}");
                    self.table_entry_error("shape", "points", &detail, resolved.span);
                    default
                }
                None => default,
            };
        }
        let Some(items) = self.table_list("shape", "points", &resolved, true, FORM) else {
            return default;
        };
        let mut pts = Vec::with_capacity(items.len());
        for it in &items {
            match &it.kind {
                ExprKind::List(pair) if pair.len() == 2 => {
                    let x = self.const_value(&pair[0]).0 as f32;
                    let y = self.const_value(&pair[1]).0 as f32;
                    pts.push([x, y]);
                }
                _ => self.table_entry_error(
                    "shape",
                    "points",
                    "each point must be an `[x, y]` pair",
                    it.span,
                ),
            }
        }
        if items.len() < 2 {
            let detail = format!("a shape needs at least 2 points, found {}", items.len());
            self.table_entry_error("shape", "points", &detail, resolved.span);
        }
        if pts.len() == items.len() && pts.len() >= 2 {
            pts
        } else {
            default
        }
    }

    fn extract_wavetable_frames(&mut self, expr: &Expr) -> Vec<Vec<f32>> {
        let default = vec![vec![0.0, 1.0, 0.0, -1.0]];
        let resolved = self.resolve_local_table_expr(expr);
        const FORM: &str = "a non-empty list of non-empty frames";
        if let Some(name) = expr_dotted_name(&resolved)
            && let Some(tbl) = self.extern_data.wavetables.get(&name)
        {
            return tbl.clone();
        }
        if matches!(resolved.kind, ExprKind::Call { .. }) {
            let value = self.computed_table("wavetable", "frames", &resolved);
            return match value.map(|v| v.frames) {
                Some(Some(frames)) => frames,
                Some(None) => {
                    let detail = format!("the computed table is not {FORM}");
                    self.table_entry_error("wavetable", "frames", &detail, resolved.span);
                    default
                }
                None => default,
            };
        }
        let Some(frames) = self.table_list("wavetable", "frames", &resolved, true, FORM) else {
            return default;
        };
        let mut out = Vec::with_capacity(frames.len());
        for fr in &frames {
            match &fr.kind {
                ExprKind::List(samples) if !samples.is_empty() => {
                    let s: Vec<f32> = samples
                        .iter()
                        .map(|v| self.const_value(v).0 as f32)
                        .collect();
                    out.push(s);
                }
                _ => self.table_entry_error(
                    "wavetable",
                    "frames",
                    "each frame must be a non-empty list of samples",
                    fr.span,
                ),
            }
        }
        if frames.is_empty() {
            self.table_entry_error(
                "wavetable",
                "frames",
                "the frame list is empty",
                resolved.span,
            );
        }
        if !out.is_empty() && out.len() == frames.len() {
            out
        } else {
            default
        }
    }

    fn extract_mseg_segments(&mut self, arg: &str, expr: &Expr) -> Vec<(f32, f32, f32)> {
        const SEGMENT: &str = "each segment must be `[time, level]` or `[time, level, curve]`";
        let resolved = self.resolve_local_table_expr(expr);
        // Segments are never supplied as extern data, so they must be visible here.
        let Some(items) = self.table_list("env.mseg", arg, &resolved, false, "a segment list")
        else {
            return Vec::new();
        };
        let mut segs = Vec::new();
        for it in &items {
            let tup = match &it.kind {
                ExprKind::List(tup) if (2..=3).contains(&tup.len()) => tup,
                _ => {
                    self.table_entry_error("env.mseg", arg, SEGMENT, it.span);
                    continue;
                }
            };
            let time_s = self.const_value(&tup[0]).0 as f32;
            let level = self.const_value(&tup[1]).0 as f32;
            let curve = tup
                .get(2)
                .map(|c| {
                    if let Some(s) = self.eval_string_arg(c) {
                        match s.to_ascii_lowercase().as_str() {
                            "linear" | "lin" => 0.0,
                            "smooth" => 1.0,
                            "exp" | "exponential" => 2.0,
                            _ => {
                                self.report(
                                    PatchErrorKind::InvalidChoice {
                                        op: "env.mseg".to_owned(),
                                        arg: "curve".to_owned(),
                                        found: format!("\"{s}\""),
                                        expected: ["\"linear\"", "\"smooth\"", "\"exp\""]
                                            .iter()
                                            .map(|s| (*s).to_owned())
                                            .collect(),
                                    },
                                    c.span,
                                );
                                0.0
                            }
                        }
                    } else {
                        self.const_value(c).0 as f32
                    }
                })
                .unwrap_or(0.0);
            segs.push((time_s, level, curve));
        }
        segs
    }

    fn extract_sample_zones(&mut self, expr: &Expr) -> Vec<SampleZoneSpec> {
        const ZONE: &str = "zone_reader zone";
        const KEYS: &[&str] = &[
            "path",
            "gain_db",
            "gain",
            "root_midi",
            "root",
            "lokey",
            "hikey",
            "lovel",
            "hivel",
            "offset_s",
            "offset_seconds",
            "offset",
            "end_s",
            "end_seconds",
            "end",
            "one_shot",
            "reverse",
            "choke_group",
            "stretch",
            "warp",
            "song_seconds",
        ];
        let resolved = self.resolve_local_table_expr(expr);
        const FORM: &str = "a non-empty list of zone records with a `path`";
        if let Some(name) = expr_dotted_name(&resolved)
            && let Some(zones) = self.extern_data.sample_zones.get(&name)
        {
            let zones = zones.clone();
            self.check_zone_ranges(&zones, true, resolved.span);
            return zones;
        }
        if matches!(resolved.kind, ExprKind::Call { .. }) {
            let value = self.computed_table("zone_reader", "zones", &resolved);
            return match value.map(|v| v.zones) {
                Some(Some(zones)) => {
                    self.check_zone_ranges(&zones, true, resolved.span);
                    zones
                }
                Some(None) => {
                    let detail = format!("the computed table is not {FORM}");
                    self.table_entry_error("zone_reader", "zones", &detail, resolved.span);
                    Vec::new()
                }
                None => Vec::new(),
            };
        }
        let Some(items) = self.table_list("zone_reader", "zones", &resolved, true, FORM) else {
            return Vec::new();
        };
        if items.is_empty() {
            self.table_entry_error(
                "zone_reader",
                "zones",
                "the zone list is empty",
                resolved.span,
            );
        }
        let mut out = Vec::new();
        for it in &items {
            let ExprKind::Record(entries) = &it.kind else {
                self.table_entry_error(
                    "zone_reader",
                    "zones",
                    "each zone must be a record `{ path: \"...\", ... }`",
                    it.span,
                );
                continue;
            };
            let mut z = SampleZoneSpec::default();
            let mut has_path = false;
            for entry in entries {
                let (key, value, entry_span) = match entry {
                    RecordEntry::Field { key, value, span } => (key, value, *span),
                    RecordEntry::Spread { span, .. } => {
                        self.report(
                            PatchErrorKind::Unsupported {
                                what: "a spread `...` in a zone record".to_owned(),
                            },
                            *span,
                        );
                        continue;
                    }
                };
                match key.as_str() {
                    "path" => {
                        has_path = true;
                        match &value.kind {
                            ExprKind::StringLit(s) if !s.is_empty() => z.path = s.clone(),
                            _ => self.table_entry_error(
                                "zone_reader",
                                "zones",
                                "zone `path` must be a non-empty string",
                                value.span,
                            ),
                        }
                    }
                    "gain_db" | "gain" => {
                        z.gain_db = self.const_value(value).0 as f32;
                    }
                    "root_midi" | "root" => {
                        z.root_midi = self.const_value(value).0;
                    }
                    "lokey" => {
                        z.lokey = self.const_value(value).0.clamp(0.0, 127.0) as u8;
                    }
                    "hikey" => {
                        z.hikey = self.const_value(value).0.clamp(0.0, 127.0) as u8;
                    }
                    "lovel" => {
                        z.lovel = self.const_value(value).0.clamp(0.0, 127.0) as u8;
                    }
                    "hivel" => {
                        z.hivel = self.const_value(value).0.clamp(0.0, 127.0) as u8;
                    }
                    "offset_s" | "offset_seconds" | "offset" => {
                        z.offset_s = self.const_value(value).0;
                    }
                    "end_s" | "end_seconds" | "end" => {
                        z.end_s = Some(self.const_value(value).0);
                    }
                    "one_shot" => {
                        z.one_shot = self.const_value(value).0 != 0.0;
                    }
                    "reverse" => {
                        z.reverse = self.const_value(value).0 != 0.0;
                    }
                    "choke_group" => {
                        z.choke_group = Some(self.const_value(value).0.clamp(0.0, 16.0) as u8);
                    }
                    "stretch" => {
                        z.stretch = self.const_value(value).0.max(0.01);
                    }
                    "warp" => {
                        let word = self.eval_string_arg(value).unwrap_or_default();
                        z.warp = match word.to_ascii_lowercase().as_str() {
                            "none" => WarpMode::None,
                            "beats" | "wsola" | "beats_wsola" => WarpMode::BeatsWsola,
                            "spectral" => WarpMode::Spectral,
                            _ => {
                                self.report(
                                    PatchErrorKind::InvalidChoice {
                                        op: ZONE.to_owned(),
                                        arg: "warp".to_owned(),
                                        found: format!("\"{word}\""),
                                        expected: ["\"none\"", "\"beats\"", "\"spectral\""]
                                            .iter()
                                            .map(|s| (*s).to_owned())
                                            .collect(),
                                    },
                                    value.span,
                                );
                                WarpMode::None
                            }
                        };
                    }
                    "song_seconds" => {
                        z.song_seconds = Some(self.const_value(value).0);
                    }
                    other => self.report(
                        PatchErrorKind::UnknownArgument {
                            op: ZONE.to_owned(),
                            name: other.to_owned(),
                            candidates: nearest_names(other, KEYS.iter().copied()),
                        },
                        entry_span,
                    ),
                }
            }
            if !has_path {
                self.report(
                    PatchErrorKind::MissingArgument {
                        op: ZONE.to_owned(),
                        name: "path".to_owned(),
                    },
                    it.span,
                );
            }
            if !z.path.is_empty() {
                self.check_zone_ranges(std::slice::from_ref(&z), false, it.span);
                out.push(z);
            }
        }
        out
    }

    /// A zone whose `end_s` is not after its `offset_s` selects no samples (E0247).
    /// `indexed` names the zone's index in a table that `span` locates as a whole.
    fn check_zone_ranges(&mut self, zones: &[SampleZoneSpec], indexed: bool, span: ByteSpan) {
        for (i, z) in zones.iter().enumerate() {
            if let Some(end) = z.end_s
                && end <= z.offset_s
            {
                let which = if indexed {
                    format!("zone {i}")
                } else {
                    "the zone".to_owned()
                };
                let detail = format!(
                    "{which} is empty: `end_s` {end} s is not after `offset_s` {} s",
                    z.offset_s
                );
                self.table_entry_error("zone_reader", "zones", &detail, span);
            }
        }
    }
}

/// Dimension of `&&`/`||`: both operands must be `Bool`.
fn bool_op_dim(op: BinaryOp, l: DimType, r: DimType) -> Result<DimType, String> {
    let ok = |d: DimType| matches!(d, DimType::Bool | DimType::Any);
    if ok(l) && ok(r) {
        Ok(DimType::Bool)
    } else {
        Err(format!(
            "{} expects `Bool` operands, found `{l}` and `{r}`",
            binary_op_label(op)
        ))
    }
}

fn is_stateful_op(path: &str) -> bool {
    is_strict_stateful_op(path) || is_env_op(path) || path == "delay.write"
}

pub fn expr_dotted_name(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Ident(s) => Some(s.clone()),
        ExprKind::Field { base, field } => {
            let mut prefix = expr_dotted_name(base)?;
            prefix.push('.');
            prefix.push_str(&field.name);
            Some(prefix)
        }
        _ => None,
    }
}

fn is_strict_stateful_op(path: &str) -> bool {
    path == "osc"
        || path.starts_with("osc.")
        || path.starts_with("noise.")
        || path.starts_with("filter.")
        || path.starts_with("waveguide.")
        || path == "delay.read"
        || matches!(
            path,
            "wavetable" | "shape" | "bow_junction" | "resonator" | "slew" | "hold" | "zone_reader"
        )
}

fn is_env_op(path: &str) -> bool {
    path.starts_with("env.")
}

fn is_table_arg(path: &str, pos_idx: Option<usize>, arg_name: Option<&str>) -> bool {
    match path {
        "shape" => arg_name == Some("points") || (arg_name.is_none() && pos_idx == Some(1)),
        "wavetable" => arg_name == Some("frames") || (arg_name.is_none() && pos_idx == Some(0)),
        "zone_reader" => arg_name == Some("zones") || (arg_name.is_none() && pos_idx == Some(0)),
        "env.mseg" => {
            matches!(arg_name, Some("attack" | "release"))
                || (arg_name.is_none() && matches!(pos_idx, Some(0 | 1)))
        }
        _ => false,
    }
}

fn collect_stmt_ident_uses(
    stmt: &Stmt,
    table_uses: &mut BTreeSet<String>,
    signal_uses: &mut BTreeSet<String>,
) {
    match stmt {
        Stmt::Let(ld) => collect_expr_ident_uses(&ld.value, table_uses, signal_uses),
        Stmt::Node(ns) => collect_expr_ident_uses(&ns.value, table_uses, signal_uses),
        Stmt::Out(e, _) | Stmt::Return(Some(e), _) | Stmt::Expr(e) => {
            collect_expr_ident_uses(e, table_uses, signal_uses);
        }
        Stmt::Return(None, _) => {}
    }
}

fn collect_expr_ident_uses(
    expr: &Expr,
    table_uses: &mut BTreeSet<String>,
    signal_uses: &mut BTreeSet<String>,
) {
    match &expr.kind {
        ExprKind::Ident(id) => {
            signal_uses.insert(id.clone());
        }
        ExprKind::Field { base, .. } => {
            collect_expr_ident_uses(base, table_uses, signal_uses);
        }
        ExprKind::Index { base, index } => {
            collect_expr_ident_uses(base, table_uses, signal_uses);
            collect_expr_ident_uses(index, table_uses, signal_uses);
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::Spread(inner)
        | ExprKind::PrefixCmp { rhs: inner, .. } => {
            collect_expr_ident_uses(inner, table_uses, signal_uses);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_expr_ident_uses(lhs, table_uses, signal_uses);
            collect_expr_ident_uses(rhs, table_uses, signal_uses);
        }
        ExprKind::Call { callee, args } => {
            let path = expr_dotted_name(callee).unwrap_or_default();
            let mut pos_idx = 0usize;
            for arg in args {
                let this_pos = if arg.name.is_none() {
                    let p = pos_idx;
                    pos_idx += 1;
                    Some(p)
                } else {
                    None
                };
                let arg_name = arg.name.as_ref().map(|n| n.name.as_str());
                if is_table_arg(&path, this_pos, arg_name) {
                    match &arg.value.kind {
                        ExprKind::Ident(id) => {
                            table_uses.insert(id.clone());
                        }
                        ExprKind::Call { .. } => computed_table_uses(&arg.value, table_uses),
                        _ => {}
                    }
                    continue;
                }
                collect_expr_ident_uses(&arg.value, table_uses, signal_uses);
            }
        }
        ExprKind::List(items) => {
            for item in items {
                collect_expr_ident_uses(item, table_uses, signal_uses);
            }
        }
        ExprKind::Record(entries) => {
            for entry in entries {
                match entry {
                    RecordEntry::Field { value, .. } => {
                        collect_expr_ident_uses(value, table_uses, signal_uses);
                    }
                    RecordEntry::Spread { expr: e, .. } => {
                        collect_expr_ident_uses(e, table_uses, signal_uses);
                    }
                }
            }
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_expr_ident_uses(cond, table_uses, signal_uses);
            collect_expr_ident_uses(then_branch, table_uses, signal_uses);
            if let Some(eb) = else_branch {
                collect_expr_ident_uses(eb, table_uses, signal_uses);
            }
        }
        ExprKind::Block { stmts, tail } => {
            for s in stmts {
                collect_stmt_ident_uses(s, table_uses, signal_uses);
            }
            if let Some(t) = tail {
                collect_expr_ident_uses(t, table_uses, signal_uses);
            }
        }
        ExprKind::Lambda { body, .. } => {
            collect_expr_ident_uses(body, table_uses, signal_uses);
        }
        ExprKind::Number { .. }
        | ExprKind::Bool(_)
        | ExprKind::StringLit(_)
        | ExprKind::PitchLit { .. }
        | ExprKind::Score(_)
        | ExprKind::Drums(_) => {}
    }
}

fn expr_contains_stateful_op(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Call { callee, args } => {
            let path = expr_dotted_name(callee).unwrap_or_default();
            if is_strict_stateful_op(&path) || is_env_op(&path) || path == "delay.write" {
                return true;
            }
            args.iter().any(|a| expr_contains_stateful_op(&a.value))
        }
        ExprKind::Field { base, .. } => expr_contains_stateful_op(base),
        ExprKind::Index { base, index } => {
            expr_contains_stateful_op(base) || expr_contains_stateful_op(index)
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::Spread(inner)
        | ExprKind::PrefixCmp { rhs: inner, .. } => expr_contains_stateful_op(inner),
        ExprKind::Binary { lhs, rhs, .. } => {
            expr_contains_stateful_op(lhs) || expr_contains_stateful_op(rhs)
        }
        ExprKind::List(items) => items.iter().any(expr_contains_stateful_op),
        ExprKind::Record(entries) => entries.iter().any(|e| match e {
            RecordEntry::Field { value, .. } => expr_contains_stateful_op(value),
            RecordEntry::Spread { expr: s, .. } => expr_contains_stateful_op(s),
        }),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            expr_contains_stateful_op(cond)
                || expr_contains_stateful_op(then_branch)
                || else_branch
                    .as_deref()
                    .is_some_and(expr_contains_stateful_op)
        }
        ExprKind::Block { stmts, tail } => {
            stmts.iter().any(|s| match s {
                Stmt::Let(ld) => expr_contains_stateful_op(&ld.value),
                Stmt::Node(ns) => expr_contains_stateful_op(&ns.value),
                Stmt::Out(e, _) | Stmt::Return(Some(e), _) | Stmt::Expr(e) => {
                    expr_contains_stateful_op(e)
                }
                Stmt::Return(None, _) => false,
            }) || tail.as_deref().is_some_and(expr_contains_stateful_op)
        }
        ExprKind::Lambda { body, .. } => expr_contains_stateful_op(body),
        ExprKind::Number { .. }
        | ExprKind::Bool(_)
        | ExprKind::StringLit(_)
        | ExprKind::PitchLit { .. }
        | ExprKind::Ident(_)
        | ExprKind::Score(_)
        | ExprKind::Drums(_) => false,
    }
}

/// The names a computed table `call` reads count as table uses: they are evaluated with
/// the table when the patch is compiled (another table, or a constant).
fn computed_table_uses(call: &Expr, table_uses: &mut BTreeSet<String>) {
    if let ExprKind::Call { args, .. } = &call.kind {
        for a in args {
            walk_free_idents(&a.value, &mut Vec::new(), &mut |name, _| {
                table_uses.insert(name.to_owned());
            });
        }
    }
}

/// Identifies `let` statements inside a `patch` whose bindings are used exclusively
/// in compile-time table positions (`shape(..., points)`, `wavetable(frames, ...)`,
/// `zone_reader(zones, ...)`, `env.mseg(attack, release, ...)`).
fn collect_table_only_let_indices(stmts: &[Stmt], out_expr: Option<&Expr>) -> BTreeSet<usize> {
    let mut table_uses = BTreeSet::new();
    let mut signal_uses = BTreeSet::new();
    let mut table_let_indices = BTreeSet::new();

    if let Some(e) = out_expr {
        collect_expr_ident_uses(e, &mut table_uses, &mut signal_uses);
    }

    for (idx, stmt) in stmts.iter().enumerate().rev() {
        match stmt {
            Stmt::Let(ld) => {
                let name = &ld.name.name;
                let is_table_only = table_uses.contains(name) && !signal_uses.contains(name);
                table_uses.remove(name);
                signal_uses.remove(name);
                if is_table_only && !expr_contains_stateful_op(&ld.value) {
                    table_let_indices.insert(idx);
                    match &ld.value.kind {
                        ExprKind::Ident(rhs_id) => {
                            table_uses.insert(rhs_id.clone());
                        }
                        ExprKind::Call { .. } => computed_table_uses(&ld.value, &mut table_uses),
                        _ => {}
                    }
                } else {
                    collect_expr_ident_uses(&ld.value, &mut table_uses, &mut signal_uses);
                }
            }
            Stmt::Node(ns) => {
                table_uses.remove(&ns.name.name);
                signal_uses.remove(&ns.name.name);
                collect_expr_ident_uses(&ns.value, &mut table_uses, &mut signal_uses);
            }
            Stmt::Out(e, _) | Stmt::Return(Some(e), _) | Stmt::Expr(e) => {
                collect_expr_ident_uses(e, &mut table_uses, &mut signal_uses);
            }
            Stmt::Return(None, _) => {}
        }
    }

    table_let_indices
}

/// Patch-local table `let`s (bindings used only in table positions), in source order.
pub fn table_lets(patch: &PatchDecl) -> Vec<&LetDecl> {
    let indices = collect_table_only_let_indices(&patch.stmts, patch.out_expr.as_ref());
    patch
        .stmts
        .iter()
        .enumerate()
        .filter_map(|(i, s)| match s {
            Stmt::Let(ld) if indices.contains(&i) => Some(ld),
            _ => None,
        })
        .collect()
}

/// The computed tables of `patch`, in source order: each patch-local table `let` whose
/// value is a call, then each call written directly as the table argument of `shape`,
/// `wavetable` or `zone_reader`. The caller evaluates them for one instance (with the
/// instance's parameter values and the earlier table `let`s in scope) and supplies the
/// results in [`PatchExternData::computed_tables`].
pub fn computed_tables(patch: &PatchDecl) -> Vec<ComputedTable<'_>> {
    let indices = collect_table_only_let_indices(&patch.stmts, patch.out_expr.as_ref());
    let mut scope = TableScope {
        params: patch.params.iter().map(|p| p.name.name.as_str()).collect(),
        // A `node` may be read before its statement (feedback), so all are known first.
        signals: patch
            .stmts
            .iter()
            .filter_map(|s| match s {
                Stmt::Node(ns) => Some(ns.name.name.as_str()),
                _ => None,
            })
            .chain(map_locals(patch))
            .collect(),
        reads: BTreeMap::new(),
    };
    let mut out = Vec::new();
    for (i, stmt) in patch.stmts.iter().enumerate() {
        let Stmt::Let(ld) = stmt else { continue };
        let name = ld.name.name.as_str();
        let ct = scope.describe(&ld.value, Some(name));
        if indices.contains(&i) {
            scope.reads.insert(
                name,
                Reads {
                    table: true,
                    params: ct.params.clone(),
                    constants: ct.constants.clone(),
                    signals: ct.signals.clone(),
                },
            );
            if matches!(ld.value.kind, ExprKind::Call { .. }) {
                out.push(ct);
            }
        } else if ct.signals.is_empty() && ct.tables.is_empty() {
            // A `let` of parameters, module names and earlier constants, such as
            // `let k = amt * 2`: a computed table may read it.
            let mut constants = ct.constants;
            constants.push(name.to_owned());
            scope.reads.insert(
                name,
                Reads {
                    table: false,
                    params: ct.params,
                    constants,
                    signals: Vec::new(),
                },
            );
        } else {
            scope.signals.insert(name);
        }
    }
    let mut inline = Vec::new();
    for stmt in &patch.stmts {
        match stmt {
            Stmt::Let(ld) => collect_inline_table_calls(&ld.value, &mut inline),
            Stmt::Node(ns) => collect_inline_table_calls(&ns.value, &mut inline),
            Stmt::Out(e, _) | Stmt::Return(Some(e), _) | Stmt::Expr(e) => {
                collect_inline_table_calls(e, &mut inline);
            }
            Stmt::Return(None, _) => {}
        }
    }
    if let Some(e) = &patch.out_expr {
        collect_inline_table_calls(e, &mut inline);
    }
    out.extend(inline.into_iter().map(|e| scope.describe(e, None)));
    out
}

/// Names bound inside the `map` functions of `patch`. Each element has its own value, and
/// a computed table is evaluated once for the patch.
fn map_locals(patch: &PatchDecl) -> BTreeSet<&str> {
    fn visit<'a>(expr: &'a Expr, names: &mut BTreeSet<&'a str>) {
        match &expr.kind {
            ExprKind::Lambda { params, .. } => {
                names.extend(params.iter().map(|p| p.name.name.as_str()));
            }
            ExprKind::Block { stmts, .. } => names.extend(stmts.iter().filter_map(|s| match s {
                Stmt::Let(ld) => Some(ld.name.name.as_str()),
                Stmt::Node(ns) => Some(ns.name.name.as_str()),
                _ => None,
            })),
            _ => {}
        }
        for_each_child(expr, &mut |child| visit(child, names));
    }
    let mut names = BTreeSet::new();
    let values = patch.stmts.iter().filter_map(|s| match s {
        Stmt::Let(ld) => Some(&ld.value),
        Stmt::Node(ns) => Some(&ns.value),
        Stmt::Out(e, _) | Stmt::Return(Some(e), _) | Stmt::Expr(e) => Some(e),
        Stmt::Return(None, _) => None,
    });
    for e in values.chain(&patch.out_expr) {
        visit(e, &mut names);
    }
    names
}

/// (parameters read, signals read) of a computed table; see [`ComputedTable`].
type ComputedInfo = (BTreeSet<String>, Vec<(String, ByteSpan)>);

/// What a patch-local table or constant `let` reads, with everything it reads in turn.
struct Reads {
    table: bool,
    params: BTreeSet<String>,
    /// Constant `let`s read, in source order; the `let` itself last when it is one.
    constants: Vec<String>,
    /// Signals read, directly or through other tables, where they are read.
    signals: Vec<(String, ByteSpan)>,
}

/// The bindings of a patch body as computed tables see them.
struct TableScope<'a> {
    params: BTreeSet<&'a str>,
    /// `node`s and `let`s whose value is a signal.
    signals: BTreeSet<&'a str>,
    /// Table and constant `let`s so far.
    reads: BTreeMap<&'a str, Reads>,
}

impl TableScope<'_> {
    /// What `expr` reads: parameters, tables, constants and signals, through the tables
    /// and constants it reads. Names the patch does not bind (module bindings, functions)
    /// are the caller's.
    fn describe<'e>(&self, expr: &'e Expr, let_name: Option<&'e str>) -> ComputedTable<'e> {
        let mut ct = ComputedTable {
            expr,
            let_name,
            params: BTreeSet::new(),
            tables: BTreeSet::new(),
            constants: Vec::new(),
            signals: Vec::new(),
        };
        walk_free_idents(expr, &mut Vec::new(), &mut |name, span| {
            if self.params.contains(name) {
                ct.params.insert(name.to_owned());
            } else if let Some(r) = self.reads.get(name) {
                if r.table {
                    ct.tables.insert(name.to_owned());
                }
                ct.params.extend(r.params.iter().cloned());
                for c in &r.constants {
                    if !ct.constants.contains(c) {
                        ct.constants.push(c.clone());
                    }
                }
                for s in &r.signals {
                    if !ct.signals.contains(s) {
                        ct.signals.push(s.clone());
                    }
                }
            } else if self.signals.contains(name)
                || matches!(name, "note" | "audio" | "song" | "tempo" | "sample_rate")
            {
                ct.signals.push((name.to_owned(), span));
            }
        });
        ct
    }
}

/// Names `patch` reads that it does not bind itself: module bindings, imported module
/// aliases (the root of `alias.name`) and built-in names. The caller resolves these, and
/// only these, from the module environment.
pub fn referenced_roots(patch: &PatchDecl) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut add = |name: &str, _: ByteSpan| {
        out.insert(name.to_owned());
    };
    for p in &patch.params {
        if let Some(d) = &p.default {
            walk_free_idents(d, &mut Vec::new(), &mut add);
        }
    }
    let mut bound: Vec<String> = patch.params.iter().map(|p| p.name.name.clone()).collect();
    for stmt in &patch.stmts {
        walk_stmt_free_idents(stmt, &mut bound, &mut add);
    }
    if let Some(e) = &patch.out_expr {
        walk_free_idents(e, &mut bound, &mut add);
    }
    for p in &patch.params {
        out.remove(&p.name.name);
    }
    out
}

/// Calls written directly in a table position of `shape`, `wavetable` or `zone_reader`.
fn collect_inline_table_calls<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let ExprKind::Call { callee, args } = &expr.kind {
        let path = expr_dotted_name(callee).unwrap_or_default();
        let table_op = matches!(path.as_str(), "shape" | "wavetable" | "zone_reader");
        let mut pos_idx = 0usize;
        for arg in args {
            let this_pos = if arg.name.is_none() {
                pos_idx += 1;
                Some(pos_idx - 1)
            } else {
                None
            };
            let arg_name = arg.name.as_ref().map(|n| n.name.as_str());
            if table_op
                && is_table_arg(&path, this_pos, arg_name)
                && matches!(arg.value.kind, ExprKind::Call { .. })
            {
                out.push(&arg.value);
                continue;
            }
            collect_inline_table_calls(&arg.value, out);
        }
        return;
    }
    for_each_child(expr, &mut |child| collect_inline_table_calls(child, out));
}

/// Applies `f` to each direct sub-expression of `expr` (statements of a block included).
fn for_each_child<'a>(expr: &'a Expr, f: &mut impl FnMut(&'a Expr)) {
    match &expr.kind {
        ExprKind::Field { base, .. } => f(base),
        ExprKind::Index { base, index } => {
            f(base);
            f(index);
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::Spread(inner)
        | ExprKind::PrefixCmp { rhs: inner, .. } => f(inner),
        ExprKind::Binary { lhs, rhs, .. } => {
            f(lhs);
            f(rhs);
        }
        ExprKind::Call { callee, args } => {
            f(callee);
            for a in args {
                f(&a.value);
            }
        }
        ExprKind::List(items) => items.iter().for_each(f),
        ExprKind::Record(entries) => {
            for entry in entries {
                match entry {
                    RecordEntry::Field { value, .. } => f(value),
                    RecordEntry::Spread { expr: e, .. } => f(e),
                }
            }
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            f(cond);
            f(then_branch);
            if let Some(e) = else_branch {
                f(e);
            }
        }
        ExprKind::Block { stmts, tail } => {
            for s in stmts {
                match s {
                    Stmt::Let(ld) => f(&ld.value),
                    Stmt::Node(ns) => f(&ns.value),
                    Stmt::Out(e, _) | Stmt::Return(Some(e), _) | Stmt::Expr(e) => f(e),
                    Stmt::Return(None, _) => {}
                }
            }
            if let Some(t) = tail {
                f(t);
            }
        }
        ExprKind::Lambda { body, .. } => f(body),
        ExprKind::Number { .. }
        | ExprKind::Bool(_)
        | ExprKind::StringLit(_)
        | ExprKind::PitchLit { .. }
        | ExprKind::Ident(_)
        | ExprKind::Score(_)
        | ExprKind::Drums(_) => {}
    }
}

/// Calls `f` for each identifier `expr` reads that is not bound inside it (lambda
/// parameters and block `let`s are bound; `bound` holds the names bound around it).
fn walk_free_idents(expr: &Expr, bound: &mut Vec<String>, f: &mut impl FnMut(&str, ByteSpan)) {
    match &expr.kind {
        ExprKind::Ident(name) => {
            if !bound.iter().any(|b| b == name) {
                f(name, expr.span);
            }
        }
        ExprKind::Lambda { params, body } => {
            let mark = bound.len();
            for p in params.iter() {
                if let Some(d) = &p.default {
                    walk_free_idents(d, bound, f);
                }
            }
            bound.extend(params.iter().map(|p| p.name.name.clone()));
            walk_free_idents(body, bound, f);
            bound.truncate(mark);
        }
        ExprKind::Block { stmts, tail } => {
            let mark = bound.len();
            for s in stmts {
                walk_stmt_free_idents(s, bound, f);
            }
            if let Some(t) = tail {
                walk_free_idents(t, bound, f);
            }
            bound.truncate(mark);
        }
        _ => for_each_child(expr, &mut |child| walk_free_idents(child, bound, f)),
    }
}

/// [`walk_free_idents`] for a statement; a `let`/`node` name is bound after its value.
fn walk_stmt_free_idents(stmt: &Stmt, bound: &mut Vec<String>, f: &mut impl FnMut(&str, ByteSpan)) {
    match stmt {
        Stmt::Let(ld) => {
            walk_free_idents(&ld.value, bound, f);
            bound.push(ld.name.name.clone());
        }
        Stmt::Node(ns) => {
            walk_free_idents(&ns.value, bound, f);
            bound.push(ns.name.name.clone());
        }
        Stmt::Out(e, _) | Stmt::Return(Some(e), _) | Stmt::Expr(e) => walk_free_idents(e, bound, f),
        Stmt::Return(None, _) => {}
    }
}
