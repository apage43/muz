//! One extra expression evaluated in a piece's target module after the piece
//! compiles (`mz eval <file> <expr>`): it sees every binding the target file
//! sees, including parts, which are lowered by then.
//!
//! The expression is parsed on its own (file [`PROBE_FILE`]) and evaluated
//! in a copy of the target module's scope, so diagnostics inside it point
//! into the expression text and diagnostics in called functions point at
//! their own files.

use crate::compiler::{CompiledWorkspace, compile_target};
use crate::eval::{Evaluator, Value};
use muz_syntax::{Expr, Item};
use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The file name diagnostics inside the probed expression carry. Their spans
/// are byte offsets into the expression text.
pub const PROBE_FILE: &str = "<eval>";

/// Code of a probe failure that has no more specific code.
const PROBE_ERROR_CODE: &str = "E0303";

const PREFIX: &str = "let __mz_eval__ = ";

struct Pending {
    expr: Expr,
    result: Option<Result<Value, Diagnostic>>,
}

thread_local! {
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
}

/// A compiled piece and the value of the probed expression in it.
pub struct ProbeOutcome {
    pub workspace: CompiledWorkspace,
    /// The value, or the diagnostic of its failure.
    pub value: Result<Value, Diagnostic>,
}

fn shift(mut d: Diagnostic) -> Diagnostic {
    if d.file == PROBE_FILE {
        let at = |x: u32| x.saturating_sub(PREFIX.len() as u32);
        d.span = ByteSpan {
            start: at(d.span.start),
            end: at(d.span.end),
        };
    }
    d
}

/// Parses `src` as exactly one expression.
fn parse_probe(src: &str) -> Result<Expr, Vec<Diagnostic>> {
    let wrapped = format!("{PREFIX}{src}");
    let parsed = muz_syntax::parse(PROBE_FILE, &wrapped);
    let errors: Vec<Diagnostic> = parsed
        .diagnostics
        .into_iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .map(|d| Diagnostic {
            file: PROBE_FILE.to_owned(),
            ..d
        })
        .map(shift)
        .collect();
    if !errors.is_empty() {
        return Err(errors);
    }
    match parsed.file.items.as_slice() {
        [Item::Let(ld)] => Ok(ld.value.clone()),
        _ => Err(vec![Diagnostic {
            code: PROBE_ERROR_CODE.to_owned(),
            severity: DiagnosticSeverity::Error,
            file: PROBE_FILE.to_owned(),
            span: ByteSpan {
                start: 0,
                end: src.len() as u32,
            },
            message: "expected one expression".to_owned(),
        }]),
    }
}

/// Compiles `path`, evaluates `expr` in its target module and hands the outcome to
/// `read`, returning what it returns. Errors are the compile diagnostics, or the parse
/// diagnostics of `expr`; a failure to evaluate `expr` is [`ProbeOutcome::value`].
///
/// The compile runs on the deep-stack evaluation thread, and so does `read`: the value
/// cannot leave the thread it was evaluated on.
pub fn compile_and_probe<R: Send>(
    path: &Path,
    expr: &str,
    read: impl FnOnce(Result<ProbeOutcome, Vec<Diagnostic>>) -> R + Send,
) -> R {
    let probe = || read(probe_on_this_thread(path, expr));
    match crate::compiler::on_deep_stack(probe) {
        Ok(r) => r,
        Err(e) => panic!("could not start the evaluation thread: {e}"),
    }
}

fn probe_on_this_thread(path: &Path, expr: &str) -> Result<ProbeOutcome, Vec<Diagnostic>> {
    let expr = parse_probe(expr)?;
    PENDING.with(|p| *p.borrow_mut() = Some(Pending { expr, result: None }));
    let compiled = compile_target(path);
    let pending = PENDING.with(|p| p.borrow_mut().take());
    let workspace = compiled?;
    let value = pending
        .and_then(|p| p.result)
        .unwrap_or_else(|| {
            Err(Diagnostic {
                code: PROBE_ERROR_CODE.to_owned(),
                severity: DiagnosticSeverity::Error,
                file: PROBE_FILE.to_owned(),
                span: ByteSpan::default(),
                message: "the piece compiled without reaching the expression".to_owned(),
            })
        })
        .map_err(shift);
    Ok(ProbeOutcome { workspace, value })
}

/// The module an expression probed on `target_path` is evaluated in: the
/// target file, a directory's `piece.mz`, or the last file loaded from it.
fn target_module(target_path: &Path, loaded_files: &[PathBuf]) -> Option<String> {
    loaded_files
        .iter()
        .find(|f| f.as_path() == target_path)
        .or_else(|| {
            loaded_files
                .iter()
                .find(|f| f.parent() == Some(target_path) && f.ends_with("piece.mz"))
        })
        .or_else(|| {
            loaded_files
                .iter()
                .rev()
                .find(|f| f.starts_with(target_path))
        })
        .or(loaded_files.last())
        .map(|f| f.to_string_lossy().into_owned())
}

/// Evaluates the pending probe, if any, once every declaration is evaluated.
pub(crate) fn run_pending(eval: &mut Evaluator, target_path: &Path, loaded_files: &[PathBuf]) {
    PENDING.with(|p| {
        let mut slot = p.borrow_mut();
        let Some(pending) = slot.as_mut() else {
            return;
        };
        let Some(module) = target_module(target_path, loaded_files) else {
            return;
        };
        let scope = eval.module_env_mut(&module).clone();
        *eval.module_env_mut(PROBE_FILE) = scope;
        let expr = &pending.expr;
        let result = eval
            .eval_in_module(PROBE_FILE, expr, &BTreeMap::new())
            .map_err(|message| {
                eval.error_diagnostic(PROBE_ERROR_CODE, PROBE_FILE, expr.span, message)
            });
        pending.result = Some(result);
    });
}
