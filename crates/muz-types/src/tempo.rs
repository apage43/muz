//! Shared integrated tempo index for scheduling and sample clocks.
use crate::{FormSpine, ScoreTick, Seconds};

/// Time-domain index over section boundaries and piecewise tempo breakpoints.
///
/// Past the end of the form the map carries on at the final tempo, so transport position
/// and automation keep moving through the export tail.
#[derive(Clone, Default)]
pub struct TempoMap {
    segments: std::sync::Arc<[TempoSegment]>,
}

// Checkpoints bind the actual scheduler clock, including when a caller
// provides one independently of the topology's declared spine.
impl serde::Serialize for TempoMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.segments.as_ref().serialize(serializer)
    }
}

/// Tempo assumed for a spine with no sections.
const DEFAULT_BPM: f64 = 120.;

/// The end of the form and the tempo that continues past it.
#[derive(Clone, Copy)]
struct Tail {
    tick: ScoreTick,
    seconds: f64,
    bpm: f64,
}

impl Tail {
    fn of(last: Option<&TempoSegment>) -> Self {
        last.map_or(
            Self {
                tick: ScoreTick(0),
                seconds: 0.,
                bpm: DEFAULT_BPM,
            },
            |s| Self {
                tick: s.end,
                seconds: s.end_seconds,
                bpm: (s.bpm + s.delta).max(1e-6),
            },
        )
    }

    fn tick_at(self, seconds: f64) -> ScoreTick {
        let beats = (seconds - self.seconds) * self.bpm / 60.;
        ScoreTick(self.tick.0 + (beats * crate::CANONICAL_PPQ as f64).round() as i64)
    }
}

// Ramps move linearly in beats, integrated exactly as in `FormSpine::ticks_to_seconds`.
#[derive(serde::Serialize)]
enum TempoLaw {
    Constant,
    IntegratedRamp,
}
#[derive(serde::Serialize)]
struct TempoSegment {
    start: ScoreTick,
    end: ScoreTick,
    seconds: f64,
    end_seconds: f64,
    bpm: f64,
    delta: f64,
    law: TempoLaw,
}
impl TempoMap {
    pub fn new(spine: &FormSpine) -> Self {
        let mut segments = Vec::new();
        Self::visit_segments(spine, |s| segments.push(s));
        Self {
            segments: segments.into(),
        }
    }

    fn visit_segments(spine: &FormSpine, mut visit: impl FnMut(TempoSegment)) {
        use crate::{CANONICAL_PPQ, TempoCurve};
        let mut seconds = 0.;
        let mut push = |start: ScoreTick, end: ScoreTick, bpm: f64, last: f64, law: TempoLaw| {
            if end <= start {
                return;
            }
            let beats = (end.0 - start.0) as f64 / CANONICAL_PPQ as f64;
            let delta = last - bpm;
            let duration = match law {
                TempoLaw::Constant => beats * 60. / bpm,
                TempoLaw::IntegratedRamp if delta.abs() >= 1e-9 => {
                    beats * 60. * (last / bpm).ln() / delta
                }
                TempoLaw::IntegratedRamp => beats * 60. / bpm,
            };
            let end_seconds = seconds + duration;
            visit(TempoSegment {
                start,
                end,
                seconds,
                end_seconds,
                bpm,
                delta,
                law,
            });
            seconds = end_seconds;
        };
        for sec in &spine.sections {
            let (start, end) = (sec.span.start, sec.span.end);
            match &sec.tempo {
                TempoCurve::ConstantBpm(b) => push(start, end, *b, *b, TempoLaw::Constant),
                TempoCurve::LinearRamp { start_bpm, end_bpm } => {
                    push(start, end, *start_bpm, *end_bpm, TempoLaw::IntegratedRamp)
                }
                TempoCurve::PiecewisePoints(points) if points.is_empty() => {
                    push(start, end, 120., 120., TempoLaw::Constant)
                }
                TempoCurve::PiecewisePoints(points) => {
                    let (t, b, _) = points[0];
                    push(
                        start,
                        end.min(t),
                        b.max(1e-6),
                        b.max(1e-6),
                        TempoLaw::Constant,
                    );
                    for pair in points.windows(2) {
                        let (t0, b0, smooth) = pair[0];
                        let (t1, b1, _) = pair[1];
                        let a = start.max(t0);
                        let b = end.min(t1);
                        if b <= a {
                            continue;
                        }
                        if smooth {
                            let at = |t: ScoreTick| {
                                (b0 + (b1 - b0) * ((t.0 - t0.0) as f64 / (t1.0 - t0.0) as f64))
                                    .max(1e-6)
                            };
                            push(a, b, at(a), at(b), TempoLaw::IntegratedRamp);
                        } else {
                            push(a, b, b0.max(1e-6), b0.max(1e-6), TempoLaw::Constant);
                        }
                    }
                    let &(t, b, _) = points.last().unwrap();
                    push(
                        start.max(t),
                        end,
                        b.max(1e-6),
                        b.max(1e-6),
                        TempoLaw::Constant,
                    );
                }
            }
        }
    }

    /// Fractional song beats and instantaneous BPM at an absolute time.
    /// At a step, the first sample on the boundary uses the new tempo.
    pub fn position(&self, time: Seconds) -> (f64, f64) {
        let ppq = crate::CANONICAL_PPQ as f64;
        let index = self.segments.partition_point(|s| s.end_seconds <= time.0);
        if let Some(s) = self.segments.get(index) {
            let offset = s.offset(time);
            let bpm = s.bpm + s.delta * (offset / (s.end.0 - s.start.0) as f64);
            ((s.start.0 as f64 + offset) / ppq, bpm)
        } else {
            let tail = Tail::of(self.segments.last());
            (
                tail.tick.0 as f64 / ppq + (time.0 - tail.seconds) * tail.bpm / 60.,
                tail.bpm,
            )
        }
    }

    /// Length of the preceding score interval. Before the pickup, extend
    /// the starting tempo into silence. After the form, use the final tempo.
    pub fn lookback_seconds(&self, time: Seconds, beats: f64) -> f64 {
        let (now, _) = self.position(time);
        let then = now - beats;
        let start = if then < 0.0 {
            then * 60.0 / self.segments.first().map_or(DEFAULT_BPM, |s| s.bpm)
        } else {
            self.seconds_at_fractional_tick(then * crate::CANONICAL_PPQ as f64)
        };
        (time.0 - start).max(0.)
    }

    pub fn seconds_at_tick(&self, tick: ScoreTick) -> Seconds {
        Seconds(self.seconds_at_fractional_tick(tick.0 as f64))
    }

    fn seconds_at_fractional_tick(&self, tick: f64) -> f64 {
        let i = self.segments.partition_point(|s| (s.end.0 as f64) < tick);
        let Some(s) = self.segments.get(i) else {
            let tail = Tail::of(self.segments.last());
            return tail.seconds
                + (tick - tail.tick.0 as f64) / crate::CANONICAL_PPQ as f64 * 60. / tail.bpm;
        };
        let offset = (tick - s.start.0 as f64) / crate::CANONICAL_PPQ as f64;
        let slope = s.delta / ((s.end.0 - s.start.0) as f64 / crate::CANONICAL_PPQ as f64);
        s.seconds
            + match s.law {
                TempoLaw::IntegratedRamp if s.delta.abs() >= 1e-9 => {
                    60.0 * (offset * slope / s.bpm).ln_1p() / slope
                }
                _ => offset * 60.0 / s.bpm,
            }
    }

    pub fn seconds_to_tick(&self, target: Seconds) -> ScoreTick {
        if target.0 <= 0. {
            return ScoreTick(0);
        }
        let i = self.segments.partition_point(|s| s.end_seconds < target.0);
        let Some(s) = self.segments.get(i) else {
            return Tail::of(self.segments.last()).tick_at(target.0);
        };
        s.tick_at(target)
    }
}
impl TempoSegment {
    fn tick_at(&self, target: Seconds) -> ScoreTick {
        ScoreTick(self.start.0 + self.offset(target).round() as i64)
    }

    fn offset(&self, target: Seconds) -> f64 {
        let per_tick = 60. / crate::CANONICAL_PPQ as f64;
        let ticks = (self.end.0 - self.start.0) as f64;
        let slope = self.delta / ticks;
        let dt = target.0 - self.seconds;
        let offset = match self.law {
            TempoLaw::IntegratedRamp if self.delta.abs() >= 1e-9 => {
                self.bpm * (dt * slope / per_tick).exp_m1() / slope
            }
            _ => dt * self.bpm / per_tick,
        };
        offset.clamp(0., ticks)
    }
}

pub fn seconds_to_tick(spine: &FormSpine, target: Seconds) -> ScoreTick {
    if target.0 <= 0. {
        return ScoreTick(0);
    }
    let mut result = None;
    let mut last = None;
    TempoMap::visit_segments(spine, |seg| {
        if result.is_none() && target.0 <= seg.end_seconds {
            result = Some(seg.tick_at(target));
        }
        last = Some(seg);
    });
    result.unwrap_or_else(|| Tail::of(last.as_ref()).tick_at(target.0))
}
