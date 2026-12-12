//! Quantize cumulative boundaries once, before building score events.
use super::{EvalErrorKind, Evaluator, NotationSource, PatternVal, ScoreGesture};
use muz_syntax::DurationSpec;
use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};

type RhythmResult<T> = Result<T, &'static str>;

impl Evaluator {
    pub(super) fn rhythm_result<T>(&mut self, result: RhythmResult<T>) -> Result<T, String> {
        match result {
            Ok(value) => Ok(value),
            Err(reason) => self.fail(EvalErrorKind::Subdivision(reason)),
        }
    }
}

const BEAT: TickSpan = TickSpan {
    start: ScoreTick::ZERO,
    end: ScoreTick(CANONICAL_PPQ),
};

/// Carry the written duration across bars. Carry fractional position only
/// within a run on the same grid, including rests and inherited durations.
pub(super) struct Durations {
    numerator: i64,
    denominator: i64,
    position: i64,
}

impl Default for Durations {
    fn default() -> Self {
        Self {
            numerator: 1,
            denominator: 1,
            position: 0,
        }
    }
}

impl Durations {
    pub(super) fn restart(&mut self) {
        self.position = 0;
    }

    pub(super) fn next(&mut self, spec: Option<DurationSpec>) -> RhythmResult<i64> {
        if let Some(d) = spec {
            if d.beats_denom != self.denominator {
                self.restart();
            }
            self.numerator = d.beats_numer;
            self.denominator = d.beats_denom;
        }
        // Reject a sub-tick grid even if the first rounded interval happens to fit.
        if self.numerator * CANONICAL_PPQ < self.denominator {
            return Err("a written duration must last at least one tick");
        }
        let end = self.position + self.numerator;
        let interval = BEAT.partition(self.position, end, self.denominator)?;
        self.position = end % self.denominator;
        Ok(interval.end.0 - interval.start.0)
    }
}

pub(super) fn grid(ticks: i64, count: usize) -> RhythmResult<impl Iterator<Item = TickSpan>> {
    let count = i64::try_from(count).map_err(|_| "too many subdivisions")?;
    if count <= 0 || ticks < count {
        return Err("a fitted span needs a positive count and at least one tick per subdivision");
    }
    let span = TickSpan {
        start: ScoreTick::ZERO,
        end: ScoreTick(ticks),
    };
    Ok((0..count).map(move |i| {
        span.partition(i, i + 1, count)
            .expect("positive grid checked above")
    }))
}

fn fit_gesture(gesture: &mut ScoreGesture, cell: TickSpan, width: i64) -> RhythmResult<()> {
    match gesture {
        ScoreGesture::ControlChange { at, .. }
        | ScoreGesture::PitchBend { at, .. }
        | ScoreGesture::Keyswitch { at, .. } => *at = cell.boundary(at.0, width)?,
        ScoreGesture::Lane(lane) => {
            let mut prev = None;
            for (tick, _) in &mut lane.points {
                *tick = cell.boundary(tick.0, width)?;
                if prev.is_some_and(|p| p >= *tick) {
                    return Err("fitting the pattern would merge lane breakpoints");
                }
                prev = Some(*tick);
            }
        }
    }
    Ok(())
}

pub(super) fn repeat_pattern(
    p: &PatternVal,
    n: usize,
    fit: Option<i64>,
) -> RhythmResult<PatternVal> {
    if n == 0 && fit.is_none() {
        return Ok(PatternVal::default());
    }
    let width = p.span_ticks;
    let span_ticks = match fit {
        Some(_) if width <= 0 => return Err("a pattern needs a positive length to fit a span"),
        Some(ticks) => ticks,
        None => width
            .checked_mul(n as i64)
            .ok_or("repeated pattern is too long")?,
    };
    let mut cells = fit.map(|ticks| grid(ticks, n)).transpose()?;
    let mut notes = Vec::with_capacity(p.notes.len() * n);
    let mut gestures = Vec::with_capacity(p.gestures.len() * n);
    for i in 0..n {
        let cell = cells.as_mut().and_then(Iterator::next);
        let vg_off = (i as u64) * 1_000_003;
        for mut note in p.notes.iter().cloned() {
            if let Some(interval) = cell {
                let end = note
                    .at_ticks
                    .checked_add(note.dur_ticks)
                    .ok_or("note end overflow")?;
                let bounds = interval.partition(note.at_ticks, end, width)?;
                note.at_ticks = bounds.start.0;
                note.dur_ticks = bounds
                    .end
                    .0
                    .checked_sub(note.at_ticks)
                    .ok_or("note length overflow")?;
            } else {
                note.at_ticks = note
                    .at_ticks
                    .checked_add(i as i64 * width)
                    .ok_or("note position overflow")?;
            }
            note.voicing_group = note.voicing_group.wrapping_add(vg_off);
            notes.push(note);
        }
        for mut g in p.gestures.iter().cloned() {
            if let Some(interval) = cell {
                fit_gesture(&mut g, interval, width)?;
            } else {
                g.shift(i as i64 * width);
            }
            gestures.push(g);
        }
    }
    let mut out = PatternVal {
        notes,
        span_ticks,
        gestures,
        modifiers: p.modifiers.clone(),
        scopes: p.scopes.clone(),
        notation: Default::default(),
    };
    // Fitting fixes the clock. Only literal copies can reflow in another meter.
    if fit.is_none() {
        out.notation = NotationSource::concat(std::iter::repeat_n(p, n), &out);
    }
    Ok(out)
}
