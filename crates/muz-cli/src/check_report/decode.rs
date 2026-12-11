//! Decode reports for both baseline comparisons and the shipped-source checks.

use anyhow::{Context, Result};
use muz_types::GateMetric;

const NUMBER_FIELDS: [&str; 3] = ["value", "threshold", "baseline_delta"];

fn non_finite_from_word(word: &str) -> Option<f64> {
    match word {
        "NaN" | "nan" => Some(f64::NAN),
        "+inf" | "inf" | "Infinity" => Some(f64::INFINITY),
        "-inf" | "-Infinity" => Some(f64::NEG_INFINITY),
        _ => None,
    }
}

/// Reads the JSON report emitted by `mz check`, turning
/// the non-finite spellings back into numbers.
#[cfg(test)]
pub(crate) fn metrics_from_json(raw: &str) -> Result<Vec<GateMetric>> {
    decode_rows(serde_json::from_str(raw)?)
}

pub(crate) fn decode_rows(rows: Vec<serde_json::Value>) -> Result<Vec<GateMetric>> {
    let mut metrics = Vec::with_capacity(rows.len());
    for (i, mut row) in rows.into_iter().enumerate() {
        let mut restored: Vec<(&str, f64)> = Vec::new();
        if let Some(obj) = row.as_object_mut() {
            for field in NUMBER_FIELDS {
                if let Some(serde_json::Value::String(word)) = obj.get(field) {
                    let number = non_finite_from_word(word).with_context(|| {
                        format!("metric {i}: `{field}` is `{word}`, not a number")
                    })?;
                    restored.push((field, number));
                    obj.insert(field.to_owned(), serde_json::Value::from(0.0));
                }
            }
        }
        let mut m: GateMetric =
            serde_json::from_value(row).with_context(|| format!("metric {i} is malformed"))?;
        for (field, number) in restored {
            match field {
                "value" => m.value = number,
                "threshold" => m.threshold = Some(number),
                _ => m.baseline_delta = Some(number),
            }
        }
        metrics.push(m);
    }
    Ok(metrics)
}
