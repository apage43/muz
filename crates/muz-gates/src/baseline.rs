//! Compare measurements independently of their verdicts. Repeated declarations
//! with different limits may describe the same observation.

use muz_types::{GateAnalysis, GateDetail, GateMetric};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ComparisonError {
    #[error(
        "baseline is for piece `{previous}`, checking `{current}`. Save a baseline from the same piece"
    )]
    DifferentPiece { previous: String, current: String },
    #[error(
        "conflicting {run} values for {algorithm} on `{target}` ({section}). Regenerate the baseline and check for duplicate measurements"
    )]
    Ambiguous {
        run: &'static str,
        algorithm: String,
        target: String,
        section: String,
    },
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
struct Series<'a> {
    algorithm: &'a str,
    target: &'a str,
    section: Option<&'a str>,
}

fn series(m: &GateMetric) -> Option<Series<'_>> {
    // An assertion's numeric fields can switch between a truth value and
    // operands. Diagnostics and missing inputs also carry placeholder numbers.
    if !m.value.is_finite()
        || matches!(
            m.detail,
            Some(GateDetail::Unevaluated(_) | GateDetail::Assertion { .. })
        )
        || m.gate_id.starts_with("compile.")
        || m.gate_id.starts_with("render.")
    {
        return None;
    }
    Some(Series {
        algorithm: &m.gate_id,
        target: &m.target,
        section: m.section.as_deref(),
    })
}

// Within each series compare exact analysis settings, including the frequency
// arguments as evaluated. No rounding or text formatting enters the key.
type Measurements<'a> = BTreeMap<Series<'a>, Vec<(Option<&'a GateAnalysis>, f64)>>;

fn index<'a>(
    rows: &'a [GateMetric],
    run: &'static str,
) -> Result<Measurements<'a>, ComparisonError> {
    let mut result = Measurements::new();
    for m in rows {
        let Some(id) = series(m) else { continue };
        let observations = result.entry(id).or_default();
        if let Some((_, value)) = observations
            .iter()
            .find(|(settings, _)| *settings == m.analysis.as_ref())
        {
            if *value != m.value {
                return Err(ComparisonError::Ambiguous {
                    run,
                    algorithm: m.gate_id.clone(),
                    target: m.target.clone(),
                    section: m.section.clone().unwrap_or_else(|| "full".into()),
                });
            }
        } else {
            observations.push((m.analysis.as_ref(), m.value));
        }
    }
    Ok(result)
}

/// Populate only finite, unambiguous changes. Reject a conflicting run as
/// a whole, leaving every absolute measurement available to the caller.
pub fn attach_baseline_deltas(
    piece: &str,
    current: &mut [GateMetric],
    baseline_piece: &str,
    baseline: &[GateMetric],
) -> Result<(), ComparisonError> {
    for m in &mut *current {
        m.baseline_delta = None;
    }
    if piece != baseline_piece {
        return Err(ComparisonError::DifferentPiece {
            previous: baseline_piece.into(),
            current: piece.into(),
        });
    }
    index(current, "current")?;
    let previous = index(baseline, "baseline")?;
    for m in current {
        let Some(id) = series(m) else { continue };
        m.baseline_delta = previous
            .get(&id)
            .and_then(|values| {
                values
                    .iter()
                    .find(|(settings, _)| *settings == m.analysis.as_ref())
            })
            .map(|(_, value)| m.value - value)
            .filter(|delta| delta.is_finite());
    }
    Ok(())
}
