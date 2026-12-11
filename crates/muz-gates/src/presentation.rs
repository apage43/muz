//! The unit each [`GateMetric`] value and threshold is measured in, so
//! front ends can print numbers with units instead of bare floats.

use muz_types::{AnalysisSettings, GateMetric};

/// Keep the machine-readable gate ID stable while distinguishing cutoff rules visually.
pub fn metric_label(metric: &GateMetric) -> std::borrow::Cow<'_, str> {
    if let Some(AnalysisSettings::SubMono { cutoff_hz }) =
        metric.analysis.as_ref().map(|a| &a.settings)
    {
        return format!("{}({cutoff_hz} Hz)", metric.gate_id).into();
    }
    (&metric.gate_id).into()
}

/// Unit of a metric's `value`, `threshold` and `baseline_delta`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GateUnit {
    /// Integrated loudness, LUFS.
    Lufs,
    /// Loudness range, LU.
    Lu,
    /// True peak, dBTP.
    DbTp,
    /// A level or level ratio, dB.
    Db,
    Seconds,
    /// A MIDI note number.
    MidiPitch,
    /// A count of notes.
    Notes,
    /// A count of declared rules (`target.unresolved`).
    Rules,
    /// A count of findings (stress inversions, misplaced codas).
    Count,
    /// A dimensionless number (correlation, `check <expr>` operands).
    Scalar,
}

/// The unit `metric` is measured in, from its gate id (and, for
/// `sample.overrun`, whether it measures one voice or counts notes).
pub fn metric_unit(metric: &GateMetric) -> GateUnit {
    gate_unit(&metric.gate_id, &metric.target)
}

fn gate_unit(gate_id: &str, target: &str) -> GateUnit {
    match gate_id {
        "lufs" | "telemetry.lufs" => GateUnit::Lufs,
        "lra" | "telemetry.lra" => GateUnit::Lu,
        "true_peak" | "telemetry.true_peak_dbtp" => GateUnit::DbTp,
        "crest" | "ms_ratio" | "stem_null" | "telemetry.crest_db" | "telemetry.mid_side_db" => {
            GateUnit::Db
        }
        "monophonic" => GateUnit::Seconds,
        "range" => GateUnit::MidiPitch,
        "prosody.max_phrase" | "prosody.consonant_cluster" => GateUnit::Seconds,
        "prosody.stress_meter" | "prosody.syllable_coda" => GateUnit::Count,
        // `check_voice_sample_overruns` measures seconds of one voice's
        // recording; the declared rule counts offending notes.
        "sample.overrun" if target.contains(":voice#") => GateUnit::Seconds,
        "sample.overrun" | "zone_coverage" => GateUnit::Notes,
        "target.unresolved" => GateUnit::Rules,
        id if id.starts_with("ltas.") || id.starts_with("telemetry.ltas_") => GateUnit::Db,
        id if id.starts_with("compile.") => GateUnit::Count,
        _ => GateUnit::Scalar,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::GateSeverity;

    #[test]
    fn every_measured_gate_has_its_unit() {
        let unit = |id: &str, target: &str| {
            metric_unit(&GateMetric::new(id, target, 0.0, GateSeverity::Pass))
        };
        assert_eq!(unit("lufs", "master"), GateUnit::Lufs);
        assert_eq!(unit("lra", "master"), GateUnit::Lu);
        assert_eq!(unit("telemetry.lra", "master"), GateUnit::Lu);
        assert_eq!(unit("true_peak", "master"), GateUnit::DbTp);
        assert_eq!(unit("ltas.2000-4000", "master"), GateUnit::Db);
        assert_eq!(unit("telemetry.ltas_2k_4k_db", "master"), GateUnit::Db);
        assert_eq!(unit("sub_mono_corr", "master"), GateUnit::Scalar);
        assert_eq!(unit("monophonic", "lead"), GateUnit::Seconds);
        assert_eq!(unit("range", "lead"), GateUnit::MidiPitch);
        assert_eq!(unit("sample.overrun", "lead"), GateUnit::Notes);
        assert_eq!(unit("sample.overrun", "lead:voice#0"), GateUnit::Seconds);
        assert_eq!(unit("target.unresolved", "nowhere"), GateUnit::Rules);
        assert_eq!(unit("assert", "a.mz:3"), GateUnit::Scalar);
    }
}
