//! Shared projection of a part into voice-continuous notes and timed gestures,
//! following the same performed lowering and voice allocation as `mz render`
//! (`muz_perform::lower_part_performed`), so every `with` modifier, per-note
//! gesture and expression curve reaches the exporters.

use crate::InterchangeError;
use muz_perform::{PerformedPart, lower_part_performed, seconds_to_tick};
use muz_score::{PartPerformanceData, PartScore, ScoreEvent, TonePerformanceMeta};
use muz_types::{CANONICAL_PPQ, DefId, FormSpine, GestureKind, ScoreTick, Seconds, TempoCurve};
use std::collections::BTreeMap;

/// One tone within a voice; later segments of a note arrive through `TieFrom`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Segment {
    pub tone_id: DefId,
    pub onset: ScoreTick,
    /// Performed onset, for tolerance checks against quantised formats.
    pub onset_s: Seconds,
    /// Note-off position; only the final segment's value sounds.
    pub release: ScoreTick,
    pub release_s: Seconds,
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

    /// Performed release time of the sounding voice.
    pub fn end_s(&self) -> Seconds {
        self.segments[self.segments.len() - 1].release_s
    }
}

/// A non-note gesture (controller, pitch bend, keyswitch) at its performed time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TimedGesture {
    pub at: ScoreTick,
    pub at_s: Seconds,
    pub kind: GestureKind,
}

/// Everything a part contributes to an export.
#[derive(Debug, Default)]
pub(crate) struct PartTimeline {
    pub notes: Vec<PerformedNote>,
    /// Gestures in emission order (stable for equal times).
    pub gestures: Vec<TimedGesture>,
    pub tone_meta: BTreeMap<DefId, TonePerformanceMeta>,
}

/// Maps performed times back to canonical ticks: a time that coincides with a
/// written score position keeps that exact tick, anything else (modifier
/// offsets in seconds) goes through the tempo map, extrapolated past the form.
pub(crate) struct TickMapper<'a> {
    spine: &'a FormSpine,
    exact: BTreeMap<u64, ScoreTick>,
}

impl<'a> TickMapper<'a> {
    pub fn new(spine: &'a FormSpine) -> Self {
        Self {
            spine,
            exact: BTreeMap::new(),
        }
    }

    /// Registers a written position as an exact candidate.
    pub fn add(&mut self, tick: ScoreTick) {
        // Past the form the spine's clock stops, so those times are ambiguous.
        if form_end_seconds(self.spine).is_some_and(|(end, _)| tick > end) {
            return;
        }
        let seconds = self.spine.ticks_to_seconds(tick);
        self.exact.entry(seconds.0.to_bits()).or_insert(tick);
    }

    pub fn tick(&self, seconds: Seconds) -> ScoreTick {
        if let Some(&tick) = self.exact.get(&seconds.0.to_bits()) {
            return tick;
        }
        tick_at_seconds(self.spine, seconds)
    }
}

/// Seconds of the form end (the tempo map's domain).
pub(crate) fn form_end_seconds(spine: &FormSpine) -> Option<(ScoreTick, f64)> {
    let last = spine.sections.last()?;
    Some((last.span.end, spine.ticks_to_seconds(last.span.end).0))
}

fn final_bpm(spine: &FormSpine) -> f64 {
    let bpm = match spine.sections.last().map(|s| &s.tempo) {
        Some(TempoCurve::ConstantBpm(bpm)) => *bpm,
        Some(TempoCurve::LinearRamp { end_bpm, .. }) => *end_bpm,
        Some(TempoCurve::PiecewisePoints(pts)) => pts.last().map_or(120.0, |p| p.1),
        None => 120.0,
    };
    if bpm.is_finite() && bpm > 0.0 {
        bpm
    } else {
        120.0
    }
}

/// Canonical tick at an absolute time, continuing at the final tempo past the
/// end of the form (tails, late releases).
pub(crate) fn tick_at_seconds(spine: &FormSpine, seconds: Seconds) -> ScoreTick {
    match form_end_seconds(spine) {
        Some((end_tick, end_s)) if seconds.0 > end_s => {
            let beats = (seconds.0 - end_s) * final_bpm(spine) / 60.0;
            ScoreTick(
                end_tick
                    .0
                    .saturating_add((beats * CANONICAL_PPQ as f64).round() as i64),
            )
        }
        Some(_) => seconds_to_tick(spine, seconds),
        None => ScoreTick((seconds.0.max(0.0) * 2.0 * CANONICAL_PPQ as f64).round() as i64),
    }
}

/// Absolute time of a canonical tick, continuing at the final tempo past the
/// end of the form.
pub(crate) fn seconds_at_tick(spine: &FormSpine, tick: ScoreTick) -> Seconds {
    match form_end_seconds(spine) {
        Some((end_tick, end_s)) if tick > end_tick => {
            let beats = (tick.0 - end_tick.0) as f64 / CANONICAL_PPQ as f64;
            Seconds(end_s + beats * 60.0 / final_bpm(spine))
        }
        Some(_) => spine.ticks_to_seconds(tick),
        None => Seconds(tick.0 as f64 / CANONICAL_PPQ as f64 / 2.0),
    }
}

/// Lowers a part exactly as the renderer does and projects it onto ticks.
pub(crate) fn perform_part(
    part: &PartScore,
    performance: Option<&PartPerformanceData>,
    spine: &FormSpine,
) -> Result<PartTimeline, InterchangeError> {
    let performed: PerformedPart =
        lower_part_performed(part, performance, spine).map_err(|reason| {
            InterchangeError::Perform {
                part_id: part.part_id.clone(),
                reason,
            }
        })?;

    let mut mapper = TickMapper::new(spine);
    for event in &part.events {
        match event {
            ScoreEvent::Voicing { at, dur, gate, .. } => {
                mapper.add(*at);
                mapper.add(ScoreTick(at.0.saturating_add(dur.0)));
                let gated = (dur.0 as f64 * f64::from(*gate)).round() as i64;
                mapper.add(ScoreTick(at.0.saturating_add(gated)));
            }
        }
    }
    if let Some(perf) = performance {
        for gesture in &perf.gestures {
            let at = match *gesture {
                muz_score::ScoreGesture::ControlChange { at, .. }
                | muz_score::ScoreGesture::PitchBend { at, .. }
                | muz_score::ScoreGesture::Keyswitch { at, .. } => at,
            };
            mapper.add(at);
        }
    }

    let mut notes: Vec<PerformedNote> = Vec::new();
    let mut note_by_voice: BTreeMap<u16, usize> = BTreeMap::new();
    for (tone, &(voice, is_glide)) in performed.tones.iter().zip(&performed.allocations) {
        let onset = mapper.tick(tone.onset);
        let glide_end = match tone.tie_from {
            Some(tie) if is_glide && tie.glide.0 > 0.0 => ScoreTick(
                mapper
                    .tick(Seconds(tone.onset.0 + tie.glide.0))
                    .0
                    .max(onset.0),
            ),
            _ => onset,
        };
        let segment = Segment {
            tone_id: tone.tone_id,
            onset,
            onset_s: tone.onset,
            release: mapper.tick(tone.release),
            release_s: tone.release,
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

    let mut gestures: Vec<TimedGesture> = performed
        .extra_gestures
        .iter()
        .map(|&(at_s, kind)| TimedGesture {
            at: mapper.tick(at_s),
            at_s,
            kind,
        })
        .collect();
    // The renderer orders same-time gestures by kind priority, then emission.
    let priority = |kind: &GestureKind| u8::from(!matches!(kind, GestureKind::Keyswitch { .. }));
    gestures.sort_by(|a, b| {
        a.at_s
            .0
            .total_cmp(&b.at_s.0)
            .then_with(|| priority(&a.kind).cmp(&priority(&b.kind)))
    });

    Ok(PartTimeline {
        notes,
        gestures,
        tone_meta: performed.tone_meta,
    })
}
