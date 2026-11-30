//! Shared projection of a `PartScore` into voice-continuous notes, following
//! the same lowering and voice allocation as the real-time engine.

use crate::InterchangeError;
use muz_perform::{allocate_voices, lower_part, seconds_to_tick};
use muz_score::{PartScore, ScoreEvent};
use muz_types::{FormSpine, ScoreTick, Seconds};
use std::collections::BTreeMap;

/// One tone within a voice; later segments of a note arrive through `TieFrom`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Segment {
    pub onset: ScoreTick,
    /// Gated note-off position; only the final segment's value sounds.
    pub release: ScoreTick,
    /// Position where the incoming glide reaches `pitch_midi`.
    pub glide_end: ScoreTick,
    pub pitch_midi: f64,
    pub velocity: f32,
}

/// A single sustained voice: one attack, zero or more tied continuations.
#[derive(Clone, Debug)]
pub(crate) struct PerformedNote {
    pub segments: Vec<Segment>,
}

impl PerformedNote {
    pub fn start(&self) -> ScoreTick {
        self.segments[0].onset
    }

    pub fn end(&self) -> ScoreTick {
        let last = self.segments[self.segments.len() - 1];
        ScoreTick(last.release.0.max(last.onset.0.saturating_add(1)))
    }
}

pub(crate) fn perform_part(
    part: &PartScore,
    spine: &FormSpine,
) -> Result<Vec<PerformedNote>, InterchangeError> {
    let tones = lower_part(part, spine).map_err(|reason| InterchangeError::Perform {
        part_id: part.part_id.clone(),
        reason,
    })?;
    // Index-aligned with `lower_part` output (event order, one entry per tone).
    let releases: Vec<ScoreTick> = part
        .events
        .iter()
        .flat_map(|event| match event {
            ScoreEvent::Voicing {
                at,
                dur,
                tones,
                gate,
                ..
            } => {
                let gated = (dur.0 as f64 * f64::from(*gate)).round() as i64;
                std::iter::repeat_n(ScoreTick(at.0.saturating_add(gated)), tones.len())
            }
        })
        .collect();
    let allocations = allocate_voices(&tones);

    let mut notes: Vec<PerformedNote> = Vec::new();
    let mut note_by_voice: BTreeMap<u16, usize> = BTreeMap::new();
    for ((tone, &(voice, is_glide)), &release) in tones.iter().zip(&allocations).zip(&releases) {
        // Unstrummed onsets keep their exact score position; offsets expressed
        // in seconds are mapped back through the tempo spine.
        let tick_at = |seconds: Seconds| {
            if seconds == spine.ticks_to_seconds(tone.tick_span.start) {
                tone.tick_span.start
            } else {
                seconds_to_tick(spine, seconds)
            }
        };
        let onset = tick_at(tone.onset);
        let glide_end = match tone.tie_from {
            Some(tie) if is_glide && tie.glide.0 > 0.0 => {
                ScoreTick(tick_at(Seconds(tone.onset.0 + tie.glide.0)).0.max(onset.0))
            }
            _ => onset,
        };
        let segment = Segment {
            onset,
            release,
            glide_end,
            pitch_midi: tone.pitch_midi,
            velocity: tone.velocity,
        };
        match note_by_voice.get(&voice) {
            Some(&index) if is_glide => notes[index].segments.push(segment),
            _ => {
                note_by_voice.insert(voice, notes.len());
                notes.push(PerformedNote {
                    segments: vec![segment],
                });
            }
        }
    }
    notes.sort_by_key(PerformedNote::start);
    Ok(notes)
}
