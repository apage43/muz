//! Deterministic static and acoustic verification gates (`muz-gates`):
//! embedded CMUdict prosody/slur alignment, variable-speed `sample.overrun`
//! pitch-integral checks, BS.1770 LUFS/LRA, 4x true-peak, 1/3-octave LTAS,
//! M/S correlation, and stem-null verification.
//!
//! Emits structured `muz_types::GateMetric` records; human presentation lives
//! in `muz-cli` and `docs/`.

use muz_perform::PerformedTone;
use muz_types::{GateMetric, GateSeverity, Seconds};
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
            let glide_s = t.tie_from.map_or(0.0, |tf| tf.glide.0).min(dur);
            let steady_s = dur - glide_s;
            let rate_start = 2.0_f64.powf((prev_pitch - root_midi) / 12.0);
            let glide_consumed = 0.5 * (rate_start + rate_target) * glide_s;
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
            }],
            part_overrides: BTreeMap::new(),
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
                onset_consonants: vec!["L".into()],
                nucleus_vowel: "AY1".into(),
                coda_consonants: vec!["D".into()],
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
