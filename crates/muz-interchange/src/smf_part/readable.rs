//! A conservative notation guess. Generate a common gate per section, then
//! check the actual performed result after compilation, including every tie.
use super::{Group, PartImportError, SmfNote};
use muz_score::{CompiledWorkspace, lens::NAMED_DURATIONS};
use muz_types::{CANONICAL_PPQ, ScoreTick, SectionSpine};

/// Signed deviations from the imported MIDI note, in canonical score ticks.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct NoteTiming {
    pub key: u8,
    pub start: ScoreTick,
    pub end: ScoreTick,
    pub onset_error: i64,
    pub release_error: i64,
    pub gate_percent: u8,
}

fn refusal(reason: impl Into<String>) -> PartImportError {
    PartImportError::Reconstruction {
        reason: reason.into(),
    }
}

pub(super) fn infer(
    section: &SectionSpine,
    voices: &mut [Vec<Group>],
    budget: u64,
) -> Result<u8, PartImportError> {
    // The shortest named note is a thirty-second. Snap onsets only within
    // this section. Preserve the order and grouping of attacks in each voice.
    let grid = CANONICAL_PPQ / 8;
    for group in voices.iter_mut().flatten() {
        let offset = group.at.0 - section.span.start.0;
        let snapped = section.span.start.0 + ((offset + grid / 2) / grid) * grid;
        if snapped >= section.span.end.0 || snapped.abs_diff(group.at.0) > budget {
            return Err(refusal(format!(
                "onset at tick {} cannot fit the grid within {budget} ticks",
                group.at.0
            )));
        }
        group.at = ScoreTick(snapped);
    }
    let spans = voices
        .iter()
        .flat_map(|voice| {
            voice.iter().enumerate().map(|(i, g)| {
                let stop = voice.get(i + 1).map_or(section.span.end, |next| next.at);
                (g.at.0, g.end.0, stop.0)
            })
        })
        .collect::<Vec<_>>();
    let choose = |(at, end, stop): (i64, i64, i64), gate: i64| {
        NAMED_DURATIONS
            .iter()
            .filter_map(|&(n, d, _)| {
                let len = CANONICAL_PPQ * n / d;
                (len <= stop - at).then(|| ((at + len * gate / 100).abs_diff(end), len))
            })
            .min()
    };
    // Minimize worst-case release error, preferring a larger gate on ties.
    // This keeps a held quarter from becoming a short half.
    let mut best = None;
    for gate in (1..=100).rev() {
        let limit = best.map_or(budget, |(error, _)| error);
        let worst = spans.iter().try_fold(0, |worst, &span| {
            let (error, _) = choose(span, gate)?;
            (error <= limit).then_some(worst.max(error))
        });
        if let Some(error) = worst
            && best.is_none_or(|(last, _)| error < last)
        {
            best = Some((error, gate));
            if error == 0 {
                break;
            }
        }
    }
    let Some((_, gate)) = best else {
        return Err(refusal(format!(
            "no common gate and named durations fit section `{}` within {budget} ticks",
            section.id
        )));
    };
    for (group, span) in voices.iter_mut().flatten().zip(spans) {
        let (_, len) = choose(span, gate).expect("gate fits every span");
        group.end = ScoreTick(group.at.0 + len);
    }
    Ok(gate as u8)
}

pub(super) fn measure(
    compiled: &CompiledWorkspace,
    name: &str,
    mut input: Vec<&SmfNote>,
    gates: &std::collections::BTreeMap<ScoreTick, u8>,
    budget: u64,
) -> Result<Vec<NoteTiming>, PartImportError> {
    let plan = muz_perform::PerformancePlan::new(compiled, &compiled.topology);
    let mut played = crate::notes::perform_part(&plan, name)
        .map_err(|e| refusal(e.to_string()))?
        .notes;
    if played.len() != input.len() {
        return Err(refusal(
            "reconstruction changed the number of sounding notes",
        ));
    }
    // Match by pitch and successive attacks, even when a chord's order changed.
    input.sort_by_key(|n| (n.key, n.start));
    played.sort_by_key(|n| (n.segments[0].pitch_midi.round() as i64, n.start()));
    let mut report = Vec::with_capacity(input.len());
    for (note, actual) in input.into_iter().zip(played) {
        let onset_error = actual.start().0 - note.start.0;
        let release_error = actual.end().0 - note.end.0;
        if actual
            .segments
            .iter()
            .any(|s| s.pitch_midi != f64::from(note.key))
            || onset_error.unsigned_abs() > budget
            || release_error.unsigned_abs() > budget
        {
            return Err(refusal(format!(
                "MIDI {} at tick {} failed playback verification (onset {onset_error:+}, release {release_error:+}, budget {budget} ticks)",
                note.key, note.start.0
            )));
        }
        report.push(NoteTiming {
            key: note.key,
            start: note.start,
            end: note.end,
            onset_error,
            release_error,
            gate_percent: *gates
                .range(..=note.start)
                .next_back()
                .expect("section gate")
                .1,
        });
    }
    report.sort_by_key(|r| (r.start, r.key));
    Ok(report)
}
