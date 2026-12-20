//! Layer `P` (`muz-perform`): lowers `PartScore` + `FormSpine` into continuous
//! `PerformedTone` and sample-accurate `GestureEvent` streams. Every `with` modifier
//! (`gate` and `strum` included, in their written place), and the written timing of the
//! voicings, is lowered to a [`PerformProgram`]: register code with a statically bounded
//! neighbour radius over a columnar [`ToneTable`] (see [`program`] and [`builtin`]).
//! Voices are allocated deterministically.

use muz_score::{PartScore, ScoreEvent, resolve_pitch};
use muz_types::{DefId, FormSpine, Seconds, TickSpan, TieFrom};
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

/// The written tones of `part`: each voicing's tones at their written onsets, each sounding
/// for the voicing's gate of its written length. A score that cannot be lowered is
/// [`PerformError::Lower`]; a written time the performance layer refuses (one more than
/// [`MAX_PERFORMED_S`] from the start) is the error the voicing program raised.
pub fn lower_part(part: &PartScore, spine: &FormSpine) -> Result<Vec<PerformedTone>, PerformError> {
    let mut tones_out = Vec::new();
    // The written gate of each row.
    let mut gates = Vec::new();
    for ev in &part.events {
        match ev {
            ScoreEvent::Voicing {
                voicing_id,
                at,
                dur,
                tones,
                gate,
            } => {
                let full_end = at.checked_add(*dur).map_err(PerformError::Lower)?;

                let mut resolved = Vec::with_capacity(tones.len());
                for t in tones {
                    resolved.push((
                        t.clone(),
                        resolve_pitch(&t.pitch, &part.part_id, *at, spine)
                            .map_err(PerformError::Lower)?,
                    ));
                }
                resolved.sort_by(|a, b| a.1.total_cmp(&b.1));
                for (t, pitch_midi) in resolved {
                    gates.push(f64::from(*gate));
                    tones_out.push(PerformedTone {
                        tone_id: t.id,
                        voicing_id: *voicing_id,
                        tick_span: TickSpan {
                            start: *at,
                            end: full_end,
                        },
                        // Set from the written ticks by the voicing program below.
                        onset: Seconds(0.0),
                        release: Seconds(0.0),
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
    if !tones_out.is_empty() {
        let mut consts = Vec::new();
        let shape = builtin::voicing(&gates, &mut consts);
        PerformProgram::new(vec![shape], consts).execute(
            &mut tones_out,
            &PartClock::new(spine, &part.part_id),
            &mut PerformanceOutcome::default(),
        )?;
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
        // Grace notes leading in sing the onset; the text goes to the note at `text_at`.
        let text_at = syl.text_at.unwrap_or(syl.span.start);
        let text_tone = covered_indices
            .iter()
            .copied()
            .find(|&ti| tones_out[ti].tick_span.start >= text_at);
        for (pos, &ti) in covered_indices.iter().enumerate() {
            let mut p = Vec::new();
            if pos == 0 {
                p.extend(syl.onset_consonants.clone());
            }
            if Some(ti) == text_tone && !syl.text.is_empty() {
                tones_out[ti].lyric = syl.text.clone();
            }
            p.push(syl.nucleus_vowel.clone());
            if pos + 1 == count {
                p.extend(syl.release_phones());
            }
            tones_out[ti].phones = p;
        }
    }

    Ok(tones_out)
}

/// Lowers a `PartScore` together with its [`muz_score::PartPerformanceData`] (running
/// `with humanize/swing/groove/displace/rubato/flam/roll/dynamics/pedal/releases/vibrato/slur`
/// and attaching MPE expressions, keyswitches, CCs, and pitch bends).
///
/// A modifier the layer cannot honour, or a failure to lower the score, is returned as a
/// [`PerformError`]; nothing is skipped.
pub fn lower_part_performed(
    part: &PartScore,
    perf: Option<&muz_score::PartPerformanceData>,
    spine: &FormSpine,
) -> Result<PerformedPart, PerformError> {
    lower_part_performed_for(part, perf, spine, None)
}

/// Lowers a `PartScore` together with its [`muz_score::PartPerformanceData`], running
/// the phrase-bounded string performance planner when `string_target` is `Some(...)`
/// (i.e. when the track targets `synth.string_instrument`).
pub fn lower_part_performed_for(
    part: &PartScore,
    perf: Option<&muz_score::PartPerformanceData>,
    spine: &FormSpine,
    string_target: Option<StringPlanTarget>,
) -> Result<PerformedPart, PerformError> {
    realize(
        part,
        perf,
        spine,
        string_target,
        VoicePolicy::default(),
        &Default::default(),
    )
}

fn realize(
    part: &PartScore,
    perf: Option<&muz_score::PartPerformanceData>,
    spine: &FormSpine,
    string_target: Option<StringPlanTarget>,
    policy: VoicePolicy,
    markings: &std::sync::OnceLock<string_plan::Markings>,
) -> Result<PerformedPart, PerformError> {
    let mut tones = lower_part(part, spine)?;
    let suppress_pb_vib = string_target.is_some();
    let (tone_meta, outcome) = match perf {
        Some(p) => (
            p.tone_meta.clone(),
            apply_part_performance_with(&mut tones, p, &part.part_id, spine, suppress_pb_vib)?,
        ),
        None => Default::default(),
    };
    tones.sort_by(|a, b| a.onset.0.total_cmp(&b.onset.0));
    let mut warnings = outcome.warnings;
    reconcile_same_pitch_overlaps(&mut tones, &tone_meta, &mut warnings);
    // A strummed chord can release one voice early. Resolve string choices
    // once so that occupancy and phrase solving see exactly the same strokes.
    let strings = if let Some(target) = string_target {
        let parsed = markings
            .get_or_init(|| string_plan::Markings::read(&tone_meta))
            .resolve(&tones, target)
            .map_err(PerformError::StringPlan)?;
        if target.players == 1 && !outcome.strummed.is_empty() {
            string_plan::roll_stops(&mut tones, &parsed, &outcome.strummed);
        }
        Some((target, parsed))
    } else {
        None
    };
    let voices = allocate_voices_with(&tones, &policy);
    warnings.extend(past_end(&tones, spine));
    warnings.extend(
        voices
            .stolen
            .iter()
            .filter(|s| s.held)
            .map(|s| PerformWarning::VoiceStolen {
                tone_id: s.tone_id,
                by: s.by,
                at_s: s.at.0,
            }),
    );
    let mut performed = PerformedPart {
        derived_from: outcome.derived_from,
        tones,
        allocations: voices.allocations,
        stolen: voices.stolen,
        tone_meta,
        extra_gestures: outcome.extra_gestures,
        warnings,
        ..Default::default()
    };
    if let Some((target, parsed)) = strings {
        performed.string_plan = Some(
            string_plan::plan_resolved(&part.part_id, &mut performed, perf, target, spine, &parsed)
                .map_err(PerformError::StringPlan)?,
        );
    }
    Ok(performed)
}

/// Handles simultaneous same-pitch notes with differing durations in a `Poly` part:
/// - Plain doubled unisons (compatible metadata, no tie dependency, no explicit opt-out tag)
///   preserve the longer sustain by absorbing the shorter duplicate (taking the louder
///   velocity) so no premature `NoteOff` truncates the longer note on any instrument or
///   pitch-keyed plugin.
/// - Distinct-voice pairs (different articulation/expression/vocal metadata or tie edges)
///   stay voiced independently and emit [`PerformWarning::SamePitchOverlap`] unless opted
///   out via `"allow_overlap"`, `"unison"`, or `"independent"` tags.
fn reconcile_same_pitch_overlaps(
    tones: &mut Vec<PerformedTone>,
    tone_meta: &std::collections::BTreeMap<DefId, muz_score::TonePerformanceMeta>,
    warnings: &mut Vec<PerformWarning>,
) {
    const TIME_EPS: f64 = 1e-6;
    const PITCH_EPS: f64 = 1e-6;
    if tones.len() < 2 {
        return;
    }
    let tie_predecessors: std::collections::BTreeSet<DefId> = tones
        .iter()
        .filter_map(|t| t.tie_from.map(|tf| tf.prev_tone))
        .collect();
    let has_opt_out = |id: DefId| {
        tone_meta.get(&id).is_some_and(|m| {
            m.tags.iter().any(|tag| {
                matches!(
                    tag.to_ascii_lowercase().as_str(),
                    "allow_overlap" | "unison" | "independent"
                )
            })
        })
    };
    let same_voice_meta = |a: DefId, b: DefId| {
        let ma = tone_meta.get(&a);
        let mb = tone_meta.get(&b);
        match (ma, mb) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.articulation == b.articulation
                    && a.vocal == b.vocal
                    && a.express == b.express
                    && a.cc == b.cc
                    && a.bend_semitones == b.bend_semitones
                    && a.keyswitch == b.keyswitch
            }
            (Some(m), None) | (None, Some(m)) => {
                m.articulation.is_none()
                    && m.vocal.is_empty()
                    && m.express.is_empty()
                    && m.cc.is_empty()
                    && m.bend_semitones.is_none()
                    && m.keyswitch.is_none()
            }
        }
    };

    let mut drop_mask = vec![false; tones.len()];
    let mut i = 0;
    while i < tones.len() {
        let onset = tones[i].onset.0;
        let mut j = i + 1;
        while j < tones.len() && (tones[j].onset.0 - onset).abs() < TIME_EPS {
            j += 1;
        }
        if j - i >= 2 {
            for a in i..j {
                if drop_mask[a] {
                    continue;
                }
                for b in (a + 1)..j {
                    if drop_mask[b] {
                        continue;
                    }
                    if (tones[a].pitch_midi - tones[b].pitch_midi).abs() >= PITCH_EPS {
                        continue;
                    }
                    if tones[a].tick_span.start != tones[b].tick_span.start
                        || tones[a].tick_span.end == tones[b].tick_span.end
                    {
                        continue;
                    }
                    let diff = tones[a].release.0 - tones[b].release.0;
                    if diff.abs() <= TIME_EPS {
                        continue;
                    }
                    let (shorter, longer) = if diff < 0.0 { (a, b) } else { (b, a) };
                    let opt_out =
                        has_opt_out(tones[shorter].tone_id) || has_opt_out(tones[longer].tone_id);
                    let tie_bound = tones[shorter].tie_from.is_some()
                        || tie_predecessors.contains(&tones[shorter].tone_id);
                    let compatible = same_voice_meta(tones[shorter].tone_id, tones[longer].tone_id)
                        && tones[shorter].lyric == tones[longer].lyric
                        && tones[shorter].phones == tones[longer].phones;
                    if !opt_out && !tie_bound && compatible {
                        tones[longer].velocity =
                            tones[longer].velocity.max(tones[shorter].velocity);
                        drop_mask[shorter] = true;
                        if shorter == a {
                            break;
                        }
                    } else if !opt_out {
                        warnings.push(PerformWarning::SamePitchOverlap {
                            shorter_tone_id: tones[shorter].tone_id,
                            longer_tone_id: tones[longer].tone_id,
                            pitch_midi: tones[longer].pitch_midi,
                            at_s: tones[longer].onset.0,
                        });
                    }
                }
            }
        }
        i = j;
    }
    if drop_mask.iter().any(|&d| d) {
        let mut idx = 0;
        tones.retain(|_| {
            let keep = !drop_mask[idx];
            idx += 1;
            keep
        });
    }
}

/// The notes of `tones` (in onset order) that start where the render of the piece has
/// already stopped: at or after the end of the form plus its tail (the declared `tail`, or
/// [`muz_types::DEFAULT_TAIL_SECONDS`]).
fn past_end(tones: &[PerformedTone], spine: &FormSpine) -> Option<PerformWarning> {
    let form_end = spine.sections.last()?.span.end;
    let explicit = spine.tail_s.filter(|t| t.is_finite() && *t >= 0.0);
    let end_s =
        spine.ticks_to_seconds(form_end).0 + explicit.unwrap_or(muz_types::DEFAULT_TAIL_SECONDS);
    let notes: Vec<_> = tones
        .iter()
        .filter(|t| t.onset.0 >= end_s)
        .map(|t| (t.tone_id, t.pitch_midi, t.onset.0))
        .collect();
    (!notes.is_empty()).then_some(PerformWarning::PastEnd {
        notes,
        end_s,
        explicit_tail: explicit.is_some(),
    })
}

/// Performs every part of `ws` and reports, per part, what [`lower_part_performed`] refused
/// (errors) or changed without being asked (warnings). For `mz check`, which otherwise
/// sees only the written score. The message names the part. An error or warning raised in
/// a `with` clause carries the clause's file and the span of the modifier's `with` item; a
/// warning about one note otherwise points at the part name of the declaration that wrote
/// it. Anything with no source position points at the target file with an empty span.
pub fn performance_diagnostics(ws: &muz_score::CompiledWorkspace) -> Vec<muz_types::Diagnostic> {
    performance_events(ws)
        .into_iter()
        .map(|e| e.diagnostic)
        .collect()
}

/// An individual diagnostic with its musical context, before display grouping.
pub struct PerformanceEvent {
    pub realization: Option<String>,
    pub diagnostic: muz_types::Diagnostic,
    pub part: String,
    pub section: Option<String>,
    pub previous_modifier: Option<muz_types::SourceLocation>,
    pub affected_notes: Option<usize>,
}

pub fn performance_events(ws: &muz_score::CompiledWorkspace) -> Vec<PerformanceEvent> {
    planned_events(&PerformancePlan::new(ws, &ws.topology))
}

/// Diagnose every distinct audible version, including generic layers.
pub fn planned_events(plan: &PerformancePlan<'_>) -> Vec<PerformanceEvent> {
    let ws = plan.workspace();
    use muz_types::{ByteSpan, DiagCode, Diagnostic, DiagnosticSeverity};
    let target = ws.source.target_path.display().to_string();
    let diagnostic = |code: DiagCode,
                      severity,
                      (file, span): (String, ByteSpan),
                      part_id: &str,
                      message: String| {
        PerformanceEvent {
            realization: None,
            part: part_id.to_owned(),
            section: None,
            previous_modifier: None,
            affected_notes: None,
            diagnostic: Diagnostic {
                code: code.to_owned(),
                severity,
                file,
                span,
                message: format!("part `{part_id}`: {message}"),
            },
        }
    };
    let mut out = Vec::new();
    for (part_id, part) in &ws.parts {
        let perf = &part.performance;
        let layered = plan.audio(part_id).nth(1).is_some();
        for realization in plan.audio(part_id) {
            let start = out.len();
            match realization.performed() {
                Ok(performed) => out.extend(performed.warnings.iter().map(|w| {
                    let at = warning_source(w, perf)
                        .unwrap_or_else(|| (target.clone(), ByteSpan::default()));
                    let mut event = diagnostic(
                        w.code(),
                        DiagnosticSeverity::Warning,
                        at,
                        part_id,
                        w.to_string(),
                    );
                    if let PerformWarning::StackedVibrato {
                        section,
                        previous,
                        count,
                        ..
                    } = w.cause()
                    {
                        event.section = section.clone();
                        event.affected_notes = Some(*count);
                        event.previous_modifier = previous.and_then(|(scope, item)| {
                            let clause = perf.scopes.get(scope)?;
                            Some(muz_types::SourceLocation {
                                file: clause.file.clone(),
                                span: *clause.item_spans.get(item)?,
                            })
                        });
                    }
                    event
                })),
                Err(e) => {
                    let at = e
                        .written_at(perf)
                        .unwrap_or_else(|| (target.clone(), ByteSpan::default()));
                    out.push(diagnostic(
                        e.code(),
                        DiagnosticSeverity::Error,
                        at,
                        part_id,
                        e.to_string(),
                    ));
                }
            }
            if layered {
                for event in &mut out[start..] {
                    event.realization = Some(realization.name());
                    event
                        .diagnostic
                        .message
                        .push_str(&format!(" [{}]", realization.name()));
                }
            }
        }
    }
    out
}

/// Where a performance warning points: the `with` item of the modifier that raised it, or
/// the declaration that wrote the note it is about.
fn warning_source(
    warning: &PerformWarning,
    perf: &muz_score::PartPerformanceData,
) -> Option<(String, muz_types::ByteSpan)> {
    match warning {
        PerformWarning::InClause {
            scope,
            modifier: Some(m),
            ..
        } => perf
            .scopes
            .get(*scope)
            .and_then(|s| Some((s.file.clone(), *s.item_spans.get(*m)?))),
        PerformWarning::InClause { warning, .. } => warning_source(warning, perf),
        PerformWarning::ClampedAtStart { tone_id, .. }
        | PerformWarning::StringPlan { tone_id, .. }
        | PerformWarning::StackedVibrato { tone_id, .. } => {
            perf.source_of(*tone_id).map(|s| (s.file.clone(), s.span))
        }
        PerformWarning::SamePitchOverlap {
            shorter_tone_id,
            longer_tone_id,
            ..
        } => perf
            .source_of(*shorter_tone_id)
            .or_else(|| perf.source_of(*longer_tone_id))
            .map(|s| (s.file.clone(), s.span)),
        PerformWarning::VoiceStolen { tone_id, by, .. } => perf
            .source_of(*tone_id)
            .or_else(|| perf.source_of(*by))
            .map(|s| (s.file.clone(), s.span)),
        PerformWarning::PastEnd { notes, .. } => notes
            .iter()
            .find_map(|(tone_id, ..)| perf.source_of(*tone_id))
            .map(|s| (s.file.clone(), s.span)),
    }
}

/// Voice slots a part may use at once unless a caller says otherwise: the number of
/// voices the built-in instruments keep.
pub const DEFAULT_MAX_VOICES: u16 = 16;

/// How a part's tones are given voice slots.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoicePolicy {
    /// Most voice slots the part may use at once. At least one is always used.
    pub max_voices: u16,
    /// How long a slot stays busy after its note-off while the release rings out. The
    /// default is unbounded: a slot is reused only by stealing, once the cap is reached,
    /// so a release is never cut while another slot is still unused.
    pub release_tail: Seconds,
}

impl Default for VoicePolicy {
    fn default() -> Self {
        Self {
            max_voices: DEFAULT_MAX_VOICES,
            release_tail: Seconds(f64::INFINITY),
        }
    }
}

/// A tone whose voice slot was taken before its release tail had ended.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct StolenVoice {
    pub slot: u16,
    /// The tone that lost the slot.
    pub tone_id: DefId,
    /// The tone that took it.
    pub by: DefId,
    pub at: Seconds,
    /// Whether the tone was still held (before its note-off), not only ringing out.
    pub held: bool,
}

/// Result of [`allocate_voices_with`]: `(voice_slot, is_glide)` per tone, in tone order,
/// and every steal the cap forced.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VoiceAllocation {
    pub allocations: Vec<(u16, bool)>,
    pub stolen: Vec<StolenVoice>,
}

/// Allocates polyphonic voices under the default [`VoicePolicy`], respecting both
/// `voicing_id` sibling exclusion (eliminating strummed poly-legato chirps) and explicit
/// `TieFrom` edges (supporting chord-to-chord string slides).
pub fn allocate_voices(tones: &[PerformedTone]) -> Vec<(u16, bool)> {
    allocate_voices_with(tones, &VoicePolicy::default()).allocations
}

/// Allocates a voice slot for every tone, in order of onset.
///
/// A tone tied from another continues in that tone's slot. Otherwise it takes, in order:
/// the lowest slot that is free (its last note-off plus `release_tail` has passed); a new
/// slot while fewer than `max_voices` exist; or a stolen one. Stealing prefers a slot that
/// is already ringing out, the one released longest ago, and only then a held note, the
/// one that started earliest; ties go to the lowest slot. A slot sounding another tone of
/// the same voicing is stolen only when there is no other.
pub fn allocate_voices_with(tones: &[PerformedTone], policy: &VoicePolicy) -> VoiceAllocation {
    struct Slot {
        voicing: DefId,
        tone: DefId,
        onset: f64,
        release: f64,
    }
    let cap = usize::from(policy.max_voices.max(1));
    let mut slots: Vec<Slot> = Vec::new();
    let mut out = VoiceAllocation {
        allocations: Vec::with_capacity(tones.len()),
        stolen: Vec::new(),
    };

    for t in tones {
        let sounding = Slot {
            voicing: t.voicing_id,
            tone: t.tone_id,
            onset: t.onset.0,
            release: t.release.0,
        };
        if let Some(tie) = t.tie_from
            && let Some(i) = slots.iter().position(|v| v.tone == tie.prev_tone)
        {
            slots[i] = sounding;
            out.allocations.push((i as u16, true));
            continue;
        }
        let free = slots.iter().position(|v| {
            v.voicing != t.voicing_id && v.release + policy.release_tail.0 <= t.onset.0
        });
        let index = if let Some(i) = free {
            i
        } else if slots.len() < cap {
            slots.push(sounding);
            out.allocations.push((slots.len() as u16 - 1, false));
            continue;
        } else {
            // Released slots first (earliest note-off), then held ones (earliest onset).
            let rank = |v: &Slot| {
                let held = v.release > t.onset.0;
                (held, if held { v.onset } else { v.release })
            };
            let pick = |same_voicing: bool| {
                slots
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| same_voicing || v.voicing != t.voicing_id)
                    .min_by(|(_, a), (_, b)| {
                        let (ra, rb) = (rank(a), rank(b));
                        ra.0.cmp(&rb.0).then(ra.1.total_cmp(&rb.1))
                    })
                    .map(|(i, _)| i)
            };
            let i = pick(false).or_else(|| pick(true)).unwrap_or(0);
            out.stolen.push(StolenVoice {
                slot: i as u16,
                tone_id: slots[i].tone,
                by: t.tone_id,
                at: t.onset,
                held: slots[i].release > t.onset.0,
            });
            i
        };
        slots[index] = sounding;
        out.allocations.push((index as u16, false));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_score::{PitchSpec, ToneAtom};
    use muz_types::ScoreTick;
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

pub mod builtin;
mod clock;
mod gestures;
mod plan;
pub use plan::{PerformancePlan, PerformanceTarget, Realization};
pub mod program;
pub mod string_plan;
mod table;
pub use clock::*;
pub use gestures::*;
pub use program::*;
pub use string_plan::{
    ParsedStringArticulation, PlannedStringNote, StringFamilyId, StringPlanRejection,
    StringPlanReport, StringPlanTarget, StringPlanWarning, parse_string_technique,
    plan_string_performance, string_target_for_device,
};
pub use table::*;
