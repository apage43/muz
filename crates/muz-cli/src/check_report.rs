//! Presentation of `mz check` results: values with units, typed metric
//! details as text, the report table, the summary line, and JSON that keeps
//! non-finite measurements as such.

use crate::cli_diag::{render_location, source_location};
use crate::errors::usage;
use anyhow::{Context, Result, bail};
use muz_gates::{GateUnit, StereoSignal, metric_unit};
use muz_score::CheckAssertionResult;
use muz_types::{
    CANONICAL_PPQ, Diagnostic, DiagnosticSeverity, GateAnalysis, GateBound, GateCompareOp,
    GateDetail, GateMetric, GateRule, GateSeverity, GateStatus, GateUnevaluated, SessionTopology,
    SourceLocation,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The number of declared check rules: every rule of every `check <target>:`
/// declaration plus every `check <expr>` assertion.
pub(crate) fn rule_count(topology: &SessionTopology, assertions: &[CheckAssertionResult]) -> usize {
    topology.gates.iter().map(|g| g.rules.len()).sum::<usize>() + assertions.len()
}

/// `n` followed by `noun`, pluralised with `s` unless `n == 1`.
pub(crate) fn counted(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn trimmed(value: f64, decimals: usize) -> String {
    let text = format!("{value:.decimals$}");
    if text.contains('.') {
        let text = text.trim_end_matches('0').trim_end_matches('.');
        if text == "-0" {
            "0".to_owned()
        } else {
            text.to_owned()
        }
    } else {
        text
    }
}

/// A non-finite number spelled out (`NaN`, `+inf`, `-inf`), or `None`.
fn non_finite(value: f64) -> Option<&'static str> {
    if value.is_nan() {
        Some("NaN")
    } else if value == f64::INFINITY {
        Some("+inf")
    } else if value == f64::NEG_INFINITY {
        Some("-inf")
    } else {
        None
    }
}

const PITCH_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// Scientific pitch name of a MIDI note number (60 is `C4`).
fn pitch_name(midi: f64) -> Option<String> {
    let n = midi.round();
    if (midi - n).abs() > 1e-9 || !(0.0..=127.0).contains(&n) {
        return None;
    }
    let n = n as i64;
    Some(format!("{}{}", PITCH_NAMES[(n % 12) as usize], n / 12 - 1))
}

fn unit_suffix(unit: GateUnit) -> &'static str {
    match unit {
        GateUnit::Lufs => " LUFS",
        GateUnit::Lu => " LU",
        GateUnit::DbTp => " dBTP",
        GateUnit::Db => " dB",
        GateUnit::Seconds => " s",
        GateUnit::MidiPitch => " st",
        GateUnit::Notes | GateUnit::Rules | GateUnit::Count | GateUnit::Scalar => "",
    }
}

/// `value` in `unit`: levels to two decimals, pitches with their name,
/// counts as counts. Non-finite values are spelled out, never clamped.
pub(crate) fn format_value(unit: GateUnit, value: f64) -> String {
    if let Some(word) = non_finite(value) {
        return match unit {
            GateUnit::Notes | GateUnit::Rules | GateUnit::Count | GateUnit::Scalar => {
                word.to_owned()
            }
            // An infinite level reads with its unit; NaN has none.
            _ if value.is_nan() => word.to_owned(),
            GateUnit::MidiPitch => word.to_owned(),
            _ => format!("{word}{}", unit_suffix(unit)),
        };
    }
    match unit {
        GateUnit::Lufs | GateUnit::Lu | GateUnit::DbTp | GateUnit::Db => {
            format!("{value:.2}{}", unit_suffix(unit))
        }
        GateUnit::Seconds => format!("{} s", trimmed(value, 3)),
        GateUnit::MidiPitch => match pitch_name(value) {
            Some(name) => format!("{name} (MIDI {})", trimmed(value, 0)),
            None => format!("MIDI {}", trimmed(value, 2)),
        },
        GateUnit::Notes => counted(value.max(0.0) as usize, "note"),
        GateUnit::Rules => counted(value.max(0.0) as usize, "rule"),
        GateUnit::Count => trimmed(value, 3),
        GateUnit::Scalar => trimmed(value, 6),
    }
}

/// A signed change in `unit` (baseline deltas).
pub(crate) fn format_delta(unit: GateUnit, delta: f64) -> String {
    if let Some(word) = non_finite(delta) {
        return word.to_owned();
    }
    match unit {
        GateUnit::Lufs | GateUnit::Lu | GateUnit::DbTp | GateUnit::Db => {
            // A loudness difference is in LU, whatever the absolute scale.
            let suffix = match unit {
                GateUnit::Lufs => " LU",
                other => unit_suffix(other),
            };
            format!("{delta:+.2}{suffix}")
        }
        other => format!(
            "{}{}{}",
            if delta >= 0.0 { "+" } else { "" },
            trimmed(delta, 3),
            match other {
                GateUnit::MidiPitch => " st",
                GateUnit::Seconds => " s",
                _ => "",
            }
        ),
    }
}

fn op_text(op: GateCompareOp) -> &'static str {
    match op {
        GateCompareOp::Eq => "==",
        GateCompareOp::NotEq => "!=",
        GateCompareOp::Lt => "<",
        GateCompareOp::LtEq => "<=",
        GateCompareOp::Gt => ">",
        GateCompareOp::GtEq => ">=",
    }
}

/// The bound written on each check rule, by the rule's source location, so
/// a limit prints as written (`< x`, `> x`, `a .. b`) rather than as the one
/// number a [`GateMetric`] carries.
#[derive(Default)]
pub(crate) struct RuleBounds(Vec<(SourceLocation, GateBound)>);

impl RuleBounds {
    pub(crate) fn of(topology: &SessionTopology) -> Self {
        let mut bounds = Vec::new();
        for decl in &topology.gates {
            for (rule, location) in decl.rules.iter().zip(&decl.rule_locations) {
                if let Some(bound) = rule_bound(rule) {
                    bounds.push((location.clone(), bound));
                }
            }
        }
        Self(bounds)
    }

    /// The bound of the rule that produced `m`, when `m` is located at one.
    fn of_metric(&self, m: &GateMetric) -> Option<GateBound> {
        let location = m.location.as_ref()?;
        self.0
            .iter()
            .find(|(at, _)| at == location)
            .map(|(_, bound)| *bound)
    }

    /// The limit of `m` in `unit`: the written bound when it is known,
    /// otherwise the metric's threshold.
    fn limit(&self, m: &GateMetric, unit: GateUnit) -> Option<String> {
        match self.of_metric(m) {
            Some(bound) => Some(format_bound(unit, bound)),
            None => m.threshold.map(|t| format_value(unit, t)),
        }
    }
}

fn rule_bound(rule: &GateRule) -> Option<GateBound> {
    match rule {
        GateRule::PitchRange { bound }
        | GateRule::Lufs { bound, .. }
        | GateRule::Lra { bound, .. }
        | GateRule::TruePeak { bound, .. }
        | GateRule::CrestFactor { bound, .. }
        | GateRule::LtasBand { bound, .. }
        | GateRule::MidSideRatio { bound, .. }
        | GateRule::SubMonoCorr { bound, .. }
        | GateRule::StemNull { bound, .. } => Some(*bound),
        GateRule::Prosody { .. }
        | GateRule::SampleOverrun
        | GateRule::Monophonic { .. }
        | GateRule::ZoneCoverage => None,
    }
}

/// A bound as written, in `unit`: `< x`, `<= x`, `> x`, `>= x` or `a .. b`.
pub(crate) fn format_bound(unit: GateUnit, bound: GateBound) -> String {
    match bound {
        GateBound::Ceiling { max, inclusive } => {
            format!(
                "{} {}",
                if inclusive { "<=" } else { "<" },
                format_value(unit, max)
            )
        }
        GateBound::Floor { min, inclusive } => {
            format!(
                "{} {}",
                if inclusive { ">=" } else { ">" },
                format_value(unit, min)
            )
        }
        GateBound::Window { min, max } => {
            format!("{} .. {}", format_value(unit, min), format_value(unit, max))
        }
    }
}

fn unevaluated_reason(reason: GateUnevaluated) -> std::borrow::Cow<'static, str> {
    let text = match reason {
        GateUnevaluated::UnknownTarget => "the target is not a part, track, bus, or `master`",
        GateUnevaluated::NoBoundPart => "the target has no part bound to it",
        GateUnevaluated::PartNotOnOneTrack => "the part does not play on exactly one track",
        GateUnevaluated::NotRendered => "no audio was rendered for the target",
        GateUnevaluated::InvalidAudio => {
            "the render is empty, holds non-finite samples, or has channels of different lengths"
        }
        GateUnevaluated::NotFinite => "the measurement is not a finite number",
        GateUnevaluated::NoReference => {
            "no reference WAV was given; pass `--reference <target>=<file.wav>`"
        }
        GateUnevaluated::NotZoneSampler => "the target has no `sampler.zones` instrument",
        GateUnevaluated::SampleUnreadable => "the length of a zone's sample could not be read",
        GateUnevaluated::NoNotes => "the target part has no notes",
        GateUnevaluated::ReferenceLengthMismatch {
            rendered_frames,
            reference_frames,
        } => {
            return format!(
                "the reference is {reference_frames} frames long, but the render is {rendered_frames} frames; render both the same way with the same tail"
            )
            .into();
        }
    };
    text.into()
}

/// One `level[check:<gate>]: ...` report entry for a warning or failure,
/// with its typed detail and the location of the rule that produced it.
pub(crate) fn metric_report(m: &GateMetric, bounds: &RuleBounds) -> String {
    let level = if m.severity == GateSeverity::Fail {
        "error"
    } else {
        "warning"
    };
    let section = m
        .section
        .as_deref()
        .map(|s| format!(" in section `{s}`"))
        .unwrap_or_default();
    let unit = metric_unit(m);
    let mut extra = Vec::new();
    let head = match &m.detail {
        Some(GateDetail::Assertion {
            message,
            comparison,
        }) => {
            let what = message.as_deref().unwrap_or("assertion failed");
            match comparison {
                Some(c) => format!("{what}: `{} {} {}` is false", c.lhs, op_text(c.op), c.rhs),
                None => format!("{what}: the `check` expression is false"),
            }
        }
        Some(GateDetail::Unevaluated(reason)) if m.gate_id == "target.unresolved" => format!(
            "target `{}`{section}: {} not checked: {}",
            m.target,
            format_value(unit, m.value),
            unevaluated_reason(*reason)
        ),
        Some(GateDetail::Unevaluated(GateUnevaluated::NotFinite)) => format!(
            "target `{}`{section}: measured {}: {}",
            m.target,
            format_value(unit, m.value),
            unevaluated_reason(GateUnevaluated::NotFinite)
        ),
        Some(GateDetail::Unevaluated(reason)) => format!(
            "target `{}`{section}: not checked: {}",
            m.target,
            unevaluated_reason(*reason)
        ),
        detail => {
            if let Some(GateDetail::Notes(notes)) = detail {
                for n in notes {
                    let pitch = pitch_name(n.pitch_midi)
                        .unwrap_or_else(|| format!("MIDI {}", trimmed(n.pitch_midi, 2)));
                    extra.push(format!(
                        "  = note at beat {}: {pitch}, velocity {}",
                        trimmed(n.tick.0 as f64 / CANONICAL_PPQ as f64, 3),
                        trimmed(f64::from(n.velocity), 2)
                    ));
                }
            }
            let verdict = if m.severity == GateSeverity::Fail {
                "failed"
            } else {
                "warns"
            };
            match bounds.limit(m, unit) {
                Some(limit) => format!(
                    "target `{}`{section} {verdict}: value {}, limit {limit}",
                    m.target,
                    format_value(unit, m.value),
                ),
                None => format!(
                    "target `{}`{section} {verdict}: value {}",
                    m.target,
                    format_value(unit, m.value)
                ),
            }
        }
    };
    let mut out = format!("{level}[check:{}]: {head}", m.gate_id);
    if m.status() == GateStatus::Unverified {
        out.push_str(" (unverified)");
    }
    if let Some(loc) = &m.location {
        out.push('\n');
        out.push_str(render_location(&loc.file, loc.span).trim_end());
    }
    for line in extra {
        out.push('\n');
        out.push_str(&line);
    }
    out
}

/// The `| Status | Target | Check | Value | Delta | Threshold |` report of
/// an acoustic check run, values in their units.
pub(crate) fn metrics_table(
    metrics: &[GateMetric],
    bounds: &RuleBounds,
    piece: &str,
    section: Option<&str>,
) -> String {
    let mut table = format!(
        "check report: {piece} (section: {})\n",
        section.unwrap_or("full")
    );
    table.push_str("| Status | Target | Check | Value | Delta | Threshold |\n");
    table.push_str("| --- | --- | --- | --- | --- | --- |\n");
    let mut ordered: Vec<_> = metrics.iter().collect();
    ordered.sort_by_key(|m| m.status());
    for &m in &ordered {
        let badge = match m.status() {
            GateStatus::Passed => "PASS",
            GateStatus::Measured => "MEASURED",
            GateStatus::Warned => "WARN",
            GateStatus::Unverified => "UNVERIFIED",
            GateStatus::Failed => "FAIL",
        };
        let unit = metric_unit(m);
        let delta = m
            .baseline_delta
            .map_or_else(|| "-".to_owned(), |d| format_delta(unit, d));
        let threshold = bounds.limit(m, unit).unwrap_or_else(|| "-".to_owned());
        // A rule that measured nothing has no value to show.
        let value = match m.detail {
            Some(GateDetail::Unevaluated(reason)) if reason != GateUnevaluated::NotFinite => {
                "-".to_owned()
            }
            _ => format_value(unit, m.value),
        };
        table.push_str(&format!(
            "| {badge:<4} | {} | {} | {value} | {delta} | {threshold} |\n",
            m.target,
            muz_gates::metric_label(m),
        ));
    }
    // Then why each warning or failure that carries a reason happened.
    for m in ordered.into_iter().filter(|m| {
        matches!(m.severity, GateSeverity::Warn | GateSeverity::Fail) && m.detail.is_some()
    }) {
        table.push_str(&metric_report(m, bounds));
        table.push('\n');
    }
    table.trim_end().to_owned()
}

/// Collapse only identical source pairs in the same part and section.
/// The first event supplies the excerpt and the example note count.
pub(crate) fn group_performance(events: &[muz_perform::PerformanceEvent]) -> Vec<Diagnostic> {
    let mut groups = std::collections::HashMap::new();
    let mut rendered = Vec::new();
    for event in events {
        let mut d = event.diagnostic.clone();
        if let Some(previous) = &event.previous_modifier {
            let key = (
                &event.part,
                &event.realization,
                &event.section,
                previous,
                &event.diagnostic.file,
                d.span,
            );
            let (index, count) = groups.entry(key).or_insert((rendered.len(), 0usize));
            *count += 1;
            if *index < rendered.len() {
                continue;
            }
            if let Some(section) = &event.section {
                d.message.push_str(&format!(" in section `{section}`"));
            }
            let (line, col, _) = source_location(&previous.file, previous.span.start as usize);
            d.message.push_str(&format!(
                ". Previous modifier at {}:{line}:{col}",
                previous.file
            ));
        }
        rendered.push(d);
    }
    for (index, count) in groups.into_values() {
        if count > 1 {
            rendered[index].message = format!(
                "{count} occurrences. First example: {}",
                rendered[index].message
            );
        }
    }
    rendered
}

/// Diagnostics are report rows only. Keep one row per event with its original
/// span, even when the text report shows one representative for a group.
pub(crate) fn diagnostic_metric(d: &Diagnostic) -> GateMetric {
    let (line, _, _) = source_location(&d.file, d.span.start as usize);
    let file = Path::new(&d.file)
        .file_name()
        .map_or_else(|| d.file.clone(), |n| n.to_string_lossy().into_owned());
    let severity = if d.severity == DiagnosticSeverity::Error {
        GateSeverity::Fail
    } else {
        GateSeverity::Warn
    };
    let mut metric = GateMetric::new(
        format!("compile.{}", d.code),
        format!("{file}:{line}"),
        1.0,
        severity,
    );
    metric.threshold = Some(0.0);
    metric.location = Some(SourceLocation {
        file: d.file.clone(),
        span: d.span,
    });
    metric.detail = Some(GateDetail::Diagnostic {
        message: d.message.clone(),
        part: None,
        previous_modifier: None,
        affected_notes: None,
    });
    metric
}

pub(crate) fn performance_metric(event: muz_perform::PerformanceEvent) -> GateMetric {
    let mut row = diagnostic_metric(&event.diagnostic);
    row.section = event.section;
    row.detail = Some(GateDetail::Diagnostic {
        message: event.diagnostic.message,
        part: Some(event.part),
        previous_modifier: event.previous_modifier,
        affected_notes: event.affected_notes,
    });
    row
}

mod decode;
pub(crate) use decode::decode_rows;
#[cfg(test)]
pub(crate) use decode::metrics_from_json;

/// A number that JSON can hold, or its non-finite spelling.
struct JsonNumber(f64);

impl serde::Serialize for JsonNumber {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match non_finite(self.0) {
            Some(word) => serializer.serialize_str(word),
            None => serializer.serialize_f64(self.0),
        }
    }
}

/// A [`GateMetric`] in its own field order, with [`JsonNumber`]s.
#[derive(serde::Serialize)]
pub(crate) struct MetricRow<'a> {
    gate_id: &'a str,
    target: &'a str,
    section: &'a Option<String>,
    value: JsonNumber,
    baseline_delta: Option<JsonNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    analysis: Option<&'a GateAnalysis>,
    threshold: Option<JsonNumber>,
    severity: GateSeverity,
    status: GateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<&'a SourceLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a GateDetail>,
}

impl<'a> From<&'a GateMetric> for MetricRow<'a> {
    fn from(m: &'a GateMetric) -> Self {
        // Destructured without `..`, so a new field cannot be left out silently.
        let GateMetric {
            gate_id,
            target,
            section,
            value,
            baseline_delta,
            analysis,
            threshold,
            severity,
            location,
            detail,
        } = m;
        Self {
            gate_id,
            target,
            section,
            value: JsonNumber(*value),
            baseline_delta: baseline_delta.map(JsonNumber),
            analysis: analysis.as_ref(),
            threshold: threshold.map(JsonNumber),
            severity: *severity,
            status: m.status(),
            location: location.as_ref(),
            detail: detail.as_ref(),
        }
    }
}

/// `metrics` as a pretty-printed JSON array, fields in [`GateMetric`] order.
/// A non-finite `value`, `threshold` or `baseline_delta` is written as the
/// string `"NaN"`, `"+inf"` or `"-inf"` (JSON has no such numbers), never
/// clamped or dropped.
pub(crate) fn metrics_json_string(metrics: &[GateMetric]) -> Result<String> {
    let rows: Vec<MetricRow<'_>> = metrics.iter().map(MetricRow::from).collect();
    Ok(serde_json::to_string_pretty(&rows)?)
}

/// Parses a `--reference TARGET=WAV` argument.
pub(crate) fn parse_reference_spec(spec: &str) -> Result<(String, PathBuf)> {
    match spec.split_once('=') {
        Some((target, path)) if !target.trim().is_empty() && !path.trim().is_empty() => {
            Ok((target.trim().to_owned(), PathBuf::from(path)))
        }
        _ => Err(usage(format!(
            "`--reference {spec}`: expected `<target>=<file.wav>`"
        ))),
    }
}

/// Reads the `stem_null` reference recordings, keyed by check target. A
/// target with no `stem_null` rule, a second reference for one target, a
/// file that cannot be read or a sample rate other than `sample_rate` is an
/// error: a reference is never silently left unused.
pub(crate) fn load_references(
    specs: &[(String, PathBuf)],
    topo: &SessionTopology,
    capture: &muz_gates::AcousticCapture,
    sample_rate: u32,
) -> Result<BTreeMap<String, StereoSignal>> {
    let mut out = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    for (target, path) in specs {
        let declared = topo.gates.iter().any(|decl| {
            decl.target == *target
                && decl
                    .rules
                    .iter()
                    .any(|r| matches!(r, GateRule::StemNull { .. }))
        });
        if !declared {
            return Err(usage(format!(
                "`--reference {target}=...`: no `stem_null` rule is declared on `{target}`"
            )));
        }
        if !seen.insert(target) {
            return Err(usage(format!(
                "`--reference {target}=...` is given more than once"
            )));
        }
        if !capture.references.contains(target) {
            continue;
        }
        let signal = read_wav_stereo(path, sample_rate).with_context(|| {
            format!("failed reading `stem_null` reference `{}`", path.display())
        })?;
        out.insert(target.clone(), signal);
    }
    Ok(out)
}

/// A mono or stereo WAV file as two channels of `f32` samples.
fn read_wav_stereo(path: &Path, sample_rate: u32) -> Result<StereoSignal> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    if spec.sample_rate != sample_rate {
        bail!(
            "reference sample rate is {} Hz, expected {sample_rate} Hz",
            spec.sample_rate
        );
    }
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = 2f32.powi(i32::from(spec.bits_per_sample) - 1);
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 / scale))
                .collect::<Result<_, _>>()?
        }
    };
    match spec.channels {
        1 => Ok((samples.clone(), samples)),
        2 => Ok(samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|f| (f[0], f[1]))
            .unzip()),
        n => bail!("reference has {n} channels; expected mono (1) or stereo (2)"),
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod W_cli_check_tests {
    use super::*;

    #[test]
    fn group_only_repeated_pairs_in_the_same_source_part_and_section() {
        let ws = muz_score::compile_source_str(
            "v.mz",
            r#"
piece example
form a:1 b:1
part lead : Poly with vibrato(rate = 5Hz, depth = 20c), vibrato(rate = 6Hz, depth = 30c)
part lead in a : Poly { score { | c4:w | } }
part lead in b : Poly { score { | d4:w | } }
"#,
        )
        .unwrap();
        let mut events = muz_perform::performance_events(&ws);
        assert_eq!(events.len(), 2);
        let repeated = || muz_perform::performance_events(&ws).remove(0);
        events.push(repeated());
        let mut part = repeated();
        part.part = "other".into();
        events.push(part);
        let mut other = repeated();
        other.previous_modifier.as_mut().unwrap().span.start += 1;
        events.push(other);
        let mut source = repeated();
        source.diagnostic.file = "other.mz".into();
        events.push(source);
        let shown = group_performance(&events);
        assert_eq!(shown.len(), 5);
        assert!(shown[0].message.contains("2 occurrences"));
        assert!(shown[0].message.contains("a#1"));
        assert!(shown[1].message.contains("b#1"));
        let rows: Vec<_> = events.into_iter().map(performance_metric).collect();
        let text = metrics_json_string(&rows).unwrap();
        assert_eq!(metrics_from_json(&text).unwrap(), rows);
        assert_eq!(text.matches("compile.W0370").count(), 6);
    }

    #[test]
    fn non_finite_numbers_survive_a_json_round_trip() {
        let mut m = GateMetric::new(
            "telemetry.mid_side_db",
            "master",
            f64::NAN,
            GateSeverity::Info,
        );
        m.threshold = Some(f64::INFINITY);
        m.baseline_delta = Some(f64::NEG_INFINITY);
        let finite = GateMetric::new("lufs", "master", -14.5, GateSeverity::Pass);
        let text = metrics_json_string(&[m, finite.clone()]).unwrap();
        assert!(text.contains("\"value\": \"NaN\""), "{text}");
        assert!(text.contains("\"threshold\": \"+inf\""), "{text}");
        assert!(text.contains("\"baseline_delta\": \"-inf\""), "{text}");
        let back = metrics_from_json(&text).unwrap();
        assert!(back[0].value.is_nan());
        assert_eq!(back[0].threshold, Some(f64::INFINITY));
        assert_eq!(back[0].baseline_delta, Some(f64::NEG_INFINITY));
        assert_eq!(back[1], finite);
        assert!(metrics_from_json(r#"[{"gate_id": "x", "value": "loud"}]"#).is_err());
    }

    #[test]
    fn values_read_in_their_units() {
        assert_eq!(format_value(GateUnit::Lu, 6.0), "6.00 LU");
        assert_eq!(format_value(GateUnit::Seconds, 0.015625), "0.016 s");
        assert_eq!(format_value(GateUnit::MidiPitch, 61.0), "C#4 (MIDI 61)");
        assert_eq!(format_value(GateUnit::Notes, 1.0), "1 note");
        assert_eq!(format_value(GateUnit::Db, f64::INFINITY), "+inf dB");
        assert_eq!(format_value(GateUnit::Db, f64::NAN), "NaN");
        assert_eq!(format_delta(GateUnit::Lufs, -0.5), "-0.50 LU");
    }

    #[test]
    fn limits_print_as_written_on_the_rule() {
        let ceiling = GateBound::Ceiling {
            max: -1.0,
            inclusive: false,
        };
        let floor = GateBound::Floor {
            min: 6.0,
            inclusive: true,
        };
        let window = GateBound::Window { min: 6.0, max: 9.0 };
        assert_eq!(format_bound(GateUnit::DbTp, ceiling), "< -1.00 dBTP");
        assert_eq!(format_bound(GateUnit::Lu, floor), ">= 6.00 LU");
        assert_eq!(format_bound(GateUnit::Lu, window), "6.00 LU .. 9.00 LU");

        // Looked up by the rule's location; a metric located elsewhere
        // keeps its threshold.
        let at = |start| SourceLocation {
            file: "a.mz".to_owned(),
            span: muz_types::ByteSpan {
                start,
                end: start + 4,
            },
        };
        let mut decl = muz_types::GateDecl::new(
            "master",
            vec![GateRule::Lra {
                bound: window,
                scope: Default::default(),
            }],
        );
        decl.rule_locations = vec![at(10)];
        let topology = SessionTopology {
            gates: vec![decl],
            ..Default::default()
        };
        let bounds = RuleBounds::of(&topology);
        let mut m = GateMetric::new("lra", "master", 2.0, GateSeverity::Fail);
        m.threshold = Some(6.0);
        m.location = Some(at(10));
        assert_eq!(
            bounds.limit(&m, GateUnit::Lu).as_deref(),
            Some("6.00 LU .. 9.00 LU")
        );
        m.location = Some(at(20));
        assert_eq!(bounds.limit(&m, GateUnit::Lu).as_deref(), Some("6.00 LU"));
    }
}
