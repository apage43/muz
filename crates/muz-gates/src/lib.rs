//! Deterministic static and acoustic verification gates (`muz-gates`):
//! embedded CMUdict prosody/slur alignment, variable-speed `sample.overrun`
//! pitch-integral checks, BS.1770 LUFS/LRA, 4x true-peak, 1/3-octave LTAS,
//! M/S correlation, and stem-null verification.
//!
//! Emits structured `muz_types::GateMetric` records; human presentation lives
//! in `muz-cli` and `docs/`.

pub mod acoustic;
pub mod prosody;

pub use acoustic::{AudioMeasurements, stem_null_diff_db};
pub use prosody::{check_part_prosody, check_pitch_range, lookup_word_phones, word_syllables};

use muz_perform::PerformedTone;
use muz_score::PartScore;
use muz_types::{FormSpine, GateDecl, GateMetric, GateRule, GateSeverity, Seconds, TrackBinding};
use std::collections::BTreeMap;

/// Exact variable-speed sample consumption integrating `2^((p(t) - root)/12) dt`
/// per allocated voice across glides and ties.
pub fn check_voice_sample_overruns(
    part_id: &str,
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
    root_midi: f64,
    sample_seconds: Seconds,
) -> Vec<GateMetric> {
    let mut voice_state: BTreeMap<u16, (f64, f64)> = BTreeMap::new();
    let mut metrics = Vec::new();

    for (t, &(vid, is_glide)) in tones.iter().zip(allocations) {
        let dur = (t.release.0 - t.onset.0).max(0.0);
        let rate_target = 2.0_f64.powf((t.pitch_midi - root_midi) / 12.0);
        let consumed = if is_glide {
            let (prev_consumed, prev_pitch) = voice_state
                .get(&vid)
                .copied()
                .unwrap_or((0.0, t.pitch_midi));
            let glide_s = t.tie_from.map_or(0.0, |tf| tf.glide.0).clamp(0.0, dur);
            let steady_s = dur - glide_s;
            let rate_start = 2.0_f64.powf((prev_pitch - root_midi) / 12.0);
            // Pitch is linear in semitones, so playback rate is exponential.
            let log_ratio = (t.pitch_midi - prev_pitch).abs() * std::f64::consts::LN_2 / 12.0;
            let glide_rate = if log_ratio == 0.0 {
                rate_target
            } else {
                rate_start.max(rate_target) * (-(-log_ratio).exp_m1() / log_ratio)
            };
            let glide_consumed = glide_rate * glide_s;
            prev_consumed + glide_consumed + rate_target * steady_s
        } else {
            rate_target * dur
        };
        voice_state.insert(vid, (consumed, t.pitch_midi));
        if consumed > sample_seconds.0 {
            metrics.push(GateMetric {
                gate_id: "sample.overrun".to_owned(),
                target: format!("{part_id}:voice#{vid}"),
                section: None,
                value: consumed,
                baseline_delta: None,
                threshold: Some(sample_seconds.0),
                severity: GateSeverity::Fail,
            });
        }
    }
    metrics
}

fn metric(
    gate_id: &str,
    target: &str,
    section: Option<&str>,
    value: f64,
    threshold: Option<f64>,
    severity: GateSeverity,
) -> GateMetric {
    GateMetric {
        gate_id: gate_id.to_owned(),
        target: target.to_owned(),
        section: section.map(str::to_owned),
        value,
        baseline_delta: None,
        threshold,
        severity,
    }
}

struct ThresholdCheck {
    value: f64,
    threshold: f64,
    margin: f64,
}

impl ThresholdCheck {
    fn minimum(value: f64, threshold: f64) -> Self {
        Self {
            value,
            threshold,
            margin: value - threshold,
        }
    }

    fn maximum(value: f64, threshold: f64) -> Self {
        Self {
            value,
            threshold,
            margin: threshold - value,
        }
    }

    fn into_metric(self, gate_id: &str, target: &str, section: Option<&str>) -> GateMetric {
        let severity = if self.margin.is_nan() {
            GateSeverity::Info
        } else if self.margin < 0.0 {
            GateSeverity::Fail
        } else {
            GateSeverity::Pass
        };
        metric(
            gate_id,
            target,
            section,
            self.value,
            Some(self.threshold),
            severity,
        )
    }
}

fn range_check(value: f64, min: f64, max: f64) -> ThresholdCheck {
    let lower = ThresholdCheck::minimum(value, min);
    let upper = ThresholdCheck::maximum(value, max);
    if lower.margin < upper.margin {
        lower
    } else {
        upper
    }
}

/// Checks that no two sounding notes in `target` overlap by more than `max_overlap_ticks`.
///
/// Uses `PartScore` gate-adjusted intervals when available (catching both simultaneous chords
/// and overlapping sequential notes) and falls back to `PerformedTone::tick_span` otherwise.
pub fn check_monophonic(
    target: &str,
    part: Option<&PartScore>,
    tones: &[PerformedTone],
    max_overlap_ticks: u64,
) -> GateMetric {
    let mut intervals: Vec<(i64, i64)> = Vec::new();
    if let Some(p) = part {
        for ev in &p.events {
            let muz_score::ScoreEvent::Voicing {
                at,
                dur,
                tones: ev_tones,
                gate,
                ..
            } = ev;
            let gated_dur = ((dur.0 as f64) * (*gate as f64)).round().max(1.0) as i64;
            let start = at.0;
            let end = start + gated_dur;
            for _ in ev_tones {
                intervals.push((start, end));
            }
        }
    } else {
        for t in tones {
            let start = t.tick_span.start.0;
            let end = t.tick_span.end.0.max(start);
            intervals.push((start, end));
        }
    }
    intervals.sort_unstable_by_key(|&(s, e)| (s, e));

    let mut max_overlap: u64 = 0;
    let mut active_end = i64::MIN;
    for (start, end) in intervals {
        if active_end > start {
            let overlap = (active_end.min(end) - start).max(0) as u64;
            if overlap > max_overlap {
                max_overlap = overlap;
            }
        }
        if end > active_end {
            active_end = end;
        }
    }

    let severity = if max_overlap > max_overlap_ticks {
        GateSeverity::Fail
    } else {
        GateSeverity::Pass
    };
    metric(
        "monophonic",
        target,
        None,
        max_overlap as f64,
        Some(max_overlap_ticks as f64),
        severity,
    )
}

fn is_static_rule(rule: &GateRule) -> bool {
    matches!(
        rule,
        GateRule::Prosody { .. }
            | GateRule::PitchRange { .. }
            | GateRule::Monophonic { .. }
            | GateRule::SampleOverrun
    )
}

/// Evaluate score and performance rules for the declared parts or tracks.
///
/// Resolves each `decl.target` first directly against `performed` (part id), then via
/// `tracks` (`TrackBinding::track_id` -> `TrackBinding::part_id`). Declarations with
/// static rules whose target resolves to neither a part nor a track with a bound part
/// emit a `target.unresolved` warning metric rather than silently returning no metrics.
///
/// Sample overruns require asset root and duration. Resolve those inputs before
/// calling [`check_voice_sample_overruns`].
#[allow(clippy::type_complexity)]
pub fn evaluate_static_gates_with_tracks(
    decls: &[GateDecl],
    tracks: &[TrackBinding],
    parts: &BTreeMap<String, PartScore>,
    performed: &BTreeMap<String, (Vec<PerformedTone>, Vec<(u16, bool)>)>,
    spine: &FormSpine,
) -> Vec<GateMetric> {
    let mut metrics = Vec::new();
    for decl in decls {
        if !decl.rules.iter().any(is_static_rule) {
            continue;
        }
        let resolved_part_id = if performed.contains_key(&decl.target) {
            Some(decl.target.as_str())
        } else {
            tracks
                .iter()
                .find(|t| t.track_id == decl.target)
                .and_then(|t| t.part_id.as_deref())
                .filter(|part_id| performed.contains_key(*part_id))
        };
        let Some(part_id) = resolved_part_id else {
            metrics.push(metric(
                "target.unresolved",
                &decl.target,
                None,
                1.0,
                None,
                GateSeverity::Warn,
            ));
            continue;
        };
        let (tones, _) = &performed[part_id];
        for rule in &decl.rules {
            match *rule {
                GateRule::Prosody { max_phrase_s } => {
                    if let Some(part) = parts.get(part_id) {
                        let mut prosody = check_part_prosody(part, tones, spine, max_phrase_s);
                        for m in &mut prosody {
                            m.target = decl.target.clone();
                        }
                        metrics.extend(prosody);
                    }
                }
                GateRule::PitchRange { min_midi, max_midi } => {
                    metrics.extend(check_pitch_range(&decl.target, tones, min_midi, max_midi));
                }
                GateRule::Monophonic { max_overlap_ticks } => {
                    metrics.push(check_monophonic(
                        &decl.target,
                        parts.get(part_id),
                        tones,
                        max_overlap_ticks,
                    ));
                }
                GateRule::SampleOverrun => metrics.push(metric(
                    "sample.overrun",
                    &decl.target,
                    None,
                    f64::NAN,
                    None,
                    GateSeverity::Info,
                )),
                _ => {}
            }
        }
    }
    metrics
}

/// Evaluate score and performance rules for the declared parts.
///
/// Sample overruns require asset root and duration. Resolve those inputs before
/// calling [`check_voice_sample_overruns`].
#[allow(clippy::type_complexity)]
pub fn evaluate_static_gates(
    decls: &[GateDecl],
    parts: &BTreeMap<String, PartScore>,
    performed: &BTreeMap<String, (Vec<PerformedTone>, Vec<(u16, bool)>)>,
    spine: &FormSpine,
) -> Vec<GateMetric> {
    evaluate_static_gates_with_tracks(decls, &[], parts, performed, spine)
}

/// Evaluate acoustic declarations for one rendered target and optional section.
pub fn evaluate_acoustic_gates(
    decls: &[GateDecl],
    target: &str,
    section: Option<&str>,
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
    reference_stem: Option<(&[f32], &[f32])>,
) -> Vec<GateMetric> {
    use GateRule::*;
    use ThresholdCheck as Check;

    let measurements = std::cell::OnceCell::new();
    let audio = || measurements.get_or_init(|| AudioMeasurements::new(left, right, sample_rate));
    let mut metrics = Vec::new();
    for rule in decls
        .iter()
        .filter(|decl| decl.target == target)
        .flat_map(|decl| &decl.rules)
    {
        let (id, check) = match *rule {
            LufsRange { min_lufs, max_lufs } => (
                "lufs",
                range_check(audio().integrated_lufs, min_lufs, max_lufs),
            ),
            LraMax { max_lu } => ("lra", Check::maximum(audio().lra_lu, max_lu)),
            TruePeakMax { max_dbtp } => (
                "true_peak",
                Check::maximum(audio().true_peak_dbtp, max_dbtp),
            ),
            CrestFactorMin { min_db } => ("crest", Check::minimum(audio().crest_db, min_db)),
            LtasBand {
                low_hz,
                high_hz,
                min_db,
                max_db,
            } => {
                // Include the frequency interval in the key for baseline matching.
                let id = format!("ltas.{low_hz}-{high_hz}");
                let check = range_check(audio().ltas_band_db(low_hz, high_hz), min_db, max_db);
                metrics.push(check.into_metric(&id, target, section));
                continue;
            }
            MidSideRatio { min_db, max_db } => {
                ("ms_ratio", range_check(audio().mid_side_db, min_db, max_db))
            }
            SubMonoCorr {
                cutoff_hz,
                min_corr,
            } => (
                "sub_mono_corr",
                Check::minimum(audio().sub_mono_correlation(cutoff_hz), min_corr),
            ),
            StemNull { max_diff_db } => {
                let diff = reference_stem.map_or(f64::NAN, |(ref_l, ref_r)| {
                    stem_null_diff_db(left, right, ref_l, ref_r)
                });
                ("stem_null", Check::maximum(diff, max_diff_db))
            }
            Prosody { .. } | PitchRange { .. } | SampleOverrun | Monophonic { .. } => continue,
        };
        metrics.push(check.into_metric(id, target, section));
    }
    metrics
}

pub fn attach_baseline_deltas(current: &mut [GateMetric], baseline: &[GateMetric]) {
    fn key(metric: &GateMetric) -> (&str, &str, Option<&str>) {
        (&metric.gate_id, &metric.target, metric.section.as_deref())
    }

    let mut values = BTreeMap::new();
    for metric in baseline {
        values.entry(key(metric)).or_insert(metric.value);
    }
    for metric in current {
        metric.baseline_delta = values.get(&key(metric)).map(|prior| metric.value - prior);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_perform::{allocate_voices, lower_part};
    use muz_score::{PartScore, PitchSpec, ScoreEvent, SyllableSpan, ToneAtom};
    use muz_types::{
        DefId, FormSpine, Meter, ScoreTick, SectionSpine, TempoCurve, TickSpan, TieFrom,
    };

    #[test]
    fn independent_syllable_coda_and_octave_shifted_sample_overrun() {
        let two_beats = ScoreTick::from_beats_exact(2, 1).unwrap();
        let spine = FormSpine {
            key: None,
            sections: vec![SectionSpine {
                id: "v1".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(two_beats.0 * 2),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.0),
                harmony: Vec::new(),
                meter_changes: Vec::new(),
            }],
            part_overrides: BTreeMap::new(),
            section_keys: BTreeMap::new(),
            pickup_ticks: ScoreTick::ZERO,
            tail_s: None,
        };
        let part = PartScore {
            part_id: "lead_vox".into(),
            events: vec![
                ScoreEvent::Voicing {
                    voicing_id: DefId(200),
                    at: ScoreTick(0),
                    dur: two_beats,
                    tones: vec![ToneAtom {
                        id: DefId(10),
                        pitch: PitchSpec::Midi(76.0),
                        velocity: 0.85,
                        tie_from: None,
                    }],
                    strum: None,
                    gate: 1.0,
                },
                ScoreEvent::Voicing {
                    voicing_id: DefId(201),
                    at: two_beats,
                    dur: two_beats,
                    tones: vec![ToneAtom {
                        id: DefId(11),
                        pitch: PitchSpec::Midi(76.0),
                        velocity: 0.80,
                        tie_from: Some(TieFrom {
                            prev_tone: DefId(10),
                            glide: Seconds(0.05),
                        }),
                    }],
                    strum: None,
                    gate: 1.0,
                },
            ],
            syllables: vec![SyllableSpan {
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(two_beats.0 * 2),
                },
                text: "lied".into(),
                onset_consonants: vec!["L".into()],
                nucleus_vowel: "AY1".into(),
                coda_consonants: vec!["D".into()],
                following: Vec::new(),
            }],
        };

        let performed = lower_part(&part, &spine).unwrap();
        assert_eq!(performed[0].phones, vec!["L", "AY1"]);
        assert_eq!(performed[1].phones, vec!["AY1", "D"]);

        let alloc = allocate_voices(&performed);
        let overruns =
            check_voice_sample_overruns("lead_vox", &performed, &alloc, 64.0, Seconds(3.0));
        assert_eq!(overruns.len(), 1);
        assert!((overruns[0].value - 4.0).abs() < 1e-6);
    }
}

#[cfg(test)]
mod verification;
