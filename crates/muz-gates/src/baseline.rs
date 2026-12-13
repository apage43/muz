//! Compare measurements independently of their verdicts. Repeated declarations
//! with different limits may describe the same observation.

use muz_types::{GateDetail, GateMetric};
use std::collections::{BTreeMap, BTreeSet};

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
    })
}

// Within each series compare exact analysis settings, including the frequency
// arguments as evaluated. No rounding or text formatting enters the key.
type Measurements<'a> = BTreeMap<Series<'a>, Vec<&'a GateMetric>>;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScopeChange {
    Section(Option<String>, Option<String>),
    SampleRate(u32, u32),
    StartFrame(u64, u64),
    Frames(u64, u64),
    Settings,
    MissingAnalysis,
}

fn same_scope(a: &GateMetric, b: &GateMetric) -> bool {
    a.section == b.section && a.analysis == b.analysis
}

// Only used to explain a missing match. Prefer the same section and
// measurement parameters when a gate was run on several frequency bands.
fn explain(rows: &[&GateMetric], m: &GateMetric, changes: &mut BTreeSet<ScopeChange>) {
    let Some(b) = &m.analysis else { return };
    let Some(prev) = rows.iter().min_by_key(|row| {
        let same_settings = row
            .analysis
            .as_ref()
            .is_some_and(|a| a.settings == b.settings);
        (
            row.section != m.section,
            !same_settings,
            row.analysis.is_none(),
        )
    }) else {
        return;
    };
    if prev.section != m.section {
        changes.insert(ScopeChange::Section(
            prev.section.clone(),
            m.section.clone(),
        ));
    }
    let Some(a) = &prev.analysis else {
        changes.insert(ScopeChange::MissingAnalysis);
        return;
    };
    if a.sample_rate != b.sample_rate {
        changes.insert(ScopeChange::SampleRate(a.sample_rate, b.sample_rate));
    }
    if a.start_frame != b.start_frame {
        changes.insert(ScopeChange::StartFrame(a.start_frame, b.start_frame));
    }
    if a.frames != b.frames {
        changes.insert(ScopeChange::Frames(a.frames, b.frames));
    }
    if a.settings != b.settings {
        changes.insert(ScopeChange::Settings);
    }
}

fn index<'a>(
    rows: &'a [GateMetric],
    run: &'static str,
) -> Result<Measurements<'a>, ComparisonError> {
    let mut result = Measurements::new();
    for m in rows {
        let Some(id) = series(m) else { continue };
        let observations = result.entry(id).or_default();
        if let Some(old) = observations.iter().find(|row| same_scope(row, m)) {
            if old.value != m.value {
                return Err(ComparisonError::Ambiguous {
                    run,
                    algorithm: m.gate_id.clone(),
                    target: m.target.clone(),
                    section: m.section.clone().unwrap_or_else(|| "full".into()),
                });
            }
        } else {
            observations.push(m);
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
) -> Result<Vec<ScopeChange>, ComparisonError> {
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
    let mut changes = BTreeSet::new();
    for m in current {
        let Some(id) = series(m) else { continue };
        let Some(rows) = previous.get(&id) else {
            continue;
        };
        if let Some(old) = rows.iter().find(|row| same_scope(row, m)) {
            let delta = m.value - old.value;
            m.baseline_delta = delta.is_finite().then_some(delta);
        } else {
            explain(rows, m, &mut changes);
        }
    }
    Ok(changes.into_iter().collect())
}
