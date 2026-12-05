//! `mz eval <file> <expr>`: one expression evaluated in the piece's target
//! file, printed as `.mz` text or as JSON.

use crate::cli_diag::render_diagnostics_with;
use anyhow::{Result, bail};
use muz_score::eval::{CurveInterp, CurveVal, DimHint, Value};
use muz_score::eval_probe::{PROBE_FILE, ProbeOutcome, compile_and_probe};
use muz_types::{CANONICAL_PPQ, Diagnostic};
use std::path::Path;

/// Renders `diags`, reading `<eval>` spans from the expression text.
fn render(diags: &[Diagnostic], expr: &str) -> String {
    render_diagnostics_with(diags, |file| (file == PROBE_FILE).then(|| expr.to_owned()))
}

/// Compiles `path`, evaluates `expr` in its target file and renders the
/// value. Compile warnings go to stderr; a compile error or a failure of the
/// expression is printed and fails.
pub(crate) fn run_eval_expr(path: &Path, expr: &str, json: bool) -> Result<String> {
    // The value lives on the evaluation thread, so it is shown there.
    compile_and_probe(path, expr, |outcome| show_probe(outcome, expr, json))
}

fn show_probe(
    outcome: Result<ProbeOutcome, Vec<Diagnostic>>,
    expr: &str,
    json: bool,
) -> Result<String> {
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(diags) => {
            eprintln!("{}", render(&diags, expr));
            bail!("evaluation failed with {} diagnostic(s)", diags.len());
        }
    };
    if !outcome.workspace.warnings.is_empty() {
        eprintln!("{}", render(&outcome.workspace.warnings, expr));
    }
    match outcome.value {
        Ok(value) if json => {
            let key = outcome.workspace.topology.spine.key;
            Ok(serde_json::to_string_pretty(&value_json(&value, key))?)
        }
        Ok(value) => Ok(render_value(&value)),
        Err(diag) => {
            eprintln!("{}", render(std::slice::from_ref(&diag), expr));
            bail!("`{expr}` could not be evaluated");
        }
    }
}

fn number_text(value: f64) -> String {
    if !value.is_finite() {
        return if value.is_nan() {
            "NaN".to_owned()
        } else if value > 0.0 {
            "+inf".to_owned()
        } else {
            "-inf".to_owned()
        };
    }
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.0}")
    } else {
        let text = format!("{value:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// A number as JSON: an integer when it is one, non-finite numbers as
/// `"NaN"`/`"+inf"`/`"-inf"`, and a value stored as `f32` (note fields,
/// device parameters) with its short `f32` spelling (`0.92`, not
/// `0.9200000166893005`).
fn number_json(n: f64) -> serde_json::Value {
    if !n.is_finite() {
        return serde_json::Value::from(number_text(n));
    }
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        return serde_json::Value::from(n as i64);
    }
    let single = n as f32;
    let n = if f64::from(single) == n {
        single.to_string().parse().unwrap_or(n)
    } else {
        n
    };
    serde_json::Value::from(n)
}

fn interp_name(interp: CurveInterp) -> &'static str {
    match interp {
        CurveInterp::Linear => "linear",
        CurveInterp::Smooth => "smooth",
        CurveInterp::Step => "step",
    }
}

/// A curve's points as `[position, value]` pairs in their units.
fn curve_points(c: &CurveVal) -> Value {
    Value::list(
        c.points
            .iter()
            .map(|&(x, y)| {
                Value::list(vec![
                    Value::Num {
                        value: x,
                        dim: c.x_dim,
                    },
                    Value::Num {
                        value: y,
                        dim: c.y_dim,
                    },
                ])
            })
            .collect(),
    )
}

/// A number in the unit it is written in: ticks read as quarter-note beats.
fn number_in_unit(value: f64, dim: DimHint) -> (f64, &'static str) {
    match dim {
        DimHint::Ticks => (value / CANONICAL_PPQ as f64, "beats"),
        DimHint::Seconds => (value, "s"),
        DimHint::Hz => (value, "Hz"),
        DimHint::Db => (value, "dB"),
        DimHint::Bpm => (value, "bpm"),
        DimHint::Semitones => (value, "st"),
        DimHint::None | DimHint::Ratio | DimHint::Pitch => (value, ""),
    }
}

/// `value` as `.mz` source text where it has a literal form, and as a short
/// `<kind ...>` description where it does not.
pub(crate) fn render_value(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Num { value, dim } => {
            let (n, unit) = number_in_unit(*value, *dim);
            out.push_str(&number_text(n));
            out.push_str(unit);
        }
        Value::Str(s) => out.push_str(&format!("{s:?}")),
        Value::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Record(fields) | Value::Module(fields) => {
            out.push('{');
            for (i, (key, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(key);
                out.push_str(": ");
                write_value(item, out);
            }
            out.push('}');
        }
        Value::Range { start, end, dim } => {
            write_value(
                &Value::Num {
                    value: *start,
                    dim: *dim,
                },
                out,
            );
            out.push_str(" .. ");
            write_value(
                &Value::Num {
                    value: *end,
                    dim: *dim,
                },
                out,
            );
        }
        Value::SendAt { target, gain_db } => {
            out.push_str(&format!(
                "{target} @ {}dB",
                number_text(f64::from(*gain_db))
            ));
        }
        Value::Pattern(p) => out.push_str(&format!(
            "<pattern: {} notes over {} beats>",
            p.notes.len(),
            number_text(p.span_ticks as f64 / CANONICAL_PPQ as f64)
        )),
        Value::Device(d) => out.push_str(&format!("<device {}>", d.spec.type_id)),
        Value::Curve(c) => {
            out.push_str(&format!("<curve {}: ", interp_name(c.interp)));
            write_value(&curve_points(c), out);
            out.push('>');
        }
        Value::PatchRef { name, .. } => out.push_str(&format!("<patch {name}>")),
        other => out.push_str(&format!("<{}>", other.type_name())),
    }
}

/// `value` as JSON: numbers in the unit they are written in (ticks as
/// beats), non-finite numbers as `"NaN"`/`"+inf"`/`"-inf"`, a pattern as its
/// notes, and a value with no data form as `{"kind": ...}`.
/// `key` is the piece's key, in which a degree note's pitch is read.
pub(crate) fn value_json(value: &Value, key: Option<muz_types::KeySignature>) -> serde_json::Value {
    use serde_json::{Value as J, json};
    match value {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Num { value, dim } => number_json(number_in_unit(*value, *dim).0),
        Value::Str(s) => J::from(s.as_str()),
        Value::List(items) => J::Array(items.iter().map(|v| value_json(v, key)).collect()),
        Value::Record(fields) | Value::Module(fields) => J::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), value_json(v, key)))
                .collect(),
        ),
        Value::Range { start, end, dim } => json!({
            "start": value_json(&Value::Num { value: *start, dim: *dim }, key),
            "end": value_json(&Value::Num { value: *end, dim: *dim }, key),
        }),
        Value::SendAt { target, gain_db } => json!({
            "kind": "send",
            "target": target,
            "gain_db": gain_db,
        }),
        Value::Pattern(p) => json!({
            "kind": "pattern",
            "span_beats": p.span_ticks as f64 / CANONICAL_PPQ as f64,
            "notes": p.notes.iter().map(|n| value_json(&n.to_record_in_key(key), key)).collect::<Vec<_>>(),
        }),
        Value::Device(d) => {
            let params: serde_json::Map<String, J> = d
                .param_values
                .iter()
                .map(|(idx, v)| {
                    let id = d
                        .spec
                        .params
                        .iter()
                        .find(|p| p.index == *idx)
                        .map_or_else(|| format!("#{}", idx.0), |p| p.id.clone());
                    (id, number_json(f64::from(*v)))
                })
                .collect();
            json!({
                "kind": "device",
                "type_id": d.spec.type_id,
                "params": params,
                "asset_path": d.asset_path,
            })
        }
        Value::Curve(c) => json!({
            "kind": "curve",
            "interp": interp_name(c.interp),
            "points": value_json(&curve_points(c), key),
        }),
        Value::PatchRef { name, .. } => json!({ "kind": "patch", "name": name }),
        other => json!({ "kind": other.type_name() }),
    }
}
