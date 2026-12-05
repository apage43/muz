//! Helpers shared by the `S_eval_*` boundary tests.
#![allow(dead_code)]

use muz_score::eval::{ClosureBody, EvalError, EvalErrorKind, Evaluator, Value};
use muz_score::{CompiledWorkspace, compile_source_str};
use muz_syntax::Item;
use muz_types::{Diagnostic, DiagnosticSeverity, ParamIdx};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const HEAD: &str = "piece boundaries\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2\n";
pub const PART: &str = "part p in a {\n  score { | c4:q d4:q e4:q f4:q | g4:w | }\n}\n";

/// Evaluates the `fn` and `let` items of `src` in order, as one module, and
/// returns the value of the last `let` with the evaluator's structured error.
pub fn eval_src(src: &str) -> (Result<Value, String>, Option<EvalError>) {
    let parsed = muz_syntax::parse("probe.mz", src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let mut eval = Evaluator::new(PathBuf::from("."));
    eval.current_module = "probe.mz".to_owned();
    eval.declare_routing_symbols(&parsed.file);
    for item in &parsed.file.items {
        if let Item::Fn(fd) = item {
            let body = ClosureBody::Block {
                stmts: fd.body.clone(),
                tail: fd.tail.clone(),
            };
            let closure = Value::closure(
                fd.params.clone(),
                body,
                BTreeMap::new(),
                "probe.mz".to_owned(),
            );
            eval.module_env_mut("probe.mz")
                .insert(fd.name.name.clone(), closure);
        }
    }
    let mut last = Ok(Value::Null);
    for item in &parsed.file.items {
        if let Item::Let(ld) = item {
            last = eval.eval_let(ld);
            match &last {
                Ok(v) => {
                    eval.module_env_mut("probe.mz")
                        .insert(ld.name.name.clone(), v.clone());
                }
                Err(_) => break,
            }
        }
    }
    let error = if last.is_err() {
        eval.take_error()
    } else {
        None
    };
    (last, error)
}

pub fn value(src: &str) -> Value {
    let (result, _) = eval_src(src);
    result.unwrap_or_else(|e| panic!("`{src}` should evaluate: {e}"))
}

/// The structured error of `src`.
pub fn failure(src: &str) -> EvalError {
    let (result, error) = eval_src(src);
    assert!(result.is_err(), "`{src}` should fail, got {result:?}");
    let error = error.expect("a failed evaluation leaves a structured error");
    assert_eq!(result.unwrap_err(), error.message);
    error
}

pub fn kind(src: &str) -> EvalErrorKind {
    failure(src).kind
}

/// The code of the error `src` fails with.
pub fn code(src: &str) -> &'static str {
    failure(src).code().unwrap_or("none")
}

/// Value of parameter `id` of the device `src` evaluates to.
pub fn param(src: &str, id: &str) -> f32 {
    let Value::Device(dev) = value(src) else {
        panic!("`{src}` should evaluate to a device");
    };
    let spec = dev
        .spec
        .params
        .iter()
        .find(|p| p.id == id)
        .unwrap_or_else(|| panic!("{} has no parameter {id}", dev.spec.type_id));
    param_value(&dev.param_values, spec.index)
}

pub fn param_value(values: &[(ParamIdx, f32)], idx: ParamIdx) -> f32 {
    values
        .iter()
        .find(|(i, _)| *i == idx)
        .map(|(_, v)| *v)
        .expect("parameter value present")
}

pub fn compile(body: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("boundaries.mz", &format!("{HEAD}{body}"))
}

pub fn compile_ok(body: &str) -> CompiledWorkspace {
    compile(body).unwrap_or_else(|e| panic!("should compile:\n{body}\n{}", messages(&e)))
}

pub fn compile_errors(body: &str) -> Vec<Diagnostic> {
    match compile(body) {
        Ok(_) => panic!("should not compile:\n{body}"),
        Err(errors) => {
            assert!(
                errors
                    .iter()
                    .any(|d| d.severity == DiagnosticSeverity::Error)
            );
            errors
        }
    }
}

pub fn messages(errors: &[Diagnostic]) -> String {
    errors
        .iter()
        .map(|d| format!("{} {}", d.code, d.message))
        .collect::<Vec<_>>()
        .join("\n")
}
