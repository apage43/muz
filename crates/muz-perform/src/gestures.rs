use super::{PerformedPart, PerformedTone};
use muz_score::{ExpressCurve, expression_lane_slot};
use muz_types::{
    AutomationSegment, BowDirection, DefId, FormSpine, GestureEvent, GestureKind, NodeId, ParamIdx,
    ScoreTick, Seconds, StringLaneTarget, StringTechnique, TransportSlice,
};
use std::collections::{BTreeMap, BTreeSet};

/// Time-domain index over section boundaries and piecewise tempo breakpoints.
///
/// Past the end of the form the map carries on at the final tempo, so transport position
/// and automation keep moving through the export tail.
#[derive(Default)]
pub struct TempoMap {
    segments: Vec<TempoSegment>,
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

    fn seconds_at(self, tick: ScoreTick) -> f64 {
        let beats = (tick.0 - self.tick.0) as f64 / muz_types::CANONICAL_PPQ as f64;
        self.seconds + beats * 60. / self.bpm
    }

    fn tick_at(self, seconds: f64) -> ScoreTick {
        let beats = (seconds - self.seconds) * self.bpm / 60.;
        ScoreTick(self.tick.0 + (beats * muz_types::CANONICAL_PPQ as f64).round() as i64)
    }
}

/// Tick-to-seconds conversion that carries on past the end of the form at the final tempo.
struct TailClock<'a> {
    spine: &'a FormSpine,
    tail: Tail,
}

impl<'a> TailClock<'a> {
    fn new(spine: &'a FormSpine) -> Self {
        let mut last = None;
        TempoMap::visit_segments(spine, |s| last = Some(s));
        Self {
            spine,
            tail: Tail::of(last.as_ref()),
        }
    }

    fn seconds(&self, tick: ScoreTick) -> Seconds {
        if tick > self.tail.tick {
            Seconds(self.tail.seconds_at(tick))
        } else {
            self.spine.ticks_to_seconds(tick)
        }
    }
}

/// Seconds at `tick`, carrying on past the end of the form at the final tempo, where
/// [`FormSpine::ticks_to_seconds`] stops at the form's end.
pub fn ticks_to_seconds_through_tail(spine: &FormSpine, tick: ScoreTick) -> Seconds {
    TailClock::new(spine).seconds(tick)
}
// Ramps move linearly in beats, integrated exactly as in `FormSpine::ticks_to_seconds`.
enum TempoLaw {
    Constant,
    IntegratedRamp,
}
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
        Self { segments }
    }

    fn visit_segments(spine: &FormSpine, mut visit: impl FnMut(TempoSegment)) {
        use muz_types::{CANONICAL_PPQ, TempoCurve};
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

    pub(crate) fn seconds_at_tick(&self, tick: ScoreTick) -> Seconds {
        let i = self.segments.partition_point(|s| s.end < tick);
        let Some(s) = self.segments.get(i) else {
            return Seconds(Tail::of(self.segments.last()).seconds_at(tick));
        };
        let offset = (tick.0 - s.start.0) as f64 / muz_types::CANONICAL_PPQ as f64;
        let slope = s.delta / ((s.end.0 - s.start.0) as f64 / muz_types::CANONICAL_PPQ as f64);
        Seconds(
            s.seconds
                + match s.law {
                    TempoLaw::IntegratedRamp if s.delta.abs() >= 1e-9 => {
                        60.0 * (offset * slope / s.bpm).ln_1p() / slope
                    }
                    _ => offset * 60.0 / s.bpm,
                },
        )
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
        let per_tick = 60. / muz_types::CANONICAL_PPQ as f64;
        let ticks = (self.end.0 - self.start.0) as f64;
        let slope = self.delta / ticks;
        let dt = target.0 - self.seconds;
        let offset = match self.law {
            TempoLaw::IntegratedRamp if self.delta.abs() >= 1e-9 => {
                self.bpm * (dt * slope / per_tick).exp_m1() / slope
            }
            _ => dt * self.bpm / per_tick,
        };
        ScoreTick(self.start.0 + offset.round().clamp(0., ticks) as i64)
    }
}

pub trait TransportClock {
    fn tick_at(&self, seconds: Seconds) -> ScoreTick;
    fn block(&self, rate: u32, start: u64, frames: u32) -> TransportSlice {
        let tick = |f| self.tick_at(Seconds(f as f64 / rate.max(1) as f64));
        TransportSlice {
            start_frame: start,
            frames,
            start_tick: tick(start),
            end_tick: tick(start.saturating_add(frames.into())),
        }
    }
}
impl TransportClock for TempoMap {
    fn tick_at(&self, seconds: Seconds) -> ScoreTick {
        self.seconds_to_tick(seconds)
    }
}
impl TransportClock for FormSpine {
    fn tick_at(&self, seconds: Seconds) -> ScoreTick {
        seconds_to_tick(self, seconds)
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

pub fn frame_to_transport_slice(
    spine: &FormSpine,
    rate: u32,
    start: u64,
    frames: u32,
) -> TransportSlice {
    spine.block(rate, start, frames)
}

/// Default de-click micro-ramp duration for `smooth_step` automation transitions.
/// Short enough to preserve crisp per-note step timing while eliminating
/// single-sample gain discontinuities/clicks; clamped to the available segment length.
pub const STEP_GLIDE_SECONDS: f64 = 0.004;

fn emit_automations(
    automations: &[AutomationSegment],
    target_node: Option<NodeId>,
    spine: &FormSpine,
    sample_rate: u32,
    emit: impl FnMut(u64, GestureKind),
) {
    // In time order, so that where one segment ends as the next begins, the earlier one's
    // final value comes first and the later one's ramp is the last word at that frame.
    let mut ordered: Vec<&AutomationSegment> = automations
        .iter()
        .filter(|a| target_node.is_none_or(|id| id == a.target_node))
        .collect();
    ordered.sort_by_key(|a| a.span.start);
    emit_automations_ordered(&ordered, spine, sample_rate, emit);
}

fn emit_automations_ordered(
    ordered: &[&AutomationSegment],
    spine: &FormSpine,
    sample_rate: u32,
    mut emit: impl FnMut(u64, GestureKind),
) {
    let clock = TailClock::new(spine);
    let frame = |tick: ScoreTick| (clock.seconds(tick).0 * sample_rate as f64).round() as u64;
    let glide_frames = (STEP_GLIDE_SECONDS * f64::from(sample_rate))
        .round()
        .max(1.0) as u64;
    let mut last_val: BTreeMap<(NodeId, ParamIdx), (u64, f32)> = BTreeMap::new();
    for &a in ordered {
        // With no breakpoints the segment is the two-point ramp across its span.
        let two_point = [
            (a.span.start, a.from_value, true),
            (a.span.end, a.to_value, true),
        ];
        let waypoints: &[(ScoreTick, f32, bool)] = if a.waypoints.is_empty() {
            &two_point
        } else {
            &a.waypoints
        };
        for (idx, &(tick, val, ramp)) in waypoints.iter().enumerate() {
            let t0 = frame(tick);
            let mut glided = false;
            if idx > 0 {
                let (prev_tick, prev_val, prev_ramp) = waypoints[idx - 1];
                if !prev_ramp && a.smooth {
                    let prev_t = frame(prev_tick);
                    if t0 > prev_t && (val - prev_val).abs() > 1e-7 {
                        let limit = waypoints
                            .get(idx + 1)
                            .map_or(t0 - prev_t, |&(nt, _, _)| frame(nt).saturating_sub(t0));
                        if limit > 0 {
                            let dur = glide_frames.min(limit).max(1).min(u32::MAX.into()) as u32;
                            emit(
                                t0,
                                GestureKind::ParamSet {
                                    param: a.param,
                                    value: prev_val,
                                },
                            );
                            emit(
                                t0,
                                GestureKind::ParamLinearRamp {
                                    param: a.param,
                                    target: val,
                                    duration_frames: dur,
                                },
                            );
                            glided = true;
                        }
                    }
                }
            } else if !ramp
                && a.smooth
                && let Some(&(prev_f, prev_v)) = last_val.get(&(a.target_node, a.param))
                && t0 >= prev_f
                && (val - prev_v).abs() > 1e-7
            {
                let limit = waypoints
                    .get(1)
                    .map_or(glide_frames, |&(nt, _, _)| frame(nt).saturating_sub(t0));
                if limit > 0 {
                    let dur = glide_frames.min(limit).max(1).min(u32::MAX.into()) as u32;
                    emit(
                        t0,
                        GestureKind::ParamSet {
                            param: a.param,
                            value: prev_v,
                        },
                    );
                    emit(
                        t0,
                        GestureKind::ParamLinearRamp {
                            param: a.param,
                            target: val,
                            duration_frames: dur,
                        },
                    );
                    glided = true;
                }
            }
            if !glided {
                emit(
                    t0,
                    GestureKind::ParamSet {
                        param: a.param,
                        value: val,
                    },
                );
            }
            last_val.insert((a.target_node, a.param), (t0, val));
            // A breakpoint that does not ramp holds its value until the next one sets it.
            let Some(&(next_tick, next_val, _)) = waypoints.get(idx + 1).filter(|_| ramp) else {
                continue;
            };
            let t1 = frame(next_tick);
            if t1 <= t0 {
                continue;
            }
            let total_frames = t1 - t0;
            if a.smooth && total_frames > 1 && (next_val - val).abs() > 1e-7 {
                // Subdivide smooth segments with Hermite smoothstep `t*t*(3 - 2*t)`
                // into dense linear ramp pieces (~10ms each, clamped to 8..=128).
                let target_step = (u64::from(sample_rate) / 100).max(1);
                let pieces = total_frames
                    .div_ceil(target_step)
                    .clamp(8, 128)
                    .min(total_frames) as usize;
                let mut prev_f = t0;
                let mut prev_v = val;
                for step in 1..=pieces {
                    let cur_f = if step == pieces {
                        t1
                    } else {
                        t0 + (total_frames * step as u64) / pieces as u64
                    };
                    if cur_f <= prev_f {
                        continue;
                    }
                    let u = (cur_f - t0) as f64 / total_frames as f64;
                    let s = u * u * (3.0 - 2.0 * u);
                    let target_v =
                        (f64::from(val) + (f64::from(next_val) - f64::from(val)) * s) as f32;
                    if prev_f > t0 {
                        emit(
                            prev_f,
                            GestureKind::ParamSet {
                                param: a.param,
                                value: prev_v,
                            },
                        );
                    }
                    emit(
                        prev_f,
                        GestureKind::ParamLinearRamp {
                            param: a.param,
                            target: target_v,
                            duration_frames: (cur_f - prev_f).min(u32::MAX.into()) as u32,
                        },
                    );
                    prev_f = cur_f;
                    prev_v = target_v;
                }
            } else {
                emit(
                    t0,
                    GestureKind::ParamLinearRamp {
                        param: a.param,
                        target: next_val,
                        duration_frames: total_frames.min(u32::MAX.into()) as u32,
                    },
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // each argument is an independent input of the lowering
pub fn lower_to_gestures(
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
    automations: &[AutomationSegment],
    target_node: Option<NodeId>,
    spine: &FormSpine,
    sample_rate: u32,
    start_frame: u64,
    frames: u32,
) -> Vec<GestureEvent> {
    let mut events = Vec::new();
    let mut emit = |at: u64, kind| {
        if let Some(offset) = at
            .checked_sub(start_frame)
            .filter(|o| *o < u64::from(frames))
        {
            events.push(GestureEvent {
                sample_offset: offset as u32,
                kind,
            });
        }
    };
    emit_tones(tones, allocations, sample_rate, &mut emit);
    emit_automations(automations, target_node, spine, sample_rate, emit);
    events.sort_by_key(|e| (e.sample_offset, gesture_priority(&e.kind)));
    events
}

fn emit_tones(
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
    sample_rate: u32,
    mut emit: impl FnMut(u64, GestureKind),
) {
    let frame = |t: Seconds| (t.0 * sample_rate as f64).round() as u64;
    let sustained: BTreeSet<_> = tones
        .iter()
        .zip(allocations)
        .filter(|(_, a)| a.1)
        .filter_map(|(t, _)| t.tie_from.map(|tie| tie.prev_tone))
        .collect();
    for (t, &(voice_slot, is_glide)) in tones.iter().zip(allocations) {
        let onset = frame(t.onset);
        let voicing_id = t.voicing_id;
        let tone_id = t.tone_id;
        let velocity = t.velocity;
        emit(
            onset,
            if let Some(tie) = t.tie_from.filter(|_| is_glide) {
                GestureKind::NoteGlide {
                    voice_slot,
                    voicing_id,
                    tone_id,
                    predecessor_tone_id: tie.prev_tone,
                    target_pitch_midi: t.pitch_midi,
                    glide_frames: frame(tie.glide).min(u32::MAX.into()) as u32,
                    velocity,
                }
            } else {
                GestureKind::NoteOn {
                    voice_slot,
                    voicing_id,
                    tone_id,
                    pitch_midi: t.pitch_midi,
                    velocity,
                }
            },
        );
        if !sustained.contains(&tone_id) {
            emit(
                frame(t.release).max(onset.saturating_add(1)),
                GestureKind::NoteOff {
                    voice_slot,
                    tone_id,
                    release_velocity: 0.,
                },
            );
        }
    }
}

fn gesture_priority(kind: &GestureKind) -> u8 {
    match kind {
        GestureKind::Keyswitch { .. } | GestureKind::StringTechniqueSet { .. } => 0,
        GestureKind::ControlChange { .. } | GestureKind::PitchBend { .. } => 1,
        GestureKind::StringLaneRamp { target, .. } if string_tone(*target).is_none() => 1,
        GestureKind::ParamSet { .. } | GestureKind::ParamLinearRamp { .. } => 2,
        GestureKind::NoteOff { .. } => 3,
        GestureKind::StringLaneRamp { .. } => 4,
        GestureKind::NoteOn { .. } | GestureKind::NoteGlide { .. } => 5,
        GestureKind::VoiceExpression { .. }
        | GestureKind::VoiceExpressionRamp { .. }
        | GestureKind::StringBowTurn { .. } => 6,
    }
}

/// Lowers a full [`PerformedPart`] (including per-note MPE expression curves, keyswitches,
/// CCs, pitch bends, vibrato, and multi-point automations) into sample-accurate `GestureEvent`s.
#[allow(clippy::too_many_arguments)]
pub fn lower_performed_to_gestures(
    performed: &PerformedPart,
    automations: &[AutomationSegment],
    target_node: Option<NodeId>,
    spine: &FormSpine,
    sample_rate: u32,
    start_frame: u64,
    frames: u32,
) -> Vec<GestureEvent> {
    let mut events = Vec::new();
    let mut emit = |at: u64, kind| {
        if let Some(offset) = at
            .checked_sub(start_frame)
            .filter(|o| *o < u64::from(frames))
        {
            events.push(GestureEvent {
                sample_offset: offset as u32,
                kind,
            });
        }
    };
    emit_performed(performed, sample_rate, &mut emit);
    emit_automations(automations, target_node, spine, sample_rate, emit);
    events.sort_by_key(|e| (e.sample_offset, gesture_priority(&e.kind)));
    events
}

fn emit_performed(
    performed: &PerformedPart,
    sample_rate: u32,
    mut emit: impl FnMut(u64, GestureKind),
) {
    emit_tones(
        &performed.tones,
        &performed.allocations,
        sample_rate,
        &mut emit,
    );
    let frame = |t: Seconds| (t.0 * sample_rate as f64).round() as u64;
    // Emit timed CC / PitchBend / Keyswitch gestures
    for &(at_s, kind) in &performed.extra_gestures {
        emit(frame(at_s), kind);
    }
    // Emit render-rate-scaled string lane ramps (e.g. vibrato swells).
    for r in &performed.extra_string_ramps {
        emit(
            frame(r.at),
            GestureKind::StringLaneRamp {
                target: r.target,
                param: r.param,
                value: r.value,
                duration_frames: frame(r.duration).min(u32::MAX.into()) as u32,
            },
        );
    }

    // A curve stops when a new tone takes over its slot, including a tied continuation.
    let mut next_onset = BTreeMap::new();
    let mut curve_ends: Vec<_> = performed
        .tones
        .iter()
        .zip(&performed.allocations)
        .rev()
        .map(|(tone, &(slot, _))| next_onset.insert(slot, frame(tone.onset)))
        .collect();
    let string_expression = performed.string_target.is_some();
    for (t, &(voice_slot, _)) in performed.tones.iter().zip(&performed.allocations) {
        let end = curve_ends.pop().flatten();
        let mut emit_lane = |at, param, target, duration_frames| {
            if end.is_none_or(|end| at < end) {
                let kind = if string_expression {
                    GestureKind::StringLaneRamp {
                        target: StringLaneTarget::ToneExpression(t.tone_id),
                        param,
                        value: target,
                        duration_frames,
                    }
                } else {
                    GestureKind::VoiceExpression {
                        voice_slot,
                        param,
                        value: target,
                    }
                };
                emit(at, kind);
            }
        };
        let Some(meta) = performed.tone_meta.get(&t.tone_id) else {
            continue;
        };
        let dur_s = (t.release.0 - t.onset.0).max(0.0);
        let bend = if string_expression {
            meta.bend_semitones.unwrap_or(0.0)
        } else {
            0.0
        };
        if bend != 0.0
            && !meta
                .express
                .keys()
                .any(|lane| expression_lane_slot(lane) == Some(3))
        {
            emit_lane(frame(t.onset), ParamIdx(3), bend, 0);
        }
        for (lane_name, curve) in &meta.express {
            let Some(slot) = expression_lane_slot(lane_name) else {
                continue;
            };
            let param = ParamIdx(slot);
            let bias = if slot == 3 { bend } else { 0.0 };
            match curve {
                ExpressCurve::Scalar(v) => emit_lane(frame(t.onset), param, *v + bias, 0),
                ExpressCurve::Piecewise(_) if !string_expression => {
                    let steps = ((dur_s / 0.015).ceil() as usize).clamp(2, 64);
                    for s in 0..=steps {
                        let u = s as f32 / steps as f32;
                        let at_s = Seconds(t.onset.0 + dur_s * u as f64);
                        emit_lane(frame(at_s), param, curve.sample(u), 0);
                    }
                }
                ExpressCurve::Piecewise(pts) => {
                    let onset_frame = frame(t.onset);
                    let start_val = curve.sample(0.0);
                    emit_lane(onset_frame, param, start_val + bias, 0);
                    if pts.is_empty() || dur_s <= 0.0 {
                        continue;
                    }
                    // Build sorted breakpoint list starting at u=0.0 and ending at u=1.0.
                    let mut knots: Vec<(f32, f32)> =
                        pts.iter().map(|&(u, v)| (u.clamp(0.0, 1.0), v)).collect();
                    knots.sort_by(|a, b| a.0.total_cmp(&b.0));
                    let mut prev_frame = onset_frame;
                    let mut prev_val = start_val;
                    for (u, v) in knots {
                        let mut next_frame = frame(Seconds(t.onset.0 + dur_s * f64::from(u)));
                        if let Some(limit) = end {
                            if prev_frame >= limit {
                                break;
                            }
                            if next_frame > limit {
                                let frac = (limit - prev_frame) as f32
                                    / (next_frame - prev_frame).max(1) as f32;
                                let interp = prev_val + (v - prev_val) * frac;
                                emit_lane(
                                    prev_frame,
                                    param,
                                    interp + bias,
                                    (limit - prev_frame) as u32,
                                );
                                break;
                            }
                        }
                        if next_frame > prev_frame {
                            emit_lane(
                                prev_frame,
                                param,
                                v + bias,
                                (next_frame - prev_frame) as u32,
                            );
                        } else if (v - prev_val).abs() > 0.0 {
                            next_frame = prev_frame;
                            emit_lane(next_frame, param, v + bias, 0);
                        }
                        prev_frame = next_frame;
                        prev_val = v;
                    }
                }
            }
        }
    }
}

#[derive(Default)]
pub struct GestureSchedule {
    pub tempo: TempoMap,
    rate: u32,
    events: BTreeMap<NodeId, Vec<(u64, GestureKind)>>,
    lanes: BTreeMap<NodeId, BTreeMap<ParamIdx, Vec<AutomationPoint>>>,
    chase: BTreeMap<NodeId, PartChase>,
}

/// A note as it sounds on one voice slot from `on` until `off`.
struct HeldSpan {
    on: u64,
    off: u64,
    ends_in_glide: bool,
    slot: u16,
    voicing: DefId,
    tone: DefId,
    pitch: f64,
    velocity: f32,
}

impl HeldSpan {
    fn chase_end(&self) -> u64 {
        // At a glide's first frame the scheduled successor needs its predecessor.
        self.off.saturating_add(u64::from(self.ends_in_glide))
    }
}

#[derive(Clone, Copy)]
struct ChaseRampPoint {
    frame: u64,
    start_value: f32,
    target: f32,
    duration: u32,
}

impl ChaseRampPoint {
    fn value_at(self, frame: u64) -> (f32, u32) {
        if self.duration == 0 || frame >= self.frame.saturating_add(u64::from(self.duration)) {
            (self.target, 0)
        } else {
            let elapsed = frame.saturating_sub(self.frame);
            let frac = elapsed as f32 / self.duration as f32;
            let cur = self.start_value + (self.target - self.start_value) * frac;
            (cur, self.duration - elapsed as u32)
        }
    }
}

type StringLaneHistory = BTreeMap<(StringLaneTarget, ParamIdx), Vec<ChaseRampPoint>>;

#[derive(Default)]
struct NoteStringChase {
    technique: Option<(u64, StringTechnique)>,
    turns: Vec<(u64, BowDirection)>,
    lanes: StringLaneHistory,
}

#[derive(Default)]
struct PartChase {
    /// Sorted by `on`.
    spans: Vec<HeldSpan>,
    /// `latest_off[i]` is the latest exclusive chase boundary among `spans[..=i]`.
    latest_off: Vec<u64>,
    controllers: BTreeMap<u8, Vec<(u64, f32)>>,
    bends: Vec<(u64, f32)>,
    keyswitches: Vec<(u64, u8)>,
    expressions: BTreeMap<(u16, ParamIdx), Vec<ChaseRampPoint>>,
    string_notes: BTreeMap<DefId, NoteStringChase>,
    string_lanes: StringLaneHistory,
    shared_bow_turns: BTreeMap<u32, Vec<(u64, BowDirection)>>,
    /// Most events a chase can append.
    capacity: usize,
}

fn default_voice_expr_value(param: ParamIdx) -> f32 {
    match param.0 {
        0 | 2 | 4 => 1.0,
        _ => 0.0,
    }
}

fn default_string_lane_value(param: ParamIdx) -> f32 {
    use muz_types::devices::param::synth_string_instrument as p;
    match usize::from(param.0) {
        p::DYNAMIC => 0.62,
        p::COLOR => 0.5,
        p::CONTACT => 0.5,
        p::VIBRATO_DEPTH => 22.0,
        p::VIBRATO_RATE => 5.4,
        p::MUTE_GRAMS => 0.0,
        _ => 0.0,
    }
}

fn string_tone(target: StringLaneTarget) -> Option<DefId> {
    match target {
        StringLaneTarget::Tone(tone) | StringLaneTarget::ToneExpression(tone) => Some(tone),
        _ => None,
    }
}

fn lane_target_key(target: StringLaneTarget) -> (u8, u64) {
    match target {
        StringLaneTarget::AllPlayers => (0, 0),
        StringLaneTarget::Player(p) => (1, u64::from(p)),
        StringLaneTarget::String { player, string } => {
            (2, u64::from(player) | (u64::from(string) << 16))
        }
        StringLaneTarget::Tone(id) => (3, id.0),
        StringLaneTarget::ToneExpression(id) => (4, id.0),
    }
}

impl PartChase {
    /// Builds the index from a node's events, sorted by frame.
    fn new(events: &[(u64, GestureKind)], shared_bow: bool) -> Self {
        let mut chase = Self::default();
        let mut open: BTreeMap<u16, usize> = BTreeMap::new();
        for &(frame, kind) in events {
            if let GestureKind::NoteGlide {
                voice_slot,
                predecessor_tone_id,
                ..
            } = kind
                && open
                    .get(&voice_slot)
                    .is_none_or(|&i| chase.spans[i].tone != predecessor_tone_id)
            {
                continue;
            }
            match kind {
                GestureKind::NoteOn {
                    voice_slot,
                    voicing_id,
                    tone_id,
                    pitch_midi,
                    velocity,
                }
                | GestureKind::NoteGlide {
                    voice_slot,
                    voicing_id,
                    tone_id,
                    target_pitch_midi: pitch_midi,
                    velocity,
                    ..
                } => {
                    // A valid continuation or a stolen slot ends the former owner's span.
                    if let Some(prev) = open.insert(voice_slot, chase.spans.len()) {
                        chase.spans[prev].off = frame;
                        chase.spans[prev].ends_in_glide =
                            matches!(kind, GestureKind::NoteGlide { .. });
                    }
                    chase.spans.push(HeldSpan {
                        on: frame,
                        off: u64::MAX,
                        ends_in_glide: false,
                        slot: voice_slot,
                        voicing: voicing_id,
                        tone: tone_id,
                        pitch: pitch_midi,
                        velocity,
                    });
                }
                GestureKind::NoteOff {
                    voice_slot,
                    tone_id,
                    ..
                } => {
                    if let Some(&i) = open.get(&voice_slot)
                        && chase.spans[i].tone == tone_id
                    {
                        chase.spans[i].off = frame;
                        open.remove(&voice_slot);
                    }
                }
                GestureKind::ControlChange { cc, value } => chase
                    .controllers
                    .entry(cc)
                    .or_default()
                    .push((frame, value)),
                GestureKind::PitchBend { semitones } => chase.bends.push((frame, semitones)),
                GestureKind::Keyswitch { key } => chase.keyswitches.push((frame, key)),
                GestureKind::VoiceExpression {
                    voice_slot,
                    param,
                    value,
                } => chase
                    .expressions
                    .entry((voice_slot, param))
                    .or_default()
                    .push(ChaseRampPoint {
                        frame,
                        start_value: value,
                        target: value,
                        duration: 0,
                    }),
                GestureKind::VoiceExpressionRamp {
                    voice_slot,
                    param,
                    target,
                    duration_frames,
                } => {
                    let note_on = open
                        .get(&voice_slot)
                        .map(|&i| chase.spans[i].on)
                        .unwrap_or(0);
                    let list = chase.expressions.entry((voice_slot, param)).or_default();
                    let start_value = list
                        .last()
                        .filter(|prev| prev.frame >= note_on)
                        .map_or_else(
                            || default_voice_expr_value(param),
                            |prev| prev.value_at(frame).0,
                        );
                    list.push(ChaseRampPoint {
                        frame,
                        start_value,
                        target,
                        duration: duration_frames,
                    });
                }
                GestureKind::StringTechniqueSet { tone_id, technique } => {
                    chase.string_notes.entry(tone_id).or_default().technique =
                        Some((frame, technique));
                }
                GestureKind::StringBowTurn { tone_id, direction } => {
                    if !open.values().any(|&i| chase.spans[i].tone == tone_id) {
                        continue;
                    }
                    let note = chase.string_notes.entry(tone_id).or_default();
                    if shared_bow
                        && let Some((_, technique)) = note.technique
                        && technique.bow_span_id != 0
                    {
                        chase
                            .shared_bow_turns
                            .entry(technique.bow_span_id)
                            .or_default()
                            .push((frame, direction));
                    } else {
                        note.turns.push((frame, direction));
                    }
                }
                GestureKind::StringLaneRamp {
                    target,
                    param,
                    value,
                    duration_frames,
                } => {
                    let lanes = if let Some(id) = string_tone(target) {
                        &mut chase.string_notes.entry(id).or_default().lanes
                    } else {
                        &mut chase.string_lanes
                    };
                    let entries = lanes.entry((target, param)).or_default();
                    let start_value = entries.last().map_or_else(
                        || match target {
                            StringLaneTarget::ToneExpression(_) => default_voice_expr_value(param),
                            _ => default_string_lane_value(param),
                        },
                        |prev| prev.value_at(frame).0,
                    );
                    entries.push(ChaseRampPoint {
                        frame,
                        start_value,
                        target: value,
                        duration: duration_frames,
                    });
                }
                GestureKind::ParamSet { .. } | GestureKind::ParamLinearRamp { .. } => {}
            }
        }
        let mut latest = 0;
        chase.latest_off = chase
            .spans
            .iter()
            .map(|s| {
                latest = latest.max(s.chase_end());
                latest
            })
            .collect();
        // Most spans sounding at once: +1 at each start, -1 at each end, ends first.
        // Empty spans (a same-frame replacement) never contribute to a chase.
        let mut edges: Vec<(u64, i32)> = chase
            .spans
            .iter()
            .filter(|s| s.on < s.off)
            .flat_map(|s| [(s.on, 1), (s.off, -1)])
            .collect();
        edges.sort_unstable();
        let (mut sounding, mut most) = (0, 0);
        for (_, step) in edges {
            sounding += step;
            most = most.max(sounding);
        }
        let lanes: BTreeSet<ParamIdx> = chase.expressions.keys().map(|k| k.1).collect();
        let note_string_capacity = chase
            .string_notes
            .values()
            .map(|note| usize::from(note.technique.is_some()) + note.lanes.len() * 2)
            .max()
            .unwrap_or(0);
        chase.capacity = chase.controllers.len()
            + 2
            + chase.string_lanes.len() * 2
            + most as usize * (1 + lanes.len() * 2 + note_string_capacity);
        chase
    }

    /// Appends what is in force just before `frame`, in gesture-priority order.
    fn append_state(&self, frame: u64, out: &mut Vec<GestureEvent>) {
        fn last_before<T: Copy>(points: &[(u64, T)], frame: u64) -> Option<(u64, T)> {
            points[..points.partition_point(|p| p.0 < frame)]
                .last()
                .copied()
        }
        fn last_ramp_before(points: &[ChaseRampPoint], frame: u64) -> Option<ChaseRampPoint> {
            points[..points.partition_point(|p| p.frame < frame)]
                .last()
                .copied()
        }
        fn append_string_lanes(
            lanes: &StringLaneHistory,
            frame: u64,
            push: &mut impl FnMut(GestureKind),
        ) {
            for (&(target, param), points) in lanes {
                if let Some(p) = last_ramp_before(points, frame) {
                    let (cur, rem) = p.value_at(frame);
                    push(GestureKind::StringLaneRamp {
                        target,
                        param,
                        value: cur,
                        duration_frames: 0,
                    });
                    if rem > 0 {
                        push(GestureKind::StringLaneRamp {
                            target,
                            param,
                            value: p.target,
                            duration_frames: rem,
                        });
                    }
                }
            }
        }
        let mut push = |kind| {
            out.push(GestureEvent {
                sample_offset: 0,
                kind,
            })
        };
        if let Some((_, key)) = last_before(&self.keyswitches, frame) {
            push(GestureKind::Keyswitch { key });
        }
        let started = self.spans.partition_point(|s| s.on < frame);
        let first = self.latest_off[..started].partition_point(|&off| off <= frame);
        let held = || {
            self.spans[first..started]
                .iter()
                .filter(|s| s.chase_end() > frame)
        };
        for s in held() {
            if let Some(note) = self.string_notes.get(&s.tone)
                && let Some((at, mut technique)) = note.technique
                && at >= s.on
                && at < frame
            {
                let turns = self
                    .shared_bow_turns
                    .get(&technique.bow_span_id)
                    .unwrap_or(&note.turns);
                if let Some((_, direction)) = last_before(turns, frame) {
                    technique.bow_dir = direction;
                }
                push(GestureKind::StringTechniqueSet {
                    tone_id: s.tone,
                    technique,
                });
            }
        }
        append_string_lanes(&self.string_lanes, frame, &mut push);
        for s in held() {
            if let Some(note) = self.string_notes.get(&s.tone) {
                append_string_lanes(&note.lanes, frame, &mut push);
            }
        }
        for (&cc, points) in &self.controllers {
            if let Some((_, value)) = last_before(points, frame) {
                push(GestureKind::ControlChange { cc, value });
            }
        }
        if let Some((_, semitones)) = last_before(&self.bends, frame) {
            push(GestureKind::PitchBend { semitones });
        }
        for s in held() {
            push(GestureKind::NoteOn {
                voice_slot: s.slot,
                voicing_id: s.voicing,
                tone_id: s.tone,
                pitch_midi: s.pitch,
                velocity: s.velocity,
            });
        }
        for s in held() {
            let lanes = self
                .expressions
                .range((s.slot, ParamIdx(0))..=(s.slot, ParamIdx(u16::MAX)));
            for (&(voice_slot, param), points) in lanes {
                // Only expression sent to this note, not to an earlier one on its slot.
                if let Some(p) = last_ramp_before(points, frame).filter(|p| p.frame >= s.on) {
                    let (cur, rem) = p.value_at(frame);
                    push(GestureKind::VoiceExpression {
                        voice_slot,
                        param,
                        value: cur,
                    });
                    if rem > 0 {
                        push(GestureKind::VoiceExpressionRamp {
                            voice_slot,
                            param,
                            target: p.target,
                            duration_frames: rem,
                        });
                    }
                }
            }
        }
    }
}

struct AutomationPoint {
    frame: u64,
    value: f32,
    target: f32,
    duration: u32,
}

impl GestureSchedule {
    pub fn new(automations: &[AutomationSegment], spine: &FormSpine, rate: u32) -> Self {
        let mut schedule = Self {
            rate,
            tempo: TempoMap::new(spine),
            ..Self::default()
        };
        let mut by_node: BTreeMap<NodeId, Vec<&AutomationSegment>> = BTreeMap::new();
        for a in automations {
            by_node.entry(a.target_node).or_default().push(a);
        }
        for (node, mut segs) in by_node {
            segs.sort_by_key(|a| a.span.start);
            let list = schedule.events.entry(node).or_default();
            emit_automations_ordered(&segs, spine, rate, |f, k| list.push((f, k)));
        }
        for (&id, list) in &mut schedule.events {
            list.sort_by_key(|e| e.0);
            let lanes = schedule.lanes.entry(id).or_default();
            for &(frame, kind) in list.iter() {
                match kind {
                    GestureKind::ParamSet { param, value } => {
                        lanes.entry(param).or_default().push(AutomationPoint {
                            frame,
                            value,
                            target: value,
                            duration: 0,
                        })
                    }
                    GestureKind::ParamLinearRamp {
                        param,
                        target,
                        duration_frames,
                    } => {
                        let p = lanes.get_mut(&param).unwrap().last_mut().unwrap();
                        p.target = target;
                        p.duration = duration_frames;
                    }
                    _ => unreachable!(),
                }
            }
        }
        schedule
    }

    pub fn add_part(&mut self, node: NodeId, part: &PerformedPart) {
        let list = self.events.entry(node).or_default();
        emit_performed(part, self.rate, |frame, kind| list.push((frame, kind)));
        list.sort_by_key(|(frame, kind)| (*frame, gesture_priority(kind)));
        let shared_bow = part.string_target.is_some_and(|t| t.players == 1);
        self.chase.insert(node, PartChase::new(list, shared_bow));
    }

    pub fn last_event_frame(&self) -> Option<u64> {
        self.events
            .values()
            .filter_map(|events| events.last().map(|event| event.0))
            .max()
    }

    /// Deterministic 64-bit digest of all scheduled gestures targeting `node`
    /// (notes, glides, expressions, CCs, pitch bends, keyswitches, and automations).
    pub fn node_event_digest(&self, node: NodeId) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        mix(&mut h, b"mz-gestures-v1");
        mix(&mut h, &self.rate.to_le_bytes());
        if let Some(list) = self.events.get(&node) {
            mix(&mut h, &(list.len() as u64).to_le_bytes());
            for &(frame, kind) in list {
                mix(&mut h, &frame.to_le_bytes());
                match kind {
                    GestureKind::NoteOn {
                        voice_slot,
                        voicing_id,
                        tone_id,
                        pitch_midi,
                        velocity,
                    } => {
                        mix(&mut h, &[1]);
                        mix(&mut h, &voice_slot.to_le_bytes());
                        mix(&mut h, &voicing_id.0.to_le_bytes());
                        mix(&mut h, &tone_id.0.to_le_bytes());
                        mix(&mut h, &pitch_midi.to_bits().to_le_bytes());
                        mix(&mut h, &velocity.to_bits().to_le_bytes());
                    }
                    GestureKind::NoteGlide {
                        voice_slot,
                        voicing_id,
                        tone_id,
                        predecessor_tone_id,
                        target_pitch_midi,
                        glide_frames,
                        velocity,
                    } => {
                        mix(&mut h, &[2]);
                        mix(&mut h, &voice_slot.to_le_bytes());
                        mix(&mut h, &voicing_id.0.to_le_bytes());
                        mix(&mut h, &tone_id.0.to_le_bytes());
                        mix(&mut h, &predecessor_tone_id.0.to_le_bytes());
                        mix(&mut h, &target_pitch_midi.to_bits().to_le_bytes());
                        mix(&mut h, &glide_frames.to_le_bytes());
                        mix(&mut h, &velocity.to_bits().to_le_bytes());
                    }
                    GestureKind::NoteOff {
                        voice_slot,
                        tone_id,
                        release_velocity,
                    } => {
                        mix(&mut h, &[3]);
                        mix(&mut h, &voice_slot.to_le_bytes());
                        mix(&mut h, &tone_id.0.to_le_bytes());
                        mix(&mut h, &release_velocity.to_bits().to_le_bytes());
                    }
                    GestureKind::VoiceExpression {
                        voice_slot,
                        param,
                        value,
                    } => {
                        mix(&mut h, &[4]);
                        mix(&mut h, &voice_slot.to_le_bytes());
                        mix(&mut h, &param.0.to_le_bytes());
                        mix(&mut h, &value.to_bits().to_le_bytes());
                    }
                    GestureKind::ParamSet { param, value } => {
                        mix(&mut h, &[5]);
                        mix(&mut h, &param.0.to_le_bytes());
                        mix(&mut h, &value.to_bits().to_le_bytes());
                    }
                    GestureKind::ParamLinearRamp {
                        param,
                        target,
                        duration_frames,
                    } => {
                        mix(&mut h, &[6]);
                        mix(&mut h, &param.0.to_le_bytes());
                        mix(&mut h, &target.to_bits().to_le_bytes());
                        mix(&mut h, &duration_frames.to_le_bytes());
                    }
                    GestureKind::ControlChange { cc, value } => {
                        mix(&mut h, &[7, cc]);
                        mix(&mut h, &value.to_bits().to_le_bytes());
                    }
                    GestureKind::PitchBend { semitones } => {
                        mix(&mut h, &[8]);
                        mix(&mut h, &semitones.to_bits().to_le_bytes());
                    }
                    GestureKind::Keyswitch { key } => {
                        mix(&mut h, &[9, key]);
                    }
                    GestureKind::VoiceExpressionRamp {
                        voice_slot,
                        param,
                        target,
                        duration_frames,
                    } => {
                        mix(&mut h, &[10]);
                        mix(&mut h, &voice_slot.to_le_bytes());
                        mix(&mut h, &param.0.to_le_bytes());
                        mix(&mut h, &target.to_bits().to_le_bytes());
                        mix(&mut h, &duration_frames.to_le_bytes());
                    }
                    GestureKind::StringTechniqueSet { tone_id, technique } => {
                        mix(&mut h, &[11]);
                        mix(&mut h, &tone_id.0.to_le_bytes());
                        let stroke_tag: (u8, u8) = match technique.stroke {
                            None => (0, 0),
                            Some(muz_types::StringStroke::Legato) => (1, 0),
                            Some(muz_types::StringStroke::Detache) => (2, 0),
                            Some(muz_types::StringStroke::Martele) => (3, 0),
                            Some(muz_types::StringStroke::Marcato) => (4, 0),
                            Some(muz_types::StringStroke::Staccato) => (5, 0),
                            Some(muz_types::StringStroke::Spiccato) => (6, 0),
                            Some(muz_types::StringStroke::Sautille) => (7, 0),
                            Some(muz_types::StringStroke::Ricochet(n)) => (8, n),
                            Some(muz_types::StringStroke::Loure) => (9, 0),
                            Some(muz_types::StringStroke::TremoloMeasured) => (10, 0),
                            Some(muz_types::StringStroke::TremoloUnmeasured) => (11, 0),
                            Some(muz_types::StringStroke::ColLegnoBattuto) => (12, 0),
                            Some(muz_types::StringStroke::ColLegnoTratto) => (13, 0),
                            Some(muz_types::StringStroke::Pizzicato) => (14, 0),
                            Some(muz_types::StringStroke::SnapPizzicato) => (15, 0),
                            Some(muz_types::StringStroke::LeftHandPizzicato) => (16, 0),
                        };
                        mix(&mut h, &[stroke_tag.0, stroke_tag.1]);
                        let dir = match technique.bow_dir {
                            muz_types::BowDirection::Auto => 0,
                            muz_types::BowDirection::Down => 1,
                            muz_types::BowDirection::Up => 2,
                            muz_types::BowDirection::Retake => 3,
                        };
                        let cz = match technique.contact_zone {
                            muz_types::StringContactZone::Auto => 0,
                            muz_types::StringContactZone::Ordinario => 1,
                            muz_types::StringContactZone::SulPonticello => 2,
                            muz_types::StringContactZone::SulTasto => 3,
                            muz_types::StringContactZone::Flautando => 4,
                        };
                        let (sc0, sc1) = match technique.string_constraint {
                            muz_types::StringConstraint::Auto => (0, 0),
                            muz_types::StringConstraint::Required(s) => (1, s),
                            muz_types::StringConstraint::Prefer(s) => (2, s),
                            muz_types::StringConstraint::Open => (3, 0),
                            muz_types::StringConstraint::Stopped => (4, 0),
                        };
                        let (hm0, hm1) = match technique.harmonic {
                            muz_types::StringHarmonic::None => (0, 0),
                            muz_types::StringHarmonic::Natural(n) => (1, n),
                            muz_types::StringHarmonic::Artificial(iv) => (2, iv),
                        };
                        let vm = match technique.vibrato_mode {
                            muz_types::StringVibratoMode::Auto => 0,
                            muz_types::StringVibratoMode::Senza => 1,
                            muz_types::StringVibratoMode::Molto => 2,
                        };
                        let ms = match technique.mute {
                            muz_types::StringMuteState::Inherit => 0,
                            muz_types::StringMuteState::Off => 1,
                            muz_types::StringMuteState::On => 2,
                        };
                        mix(&mut h, &[dir, cz, sc0, sc1, hm0, hm1, vm, ms]);
                        mix(&mut h, &technique.bow_span_id.to_le_bytes());
                    }
                    GestureKind::StringLaneRamp {
                        target,
                        param,
                        value,
                        duration_frames,
                    } => {
                        mix(&mut h, &[12]);
                        let (tag, id) = lane_target_key(target);
                        mix(&mut h, &[tag]);
                        mix(&mut h, &id.to_le_bytes());
                        mix(&mut h, &param.0.to_le_bytes());
                        mix(&mut h, &value.to_bits().to_le_bytes());
                        mix(&mut h, &duration_frames.to_le_bytes());
                    }
                    GestureKind::StringBowTurn { tone_id, direction } => {
                        let dir = match direction {
                            BowDirection::Auto => 0,
                            BowDirection::Down => 1,
                            BowDirection::Up => 2,
                            BowDirection::Retake => 3,
                        };
                        mix(&mut h, &[13, dir]);
                        mix(&mut h, &tone_id.0.to_le_bytes());
                    }
                }
            }
        }
        h
    }

    /// Maximum simultaneous scratch demand including the state chase on a seek.
    pub fn block_capacity(&self, node: NodeId, frames: u32) -> usize {
        let mut peak = 0;
        if let Some(list) = self.events.get(&node) {
            let mut start = 0;
            for (end, &(frame, _)) in list.iter().enumerate() {
                while start <= end && frame - list[start].0 >= u64::from(frames) {
                    start += 1;
                }
                peak = peak.max(end + 1 - start);
            }
        }
        peak + self.lanes.get(&node).map_or(0, |lanes| lanes.len() * 2)
            + self.chase.get(&node).map_or(0, |chase| chase.capacity)
    }

    /// Appends events in `[start, start + frames)`, preserving simultaneous-event order.
    /// Reserve `block_capacity` on the caller’s scratch buffer before playback.
    pub fn events_for_block(
        &self,
        node: NodeId,
        start: u64,
        frames: u32,
        out: &mut Vec<GestureEvent>,
    ) {
        if let Some(list) = self.events.get(&node) {
            let index = list.partition_point(|e| e.0 < start);
            for &(at, kind) in &list[index..] {
                let offset = at - start;
                if offset >= u64::from(frames) {
                    break;
                }
                out.push(GestureEvent {
                    sample_offset: offset as u32,
                    kind,
                });
            }
        }
    }

    /// Event reader for a contiguous render, including its optional pre-roll.
    pub fn render_events(&self) -> impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>) + '_ {
        let mut first = None;
        move |id, slice, out| {
            if *first.get_or_insert(slice.start_frame) == slice.start_frame
                && slice.start_frame != 0
            {
                self.append_initial_state(id, slice.start_frame, out);
            }
            self.events_for_block(id, slice.start_frame, slice.frames, out);
        }
    }

    pub fn initial_state_at(&self, node: NodeId, frame: u64) -> Vec<GestureEvent> {
        let mut out = Vec::new();
        self.append_initial_state(node, frame, &mut out);
        out
    }

    /// Appends, at offset 0, the state `node` is in just before `frame`: automation lanes
    /// mid-ramp, then for its part the latched keyswitch, controller values (sustain
    /// included), pitch bend, notes still held and their per-voice expression. Events at
    /// `frame` itself are left to [`Self::events_for_block`]. Does not allocate beyond
    /// [`Self::block_capacity`].
    ///
    /// A held note is restarted at `frame`, so its attack is heard again; restoring the
    /// exact sound needs a kernel checkpoint.
    pub fn append_initial_state(&self, node: NodeId, frame: u64, out: &mut Vec<GestureEvent>) {
        let chase = self.chase.get(&node);
        let lanes_from = out.len();
        if let Some(chase) = chase {
            chase.append_state(frame, out);
        }
        // Keyswitch, controllers and bend come before parameters; notes come after.
        let notes_from = out[lanes_from..]
            .iter()
            .position(|e| matches!(e.kind, GestureKind::NoteOn { .. }))
            .map_or(out.len(), |i| lanes_from + i);
        let moved = out.len() - notes_from;
        if let Some(lanes) = self.lanes.get(&node) {
            for (&param, points) in lanes {
                let end = points.partition_point(|p| p.frame < frame);
                let Some(p) = points[..end].last() else {
                    continue;
                };
                let elapsed = frame - p.frame;
                let ramp = elapsed < u64::from(p.duration);
                let value = if ramp {
                    p.value + (p.target - p.value) * (elapsed as f32 / p.duration as f32)
                } else {
                    p.target
                };
                out.push(GestureEvent {
                    sample_offset: 0,
                    kind: GestureKind::ParamSet { param, value },
                });
                if ramp {
                    out.push(GestureEvent {
                        sample_offset: 0,
                        kind: GestureKind::ParamLinearRamp {
                            param,
                            target: p.target,
                            duration_frames: p.duration - elapsed as u32,
                        },
                    });
                }
            }
        }
        out[notes_from..].rotate_left(moved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Column, Insn, Kernel, PerformError, PerformOp, PerformProgram, builtin,
        lower_part_performed,
    };
    use muz_score::compile_source_str;
    use muz_types::*;

    #[test]
    fn verified_neighbor_offsets() {
        for offset in [-2, 2, i16::MIN] {
            let op = PerformOp::Kernel(Kernel {
                row: vec![Insn::Load {
                    dst: 0,
                    col: Column::Velocity,
                    offset,
                }],
                ..Default::default()
            });
            assert_eq!(
                PerformProgram {
                    radius: 1,
                    ops: vec![op],
                    ..Default::default()
                }
                .verify(),
                Err(PerformError::NeighborOutOfRadius {
                    neighbor_offset: offset,
                    radius: 1
                })
            );
        }
        assert!(
            PerformProgram {
                radius: 1,
                ops: vec![builtin::smooth_velocity(0.5)],
                ..Default::default()
            }
            .verify()
            .is_ok()
        );
    }

    #[test]
    fn glide_and_automation_cross_slice_boundary() {
        let span = TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(CANONICAL_PPQ),
        };
        let spine = FormSpine {
            sections: vec![SectionSpine {
                id: "s".into(),
                span,
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.),
                harmony: vec![],
                meter_changes: vec![],
            }],
            ..Default::default()
        };
        let tone = PerformedTone {
            tone_id: DefId(2),
            voicing_id: DefId(3),
            tick_span: span,
            onset: Seconds(0.125),
            release: Seconds(0.25),
            pitch_midi: 62.,
            velocity: 0.7,
            tie_from: Some(TieFrom {
                prev_tone: DefId(1),
                glide: Seconds(0.038),
            }),
            phones: vec![],
            lyric: String::new(),
        };
        let events = lower_to_gestures(&[tone], &[(0, true)], &[], None, &spine, 1000, 120, 130);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sample_offset, 5);
        assert!(matches!(
            events[0].kind,
            GestureKind::NoteGlide {
                glide_frames: 38,
                predecessor_tone_id: DefId(1),
                ..
            }
        ));
        let a = AutomationSegment {
            target_node: NodeId(2),
            node_path: String::new(),
            param: ParamIdx(1),
            span,
            from_value: 20.,
            to_value: 80.,
            smooth: false,
            waypoints: vec![],
        };
        let events = lower_to_gestures(&[], &[], &[a], Some(NodeId(2)), &spine, 1000, 0, 16);
        assert!(matches!(
            events[..],
            [
                GestureEvent {
                    sample_offset: 0,
                    kind: GestureKind::ParamSet { .. }
                },
                GestureEvent {
                    sample_offset: 0,
                    kind: GestureKind::ParamLinearRamp {
                        duration_frames: 500,
                        ..
                    }
                }
            ]
        ));
        assert_eq!(
            frame_to_transport_slice(&spine, 1000, 0, 500).end_tick,
            span.end
        );
    }

    #[test]
    fn tempo_map_inverts_all_section_laws() {
        let beat = CANONICAL_PPQ;
        let mut spine = FormSpine::default();
        for (i, tempo) in [
            TempoCurve::ConstantBpm(90.),
            TempoCurve::LinearRamp {
                start_bpm: 135.,
                end_bpm: 62.,
            },
            TempoCurve::PiecewisePoints(vec![
                (ScoreTick(9 * beat), 100., true),
                (ScoreTick(10 * beat), 172., false),
                (ScoreTick(11 * beat), 105., false),
            ]),
        ]
        .into_iter()
        .enumerate()
        {
            let start = i as i64 * 4 * beat;
            spine.sections.push(SectionSpine {
                id: i.to_string(),
                span: TickSpan {
                    start: ScoreTick(start),
                    end: ScoreTick(start + 4 * beat),
                },
                meter: Meter { beats: 4, unit: 4 },
                meter_changes: vec![],
                harmony: vec![],
                tempo,
            });
        }
        let map = TempoMap::new(&spine);
        for t in (0..12 * beat)
            .step_by(9151)
            .chain((0..=12).map(|n| n * beat))
        {
            let tick = ScoreTick(t);
            assert_eq!(map.seconds_to_tick(spine.ticks_to_seconds(tick)), tick);
        }
    }

    #[test]
    fn schedule_chases_ramps_and_indexes_long_timelines() {
        let spine = FormSpine {
            sections: vec![SectionSpine {
                id: "s".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(CANONICAL_PPQ),
                },
                meter: Meter { beats: 4, unit: 4 },
                meter_changes: vec![],
                harmony: vec![],
                tempo: TempoCurve::ConstantBpm(60.),
            }],
            ..Default::default()
        };
        let node = NodeId(1);
        let param = ParamIdx(3);
        let automation = AutomationSegment {
            target_node: node,
            node_path: String::new(),
            param,
            span: spine.sections[0].span,
            from_value: 2.,
            to_value: 6.,
            smooth: false,
            waypoints: vec![],
        };
        let mut schedule = GestureSchedule::new(&[automation], &spine, 1000);
        assert!(schedule.initial_state_at(node, 0).is_empty());
        assert_eq!(
            schedule.initial_state_at(node, 250),
            vec![
                GestureEvent {
                    sample_offset: 0,
                    kind: GestureKind::ParamSet { param, value: 3. }
                },
                GestureEvent {
                    sample_offset: 0,
                    kind: GestureKind::ParamLinearRamp {
                        param,
                        target: 6.,
                        duration_frames: 750
                    }
                }
            ]
        );
        assert_eq!(
            schedule.initial_state_at(node, 1200)[0].kind,
            GestureKind::ParamSet { param, value: 6. }
        );
        let frame = u64::from(u32::MAX) + 33;
        let kind = GestureKind::Keyswitch { key: 32 };
        let part = PerformedPart {
            extra_gestures: vec![(Seconds(frame as f64 / 1000.), kind)],
            ..Default::default()
        };
        schedule.add_part(node, &part);
        let mut out = Vec::with_capacity(schedule.block_capacity(node, 256));
        schedule.events_for_block(node, frame - 256, 256, &mut out);
        assert!(out.is_empty());
        schedule.events_for_block(node, frame - 1, 256, &mut out);
        assert_eq!(
            out,
            [GestureEvent {
                sample_offset: 1,
                kind
            }]
        );
    }

    #[test]
    fn full_perform_modifiers_mpe_and_gestures_lower_cleanly() {
        let src = r#"piece perf_demo
meter 4/4
tempo 120bpm
form verse:2

let mel = seq([
  note(E4, 2beats, velocity = 0.75).express({ brightness: [[0, 0.2], [1, 0.9]], pressure: 0.5, expression: 0.6, tuning: -0.25, volume: [[0, 0.5], [1, 1]], pan: -0.5, level: 0.8 }),
  note(G4, 2beats, velocity = 0.85)
]).with(humanize(timing = 6ms, velocity = 0.05, seed = 9), vibrato(rate = 5Hz, depth = 30c, delay = 100ms), pedal(gap = 30ms), releases(offset = 0, velocity = 0.4, dur = 50ms))

part lead : Poly = mel
part ks_part in verse#1 : Poly {
  score {
    | c4:q@ks(24)@cc(1, 0.7)@bend(-2st) d4:q |
  }
  with flam(offset = 20ms, velocity = 0.5), roll(2, 0.6, 1.0)
}
track lead_trk = lead -> synth.studio() -> master
automate lead_trk.instrument.cutoff_hz = curve([[0beats, 500Hz], [2beats, 2000Hz], [4beats, 1000Hz]], "smooth")
"#;
        let ws = compile_source_str("perf_demo.mz", src).expect("perf demo compiles");
        let performed_lead = lower_part_performed(
            &ws.parts["lead"].score,
            Some(&ws.parts["lead"].performance),
            &ws.topology.spine,
        )
        .unwrap();
        // 2 base notes + 2 release-noise tones = 4 tones
        assert_eq!(performed_lead.tones.len(), 4);
        let gestures = lower_performed_to_gestures(
            &performed_lead,
            &ws.topology.automations,
            None,
            &ws.topology.spine,
            48_000,
            0,
            48_000 * 4,
        );
        let node = ws.topology.tracks[0].instrument_node.unwrap();
        let mut schedule =
            GestureSchedule::new(&ws.topology.automations, &ws.topology.spine, 48000);
        schedule.add_part(node, &performed_lead);
        let mut block = Vec::with_capacity(schedule.block_capacity(node, 256));
        let capacity = block.capacity();
        let mut combined = Vec::new();
        for start in (0..48000 * 4).step_by(256) {
            block.clear();
            schedule.events_for_block(node, start, 256, &mut block);
            combined.extend(block.iter().map(|e| GestureEvent {
                sample_offset: start as u32 + e.sample_offset,
                ..*e
            }));
        }
        assert_eq!(combined, gestures);
        assert_eq!(capacity, block.capacity());
        assert!(
            gestures
                .iter()
                .any(|g| matches!(g.kind, GestureKind::ControlChange { cc: 64, .. }))
        );
        assert!(
            gestures
                .iter()
                .any(|g| matches!(g.kind, GestureKind::PitchBend { .. }))
        );
        assert!(gestures.iter().any(|g| matches!(
            g.kind,
            GestureKind::VoiceExpression {
                param: ParamIdx(7),
                ..
            }
        )));
        assert!(
            gestures
                .iter()
                .any(|g| matches!(g.kind, GestureKind::ParamLinearRamp { .. }))
        );

        let scalar = |slot, expected| {
            gestures.iter().any(|event| {
                matches!(
                    event.kind,
                    GestureKind::VoiceExpression { param: ParamIdx(param), value, .. }
                        if param == slot && value == expected
                )
            })
        };
        assert!(scalar(6, 0.2));
        assert!(scalar(0, 0.5));
        assert!(scalar(1, -0.5));
        assert!(scalar(4, 0.8));
        assert!(scalar(2, 0.6));
        assert!(scalar(3, -0.25));
        let unexpressed = performed_lead
            .tones
            .iter()
            .zip(&performed_lead.allocations)
            .find(|(tone, _)| tone.pitch_midi == 67.)
            .unwrap();
        let onset = (unexpressed.0.onset.0 * 48000.).round() as u32;
        assert!(!gestures.iter().any(|event| matches!(
            event.kind, GestureKind::VoiceExpression { voice_slot, .. }
            if voice_slot == unexpressed.1.0 && event.sample_offset == onset
        )));

        let performed_ks = lower_part_performed(
            &ws.parts["ks_part"].score,
            Some(&ws.parts["ks_part"].performance),
            &ws.topology.spine,
        )
        .unwrap();
        let ks_gestures = lower_performed_to_gestures(
            &performed_ks,
            &[],
            None,
            &ws.topology.spine,
            48_000,
            0,
            48_000 * 4,
        );
        let keyswitch_node = NodeId(node.0 + 1000);
        schedule.add_part(keyswitch_node, &performed_ks);
        let mut scheduled = Vec::new();
        schedule.events_for_block(keyswitch_node, 0, 48_000 * 4, &mut scheduled);
        assert_eq!(scheduled, ks_gestures);
        assert!(
            ks_gestures
                .iter()
                .any(|g| matches!(g.kind, GestureKind::Keyswitch { key: 24 }))
        );
        assert!(
            ks_gestures
                .iter()
                .any(|g| matches!(g.kind, GestureKind::ControlChange { cc: 1, .. }))
        );
        assert!(ks_gestures.iter().any(|g| matches!(g.kind, GestureKind::PitchBend { semitones, .. } if (semitones - (-2.0)).abs() < 1e-4)));
    }
    #[test]
    fn scheduled_strum_swing_pocket_and_slur_reach_gestures() {
        let ws = compile_source_str(
            "timing.mz",
            r#"
piece timing
meter 4/4
tempo 120bpm
form verse:1
part lead in verse : Poly {
  score { | [c4 e4]:e g4:e a4:q | }
  with strum(down 4ms), pocket(10ms), swing(60%), slur(20ms)
}
"#,
        )
        .unwrap();
        let performed = lower_part_performed(
            &ws.parts["lead"].score,
            Some(&ws.parts["lead"].performance),
            &ws.topology.spine,
        )
        .unwrap();
        let node = NodeId(1);
        let mut schedule = GestureSchedule::new(&[], &ws.topology.spine, 1000);
        schedule.add_part(node, &performed);
        let mut events = Vec::new();
        schedule.events_for_block(node, 0, 2000, &mut events);
        assert!(events.iter().any(|e| e.sample_offset == 10
            && matches!(
                e.kind,
                GestureKind::NoteOn {
                    pitch_midi: 60.,
                    ..
                }
            )));
        assert!(events.iter().any(|e| e.sample_offset == 14
            && matches!(
                e.kind,
                GestureKind::NoteOn {
                    pitch_midi: 64.,
                    ..
                }
            )));
        assert!(events.iter().any(|e| e.sample_offset == 310
            && matches!(
                e.kind,
                GestureKind::NoteGlide {
                    target_pitch_midi: 67.,
                    glide_frames: 20,
                    ..
                }
            )));
    }

    #[test]
    fn smooth_curve_subdivides_with_smoothstep_while_linear_stays_flat() {
        let spine = FormSpine {
            sections: vec![SectionSpine {
                id: "s".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(4 * CANONICAL_PPQ),
                },
                meter: Meter { beats: 4, unit: 4 },
                meter_changes: vec![],
                harmony: vec![],
                tempo: TempoCurve::ConstantBpm(60.),
            }],
            ..Default::default()
        };
        let node = NodeId(7);
        let p_smooth = ParamIdx(0);
        let p_linear = ParamIdx(1);
        let smooth_seg = AutomationSegment {
            target_node: node,
            node_path: "trk.smooth".into(),
            param: p_smooth,
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(CANONICAL_PPQ),
            },
            from_value: 0.0,
            to_value: 1.0,
            smooth: true,
            waypoints: vec![
                (ScoreTick(0), 0.0, true),
                (ScoreTick(CANONICAL_PPQ), 1.0, true),
            ],
        };
        let linear_seg = AutomationSegment {
            target_node: node,
            node_path: "trk.linear".into(),
            param: p_linear,
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(CANONICAL_PPQ),
            },
            from_value: 0.0,
            to_value: 1.0,
            smooth: false,
            waypoints: vec![
                (ScoreTick(0), 0.0, true),
                (ScoreTick(CANONICAL_PPQ), 1.0, true),
            ],
        };
        let rate = 1000;
        let smooth_events = lower_to_gestures(
            &[],
            &[],
            std::slice::from_ref(&smooth_seg),
            Some(node),
            &spine,
            rate,
            0,
            1001,
        );
        let linear_events = lower_to_gestures(
            &[],
            &[],
            std::slice::from_ref(&linear_seg),
            Some(node),
            &spine,
            rate,
            0,
            1001,
        );

        let smooth_ramps: Vec<_> = smooth_events
            .iter()
            .filter(|e| matches!(e.kind, GestureKind::ParamLinearRamp { .. }))
            .collect();
        let linear_ramps: Vec<_> = linear_events
            .iter()
            .filter(|e| matches!(e.kind, GestureKind::ParamLinearRamp { .. }))
            .collect();
        assert!(
            smooth_ramps.len() >= 8,
            "expected smooth curve to subdivide into >= 8 linear ramp pieces, got {}",
            smooth_ramps.len()
        );
        assert_eq!(linear_ramps.len(), 1, "linear curve must emit 1 flat ramp");

        // Verify schedule chasing at 25%, 50%, 75% matches Hermite smoothstep t*t*(3 - 2*t)
        let sched = GestureSchedule::new(&[smooth_seg, linear_seg], &spine, rate);
        let chased = |param: ParamIdx, at: u64| -> f32 {
            sched
                .initial_state_at(node, at)
                .into_iter()
                .find_map(|e| match e.kind {
                    GestureKind::ParamSet { param: p, value } if p == param => Some(value),
                    _ => None,
                })
                .expect("expected chased ParamSet")
        };
        // Smoothstep(0.25) = 0.15625, Linear(0.25) = 0.25
        assert!((chased(p_smooth, 250) - 0.15625).abs() < 0.01);
        assert!((chased(p_linear, 250) - 0.25).abs() < 1e-4);
        // Smoothstep(0.50) = 0.50
        assert!((chased(p_smooth, 500) - 0.50).abs() < 0.01);
        // Smoothstep(0.75) = 0.84375, Linear(0.75) = 0.75
        assert!((chased(p_smooth, 750) - 0.84375).abs() < 0.01);
        assert!((chased(p_linear, 750) - 0.75).abs() < 1e-4);
    }
}
