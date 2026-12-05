//! Layer `P` (`muz-perform`): lowers `PartScore` + `FormSpine` into continuous
//! `PerformedTone` and sample-accurate `GestureEvent` streams via bounded-radius
//! performance functions and deterministic polyphonic voice allocation.

use muz_score::{PartScore, ScoreEvent, resolve_pitch};
use muz_types::{DefId, FormSpine, ScoreTick, Seconds, StrumDirection, TickSpan, TieFrom};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerformedTone {
    pub tone_id: DefId,
    pub voicing_id: DefId,
    pub tick_span: TickSpan,
    pub onset: Seconds,
    pub release: Seconds,
    pub pitch_midi: f64,
    pub velocity: f32,
    pub tie_from: Option<TieFrom>,
    pub phones: Vec<String>,
    #[serde(default)]
    pub lyric: String,
}

pub fn lower_part(part: &PartScore, spine: &FormSpine) -> Result<Vec<PerformedTone>, &'static str> {
    let mut tones_out = Vec::new();
    for ev in &part.events {
        match ev {
            ScoreEvent::Voicing {
                voicing_id,
                at,
                dur,
                tones,
                strum,
                gate,
            } => {
                let base_onset = spine.ticks_to_seconds(*at);
                let gated_end = ScoreTick(at.0 + ((dur.0 as f64) * (*gate as f64)).round() as i64);
                let base_release = spine.ticks_to_seconds(gated_end);
                let full_end = at.checked_add(*dur)?;

                let mut resolved = Vec::with_capacity(tones.len());
                for t in tones {
                    resolved.push((
                        t.clone(),
                        resolve_pitch(&t.pitch, &part.part_id, *at, spine)?,
                    ));
                }
                resolved.sort_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((StrumDirection::Up, _)) = strum {
                    resolved.reverse();
                }
                let step_s = strum.map_or(0.0, |(_, s)| s.0);
                for (rank, (t, pitch_midi)) in resolved.into_iter().enumerate() {
                    tones_out.push(PerformedTone {
                        tone_id: t.id,
                        voicing_id: *voicing_id,
                        tick_span: TickSpan {
                            start: *at,
                            end: full_end,
                        },
                        onset: Seconds(base_onset.0 + rank as f64 * step_s),
                        release: base_release,
                        pitch_midi,
                        velocity: t.velocity,
                        tie_from: t.tie_from,
                        phones: Vec::new(),
                        lyric: String::new(),
                    });
                }
            }
        }
    }

    for syl in &part.syllables {
        let covered_indices: Vec<usize> = tones_out
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.tick_span.start >= syl.span.start && t.tick_span.start < syl.span.end
            })
            .map(|(i, _)| i)
            .collect();
        let count = covered_indices.len();
        for (pos, &ti) in covered_indices.iter().enumerate() {
            let mut p = Vec::new();
            if pos == 0 {
                p.extend(syl.onset_consonants.clone());
                if !syl.text.is_empty() {
                    tones_out[ti].lyric = syl.text.clone();
                }
            }
            p.push(syl.nucleus_vowel.clone());
            if pos + 1 == count {
                p.extend(syl.coda_consonants.clone());
            }
            tones_out[ti].phones = p;
        }
    }

    Ok(tones_out)
}

/// Lowers a `PartScore` together with its [`muz_score::PartPerformanceData`] (running
/// `with humanize/swing/groove/displace/rubato/flam/roll/dynamics/pedal/releases/vibrato/slur`
/// and attaching MPE expressions, keyswitches, CCs, and pitch bends).
pub fn lower_part_performed(
    part: &PartScore,
    perf: Option<&muz_score::PartPerformanceData>,
    spine: &FormSpine,
) -> Result<PerformedPart, &'static str> {
    let mut tones = lower_part(part, spine)?;
    let (tone_meta, extra_gestures) = if let Some(p) = perf {
        let extra = apply_part_performance(&mut tones, p, spine);
        (p.tone_meta.clone(), extra)
    } else {
        (std::collections::BTreeMap::new(), Vec::new())
    };
    tones.sort_by(|a, b| a.onset.0.total_cmp(&b.onset.0));
    let allocations = allocate_voices(&tones);
    Ok(PerformedPart {
        tones,
        allocations,
        tone_meta,
        extra_gestures,
    })
}

/// Allocates polyphonic voices respecting both `voicing_id` sibling exclusion
/// (eliminating strummed poly-legato chirps) and explicit `TieFrom` edges
/// (supporting chord-to-chord string slides).
pub fn allocate_voices(tones: &[PerformedTone]) -> Vec<(u16, bool)> {
    let mut voices: Vec<(u16, DefId, DefId, f64, Seconds)> = Vec::new();
    let mut next_vid = 0_u16;
    let mut out = Vec::with_capacity(tones.len());

    for t in tones {
        if let Some(tie) = t.tie_from
            && let Some(slot) = voices.iter_mut().find(|v| v.2 == tie.prev_tone)
        {
            slot.1 = t.voicing_id;
            slot.2 = t.tone_id;
            slot.3 = t.pitch_midi;
            slot.4 = t.release;
            out.push((slot.0, true));
            continue;
        }
        if let Some(slot) = voices
            .iter_mut()
            .find(|v| v.1 != t.voicing_id && v.4.0 <= t.onset.0)
        {
            slot.1 = t.voicing_id;
            slot.2 = t.tone_id;
            slot.3 = t.pitch_midi;
            slot.4 = t.release;
            out.push((slot.0, false));
        } else {
            let vid = next_vid;
            next_vid = next_vid.saturating_add(1);
            voices.push((vid, t.voicing_id, t.tone_id, t.pitch_midi, t.release));
            out.push((vid, false));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_score::{PitchSpec, ToneAtom};
    use muz_types::{Meter, SectionSpine, TempoCurve};
    use std::collections::BTreeMap;

    #[test]
    fn strummed_chord_to_chord_slide_avoids_sibling_chirps() {
        let beat = ScoreTick::from_beats_exact(1, 1).unwrap();
        let spine = FormSpine {
            key: None,
            sections: vec![SectionSpine {
                id: "s".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(beat.0 * 4),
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
            part_id: "gtr".into(),
            events: vec![
                ScoreEvent::Voicing {
                    voicing_id: DefId(100),
                    at: ScoreTick(0),
                    dur: beat,
                    tones: vec![
                        ToneAtom {
                            id: DefId(1),
                            pitch: PitchSpec::Midi(64.0),
                            velocity: 0.8,
                            tie_from: None,
                        },
                        ToneAtom {
                            id: DefId(2),
                            pitch: PitchSpec::Midi(67.0),
                            velocity: 0.8,
                            tie_from: None,
                        },
                        ToneAtom {
                            id: DefId(3),
                            pitch: PitchSpec::Midi(71.0),
                            velocity: 0.8,
                            tie_from: None,
                        },
                    ],
                    strum: Some((StrumDirection::Down, Seconds(0.004))),
                    gate: 1.0,
                },
                ScoreEvent::Voicing {
                    voicing_id: DefId(101),
                    at: beat,
                    dur: beat,
                    tones: vec![
                        ToneAtom {
                            id: DefId(4),
                            pitch: PitchSpec::Midi(66.0),
                            velocity: 0.8,
                            tie_from: Some(TieFrom {
                                prev_tone: DefId(1),
                                glide: Seconds(0.038),
                            }),
                        },
                        ToneAtom {
                            id: DefId(5),
                            pitch: PitchSpec::Midi(69.0),
                            velocity: 0.8,
                            tie_from: Some(TieFrom {
                                prev_tone: DefId(2),
                                glide: Seconds(0.038),
                            }),
                        },
                        ToneAtom {
                            id: DefId(6),
                            pitch: PitchSpec::Midi(73.0),
                            velocity: 0.8,
                            tie_from: Some(TieFrom {
                                prev_tone: DefId(3),
                                glide: Seconds(0.038),
                            }),
                        },
                    ],
                    strum: Some((StrumDirection::Down, Seconds(0.004))),
                    gate: 0.9,
                },
            ],
            syllables: Vec::new(),
        };
        let performed = lower_part(&part, &spine).unwrap();
        let alloc = allocate_voices(&performed);
        assert_eq!(
            alloc,
            vec![
                (0, false),
                (1, false),
                (2, false),
                (0, true),
                (1, true),
                (2, true)
            ]
        );
    }
}

mod gestures;
mod program;
pub use gestures::*;
pub use program::*;
