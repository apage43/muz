//! Per-instance patch compilation. Each call of a patch compiles its declaration with that
//! call's constructor values: they reach compile-time operator slots (`env.adsr` times,
//! `delay.read` `max_s`, ...) and the computed tables (`let t = ph.bernoulli_points(...)`),
//! which are evaluated here and handed to `muz_sema::compile_patch_instance`.

use super::{EvalErrorKind, Evaluator, Scope, Value};
use crate::compiler::{extract_patch_extern_data, table_value_of};
use muz_sema::{
    CompiledPatch, ComputedTable, DimType, PatchExternData, PatchInstance, PatchInstanceValue,
    compile_patch_instance, computed_tables, referenced_roots, table_lets,
};
use muz_syntax::{ExprKind, PatchDecl, Stmt};
use muz_types::{ByteSpan, Diagnostic};
use std::collections::{BTreeMap, BTreeSet};

/// A `patch` declaration with what compiling it needs from its module.
#[derive(Debug)]
pub struct PatchSource {
    /// Module key (source file) the patch is declared in.
    pub module: String,
    pub decl: PatchDecl,
    pub helpers: muz_sema::SignalHelpers,
    /// Asset names declared in that module.
    pub asset_names: BTreeSet<String>,
}

/// What one patch instance compile reads (see [`Evaluator::patch_compile_inputs`]).
pub(crate) struct PatchCompileInputs {
    pub consts: BTreeMap<String, (f64, DimType)>,
    pub extern_data: PatchExternData,
    pub instance: PatchInstance,
}

/// Spans of the arguments of one call.
#[derive(Clone, Debug, Default)]
pub(super) struct CallArgSpans {
    /// Value span of each positional argument.
    pub pos: Vec<ByteSpan>,
    /// (whole argument, value) spans of each named argument.
    pub named: BTreeMap<String, (ByteSpan, ByteSpan)>,
}

impl CallArgSpans {
    /// True when these are the spans of a call with `pos` positional and `named` named
    /// arguments.
    pub(super) fn matches(&self, pos: usize, named: &BTreeMap<String, Value>) -> bool {
        self.pos.len() == pos
            && self.named.len() == named.len()
            && named.keys().all(|k| self.named.contains_key(k))
    }
}

/// One call-site constructor value: parameter id, value, argument span.
pub(crate) type GivenArg = (String, Value, Option<ByteSpan>);

impl Evaluator {
    /// Locates the failure `r` carries at `span` (in the current module) when it has no
    /// location yet.
    pub(super) fn at_arg<T>(
        &mut self,
        r: Result<T, String>,
        span: Option<ByteSpan>,
    ) -> Result<T, String> {
        if r.is_err()
            && let Some(span) = span
        {
            let in_entry = self.current_module == self.entry_module;
            let module = self.current_module.clone();
            if let Some(p) = self.pending_error.as_mut() {
                if p.origin.is_none() {
                    p.origin = Some((module.to_string(), span));
                }
                if p.entry_span.is_none() && in_entry {
                    p.entry_span = Some(span);
                }
            }
        }
        r
    }

    /// Compiles the instance of `source` that a call with constructor values `given`
    /// makes. A compile error fails the call: an error about a call-site value points at
    /// that argument, an error in the patch body at the call (naming the patch).
    pub(super) fn compile_patch_call(
        &mut self,
        source: &PatchSource,
        given: &[GivenArg],
    ) -> Result<CompiledPatch, String> {
        let (compiled, diags) = self.compile_patch_source(source, given)?;
        let Some(d) = diags.into_iter().next() else {
            return Ok(compiled);
        };
        let r = self.fail(EvalErrorKind::Patch {
            code: d.code,
            patch: source.decl.name.name.clone(),
            message: d.message.clone(),
        });
        let in_body = d.file == source.module
            && d.span.start >= source.decl.span.start
            && d.span.end <= source.decl.span.end;
        let in_entry = *d.file == *self.entry_module;
        if let Some(p) = self.pending_error.as_mut() {
            p.origin = Some((d.file.clone(), d.span));
            // A body error is reported at the call, which the enclosing expression
            // locates; a call-site value error at the argument itself.
            if !in_body && in_entry {
                p.entry_span = Some(d.span);
            }
        }
        r
    }

    /// Compiles `source` with the call-site constructor values `given` (none for the
    /// patch's declared defaults). Returns the patch and the compile's diagnostics; an
    /// `Err` is an evaluation failure while computing one of its tables.
    pub(crate) fn compile_patch_source(
        &mut self,
        source: &PatchSource,
        given: &[GivenArg],
    ) -> Result<(CompiledPatch, Vec<Diagnostic>), String> {
        let inputs = self.patch_compile_inputs(source, given)?;
        let mut diags = Vec::new();
        let compiled = compile_patch_instance(
            &source.module,
            &source.decl,
            &source.asset_names,
            &inputs.consts,
            &inputs.extern_data,
            &inputs.instance,
            &mut diags,
        );
        Ok((compiled, diags))
    }

    /// What compiling the instance of `source` with constructor values `given` reads:
    /// the module constants and tables, the computed tables evaluated for this
    /// instance, and the call-site values. An `Err` is an evaluation failure while
    /// computing one of its tables.
    pub(crate) fn patch_compile_inputs(
        &mut self,
        source: &PatchSource,
        given: &[GivenArg],
    ) -> Result<PatchCompileInputs, String> {
        let decl = &source.decl;
        let mut instance = PatchInstance::default();
        let mut locals = Scope::new();
        for p in &decl.params {
            let declared =
                p.ty.as_ref()
                    .map_or(DimType::Scalar, DimType::from_type_ref);
            if let Some((_, v, span)) = given.iter().find(|(id, ..)| *id == p.name.name) {
                let number = match v {
                    Value::Num { value, .. } => Some(*value),
                    Value::Bool(b) => Some(f64::from(u8::from(*b))),
                    _ => None,
                };
                if let Some(value) = number {
                    // The evaluator has checked the value against the declared type, so
                    // it is in that type's canonical unit.
                    instance.values.insert(
                        p.name.name.clone(),
                        PatchInstanceValue {
                            value,
                            dim: declared,
                            file: self.current_module.to_string(),
                            span: span.unwrap_or_default(),
                        },
                    );
                }
                locals.insert(p.name.name.clone(), v.clone());
            }
        }

        let roots = referenced_roots(decl);
        let (consts, mut extern_data) =
            extract_patch_extern_data(self.modules.get(&source.module), &roots);
        extern_data.helpers = source.helpers.clone();
        extern_data.complete = true;

        let computed = computed_tables(decl);
        if !computed.is_empty() {
            // Parameters the call leaves out read their declared defaults. A default that
            // reads an earlier parameter reads that parameter's declared default, as the
            // device spec and the compile-time slots do, not this call's value.
            let mut defaults = Scope::new();
            for p in &decl.params {
                if let Some(def) = &p.default {
                    let v = self.eval_in_module(&source.module, def, &defaults)?;
                    defaults.insert(p.name.name.clone(), v);
                }
            }
            for (name, v) in defaults.visible() {
                if !locals.contains_key(name) {
                    locals.insert(name.to_owned(), v.clone());
                }
            }
            let instance_key = locals
                .visible()
                .into_iter()
                .map(|(k, v)| format!("{k}={}", value_key(v)))
                .collect::<Vec<_>>()
                .join(",");
            let needed: BTreeSet<&str> = computed
                .iter()
                .flat_map(|c| c.tables.iter().map(String::as_str))
                .collect();
            let by_span: BTreeMap<(u32, u32), &ComputedTable<'_>> = computed
                .iter()
                .map(|c| (span_key(c.expr.span), c))
                .collect();
            for ld in table_lets(decl) {
                if let Some(ct) = by_span.get(&span_key(ld.value.span)) {
                    // A table that reads a signal is reported by the patch compiler.
                    if ct.signals.is_empty() {
                        self.eval_patch_constants(source, ct, &mut locals)?;
                        let v = self.computed_table_value(source, ct, &locals, &instance_key)?;
                        extern_data
                            .computed_tables
                            .insert(span_key(ld.value.span), table_value_of(&v));
                        locals.insert(ld.name.name.clone(), v);
                    }
                } else if needed.contains(ld.name.name.as_str())
                    && !matches!(ld.value.kind, ExprKind::Call { .. })
                {
                    // A literal table a computed table reads; the patch compiler
                    // reports any error in it.
                    if let Ok(v) = self.eval_in_module(&source.module, &ld.value, &locals) {
                        locals.insert(ld.name.name.clone(), v);
                    }
                }
            }
            for ct in computed
                .iter()
                .filter(|c| c.let_name.is_none() && c.signals.is_empty())
            {
                self.eval_patch_constants(source, ct, &mut locals)?;
                let v = self.computed_table_value(source, ct, &locals, &instance_key)?;
                extern_data
                    .computed_tables
                    .insert(span_key(ct.expr.span), table_value_of(&v));
            }
        }

        Ok(PatchCompileInputs {
            consts,
            extern_data,
            instance,
        })
    }

    /// Evaluates into `locals` the patch-local constant `let`s that the computed table
    /// `ct` reads (`let k = amt * 2`), in source order, each once.
    fn eval_patch_constants(
        &mut self,
        source: &PatchSource,
        ct: &ComputedTable<'_>,
        locals: &mut Scope,
    ) -> Result<(), String> {
        for name in &ct.constants {
            if locals.contains_key(name) {
                continue;
            }
            let Some(ld) = source.decl.stmts.iter().find_map(|s| match s {
                Stmt::Let(ld) if ld.name.name == *name => Some(ld),
                _ => None,
            }) else {
                continue;
            };
            let v = self.eval_in_module(&source.module, &ld.value, locals)?;
            locals.insert(name.clone(), v);
        }
        Ok(())
    }

    /// The value of the computed table `ct` of `source` for the instance whose parameter
    /// values are `locals` (keyed by `instance_key`). Evaluated once for each set of values
    /// of the parameters the table reads, so instances that differ elsewhere share it.
    /// A table that warned is evaluated once per instance: its warning names the call.
    fn computed_table_value(
        &mut self,
        source: &PatchSource,
        ct: &ComputedTable<'_>,
        locals: &Scope,
        instance_key: &str,
    ) -> Result<Value, String> {
        let read_key = ct
            .params
            .iter()
            .map(|name| match locals.get(name) {
                Some(v) => format!("{name}={}", value_key(v)),
                None => format!("{name} unset"),
            })
            .collect::<Vec<_>>()
            .join(",");
        let key = |scope, values: &str| {
            let span = span_key(ct.expr.span);
            (source.module.clone(), span, scope, values.to_owned())
        };
        let shared = key(TableScope::Shared, &read_key);
        let instance = key(TableScope::Instance, instance_key);
        if let Some(v) = [&shared, &instance]
            .into_iter()
            .find_map(|k| self.computed_table_cache.get(k))
        {
            return Ok(v.clone());
        }
        let warned = self.warnings.len();
        let v = self.eval_in_module(&source.module, ct.expr, locals)?;
        let key = if self.warnings.len() == warned {
            shared
        } else {
            instance
        };
        self.computed_table_cache.insert(key, v.clone());
        Ok(v)
    }
}

/// Which patch instances a cached table value serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TableScope {
    /// Every instance with the same values of the parameters the table reads.
    Shared,
    /// Instances with the same values of every parameter.
    Instance,
}

/// Module, call span, scope and parameter values of a computed table.
pub(super) type TableKey = (String, (u32, u32), TableScope, String);

fn span_key(span: ByteSpan) -> (u32, u32) {
    (span.start, span.end)
}

/// A cache key for a parameter value.
fn value_key(v: &Value) -> String {
    match v {
        Value::Num { value, dim, .. } => format!("{:x}{dim:?}", value.to_bits()),
        Value::Bool(b) => b.to_string(),
        other => format!("<{}>", other.type_name()),
    }
}
