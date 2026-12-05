use crate::metric;
use muz_perform::PerformedTone;
use muz_score::PartScore;
use muz_types::{
    CANONICAL_PPQ, FormSpine, GateBound, GateDetail, GateMetric, GateNote, GateSeverity,
    GateUnevaluated, ScoreTick,
};

use muz_score::pronunciation;
pub use muz_score::pronunciation::{WordSyllable, lookup_word_phones, word_syllables};

const BREATH_S: f64 = 0.15;
const CLUSTER_MIN_S: f64 = 0.09;
// Stabilize threshold comparisons after subtracting absolute performed times.
const TIME_EPSILON_S: f64 = 1e-9;


fn rest_before(release: f64, onset: f64) -> bool {
    onset - release >= BREATH_S - TIME_EPSILON_S
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MeterPosition {
    Downbeat,
    Beat,
    Offbeat,
}

fn meter_position(spine: &FormSpine, part_id: &str, tick: ScoreTick) -> Option<MeterPosition> {
    use MeterPosition::*;

    let section = spine
        .sections
        .iter()
        .find(|section| section.span.start <= tick && tick < section.span.end)?;
    let meter = spine.meter_at(part_id, tick)?;
    if meter.unit == 0 || meter.beats == 0 {
        return None;
    }
    // Scale ticks rather than rounding beat durations for unusual denominators.
    let units = i128::from(tick.0) - i128::from(section.span.start.0);
    let units = units * i128::from(meter.unit);
    let pulse = i128::from(4 * CANONICAL_PPQ);
    let compound = meter.unit >= 8 && meter.beats > 3 && meter.beats % 3 == 0;
    let beat = if compound { 3 * pulse } else { pulse };
    if units % (pulse * i128::from(meter.beats)) == 0 {
        Some(Downbeat)
    } else if units % beat == 0 {
        Some(Beat)
    } else {
        Some(Offbeat)
    }
}

fn longest_phrase(tones: impl Iterator<Item = (f64, f64)>) -> f64 {
    let mut sung: Vec<_> = tones.filter(|(onset, release)| onset < release).collect();
    sung.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut longest: f64 = 0.0;
    let mut start = 0.0;
    let mut end = f64::NEG_INFINITY;
    for (onset, release) in sung {
        if rest_before(end, onset) {
            start = onset;
        }
        end = end.max(release);
        longest = longest.max(end - start);
    }
    longest
}

fn strip_stress(phone: &str) -> &str {
    phone.trim_end_matches(|c: char| matches!(c, '0'..='2'))
}

fn vowel_matches(phone: &str, nucleus: &str) -> bool {
    phone == nucleus || strip_stress(phone) == strip_stress(nucleus)
}

/// Resolves per-syllable lexical stress (`0`, `1`, `2`) in order:
/// 1. Explicit CMUdict stress digit already present on `SyllableSpan::nucleus_vowel`.
/// 2. Embedded CMUdict / spelling-fallback lookup on hyphen-rejoined `SyllableSpan::text`.
fn resolve_syllable_stresses(syllables: &[&muz_score::SyllableSpan]) -> Vec<Option<u8>> {
    let mut stresses: Vec<Option<u8>> = syllables
        .iter()
        .map(|s| pronunciation::stress(&s.nucleus_vowel))
        .collect();

    let mut i = 0;
    while i < syllables.len() {
        let start = i;
        let mut word = String::new();
        loop {
            let text = syllables[i].text.trim();
            let continues = text.ends_with('-');
            word.push_str(text.trim_end_matches('-'));
            i += 1;
            if !continues || i >= syllables.len() {
                break;
            }
        }
        let group_len = i - start;
        if stresses[start..i].iter().all(Option::is_some) {
            continue;
        }
        if !word.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        let ws = pronunciation::word_syllables(&word);
        if ws.len() == group_len {
            for (offset, (_, _, _, stress)) in ws.into_iter().enumerate() {
                stresses[start + offset].get_or_insert(stress);
            }
        } else if group_len == 1 {
            if let Some(&(_, _, _, stress)) = ws.first() {
                stresses[start].get_or_insert(stress);
            }
        } else if !ws.is_empty() {
            for offset in 0..group_len {
                let idx = (offset * ws.len()) / group_len;
                stresses[start + offset].get_or_insert(ws[idx].3);
            }
        }
    }

    stresses
}

/// Check lyric-covered performed tones against breath, meter and articulation limits.
pub fn check_part_prosody(
    part: &PartScore,
    tones: &[PerformedTone],
    spine: &FormSpine,
    max_phrase_s: f64,
) -> Vec<GateMetric> {
    use GateSeverity::*;
    use MeterPosition::*;

    let mut ordered: Vec<_> = tones.iter().collect();
    ordered.sort_by(|a, b| {
        a.tick_span
            .start
            .cmp(&b.tick_span.start)
            .then_with(|| a.onset.0.total_cmp(&b.onset.0))
    });
    let mut sung = vec![false; ordered.len()];
    let mut syllables: Vec<_> = part.syllables.iter().collect();
    syllables.sort_by_key(|syllable| syllable.span.start);
    let resolved_stresses = resolve_syllable_stresses(&syllables);
    let mut shortest_cluster: Option<f64> = None;
    let mut misplaced_codas = 0;
    let mut inversions = 0_u32;
    let mut compared_stress = false;
    let mut previous = None;

    for (syllable, stress) in syllables.into_iter().zip(resolved_stresses) {
        let start = ordered.partition_point(|tone| tone.tick_span.start < syllable.span.start);
        let end = ordered.partition_point(|tone| tone.tick_span.start < syllable.span.end);
        if end <= start {
            previous = None;
            continue;
        }
        let covered = &ordered[start..end];
        sung[start..end].fill(true);
        let mut coda_valid = true;
        let mut release = f64::NEG_INFINITY;
        let release_phones = syllable.release_phones();
        for (index, tone) in covered.iter().enumerate() {
            release = release.max(tone.release.0);
            let nucleus = tone
                .phones
                .iter()
                .position(|phone| vowel_matches(phone, &syllable.nucleus_vowel));
            let (expected_onset, expected_coda) = (
                if index == 0 {
                    syllable.onset_consonants.as_slice()
                } else {
                    &[]
                },
                if index + 1 == covered.len() {
                    release_phones.as_slice()
                } else {
                    &[]
                },
            );
            if let Some(nucleus) = nucleus {
                coda_valid &= tone.phones[nucleus + 1..] == *expected_coda;
            } else if !expected_coda.is_empty() || !tone.phones.is_empty() {
                coda_valid = false;
            }

            let consonants = nucleus.map_or(expected_onset.len() + expected_coda.len(), |_| {
                tone.phones.len() - 1
            });
            if consonants >= 3 {
                let duration = (tone.release.0 - tone.onset.0).max(0.0);
                shortest_cluster = Some(shortest_cluster.map_or(duration, |old| old.min(duration)));
            }
        }
        misplaced_codas += usize::from(!coda_valid);

        // Compare adjacent stress-tagged syllables within a breath group against meter.
        let position = meter_position(spine, &part.part_id, covered[0].tick_span.start);
        let current = stress.zip(position);
        if let (Some((prior, prior_release)), Some(this)) = (previous, current)
            && !rest_before(prior_release, covered[0].onset.0)
        {
            compared_stress = true;
            if matches!(
                (prior, this),
                ((0, Downbeat), (1, Offbeat)) | ((1, Offbeat), (0, Downbeat))
            ) {
                inversions += 1;
            }
        }
        previous = current.map(|this| (this, release));
    }

    let phrase = longest_phrase(
        ordered
            .iter()
            .zip(sung)
            .filter(|(tone, covered)| *covered || !tone.phones.is_empty())
            .map(|(tone, _)| (tone.onset.0, tone.release.0)),
    );
    let target = &part.part_id;
    let cluster_severity = match shortest_cluster {
        Some(value) if value < CLUSTER_MIN_S - TIME_EPSILON_S => Warn,
        _ => Pass,
    };
    vec![
        metric(
            "prosody.max_phrase",
            target,
            None,
            phrase,
            Some(max_phrase_s),
            if phrase > max_phrase_s + TIME_EPSILON_S {
                Fail
            } else {
                Pass
            },
        ),
        metric(
            "prosody.stress_meter",
            target,
            None,
            f64::from(inversions),
            Some(0.0),
            if inversions > 0 {
                Warn
            } else if compared_stress {
                Pass
            } else {
                Info
            },
        ),
        metric(
            "prosody.consonant_cluster",
            target,
            None,
            shortest_cluster.unwrap_or(CLUSTER_MIN_S),
            Some(CLUSTER_MIN_S),
            cluster_severity,
        ),
        metric(
            "prosody.syllable_coda",
            target,
            None,
            misplaced_codas as f64,
            Some(0.0),
            if misplaced_codas > 0 { Fail } else { Pass },
        ),
    ]
}

/// Report the performed pitch nearest to or furthest beyond the bound, with the
/// limit it is measured against. A part with no notes cannot be judged and
/// reports a warning.
pub fn check_pitch_range(target: &str, tones: &[PerformedTone], bound: &GateBound) -> GateMetric {
    let worst = tones.iter().min_by(|a, b| {
        let key = |tone: &PerformedTone| {
            (
                bound.admits(tone.pitch_midi),
                bound.margin(tone.pitch_midi),
            )
        };
        let (a, b) = (key(a), key(b));
        a.0.cmp(&b.0).then(a.1.total_cmp(&b.1))
    });
    let Some(worst) = worst else {
        let mut empty = metric("range", target, None, 0.0, None, GateSeverity::Warn);
        empty.detail = Some(GateDetail::Unevaluated(GateUnevaluated::NoNotes));
        return empty;
    };
    let mut result = crate::bound_metric("range", target, None, worst.pitch_midi, bound);
    if result.severity == GateSeverity::Fail {
        result.detail = Some(GateDetail::Notes(vec![GateNote {
            tick: worst.tick_span.start,
            pitch_midi: worst.pitch_midi,
            velocity: worst.velocity,
        }]));
    }
    result
}
