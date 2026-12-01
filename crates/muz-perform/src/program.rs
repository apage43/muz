use super::PerformedTone;
use muz_score::{PartPerformanceData, PerformModifier, ScoreGesture, TonePerformanceMeta};
use muz_types::{CANONICAL_PPQ, DefId, FormSpine, GestureKind, ScoreTick, Seconds, TieFrom};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub enum PerformOp {
    HumanizeTiming { max_seconds: f64, seed: u64 },
    HumanizeVelocity { max_delta: f32, seed: u64 },
    SwingEighths { ratio: f64 },
    SwingGrid { ratio: f64, grid_ticks: i64 },
    Displace { offset_seconds: f64 },
    Rubato { amount_seconds: f64, period_beats: f64 },
    GateScale { factor: f64 },
    AccentBarStart { boost: f32 },
    NeighborVelocitySmooth { weight: f32 },
    LoadVelocity { register: u8, neighbor_offset: i16 },
    MixVelocity { register: u8, weight: f32 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum PerformError {
    NeighborOutOfRadius { neighbor_offset: i16, radius: u8 },
    InvalidOperand,
    InvalidRegister(u8),
    UninitializedRegister(u8),
}

pub struct PerformProgram {
    pub radius: u8,
    pub ops: Vec<PerformOp>,
}

fn noise(tone: &PerformedTone, seed: u64) -> f64 {
    let mut bits = (seed ^ tone.voicing_id.0.rotate_left(23) ^ tone.tone_id.0)
        .wrapping_add(0x9e3779b97f4a7c15);
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((bits ^ (bits >> 31)) >> 11) as f64 / (1u64 << 52) as f64 - 1.
}

impl PerformProgram {
    pub fn verify(&self) -> Result<(), PerformError> {
        let mut initialized = [false; 8];
        for &op in &self.ops {
            let offset = match op {
                PerformOp::NeighborVelocitySmooth { .. } => 1,
                PerformOp::LoadVelocity {
                    neighbor_offset, ..
                } => neighbor_offset,
                _ => 0,
            };
            if offset.unsigned_abs() > self.radius.into() {
                return Err(PerformError::NeighborOutOfRadius {
                    neighbor_offset: offset,
                    radius: self.radius,
                });
            }
            match op {
                PerformOp::LoadVelocity { register, .. } => {
                    *initialized
                        .get_mut(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))? = true
                }
                PerformOp::MixVelocity { register, .. } => {
                    if !*initialized
                        .get(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))?
                    {
                        return Err(PerformError::UninitializedRegister(register));
                    }
                }
                _ => {}
            }
            let valid = match op {
                PerformOp::HumanizeTiming { max_seconds: v, .. }
                | PerformOp::GateScale { factor: v } => v.is_finite() && v >= 0.,
                PerformOp::SwingEighths { ratio } => (0.0..=1.0).contains(&ratio),
                PerformOp::SwingGrid { ratio, grid_ticks } => {
                    (0.0..=1.0).contains(&ratio) && grid_ticks > 0
                }
                PerformOp::Displace { offset_seconds } => offset_seconds.is_finite(),
                PerformOp::Rubato {
                    amount_seconds,
                    period_beats,
                } => amount_seconds.is_finite() && period_beats.is_finite() && period_beats > 0.0,
                PerformOp::HumanizeVelocity { max_delta, .. } => {
                    max_delta.is_finite() && max_delta >= 0.
                }
                PerformOp::AccentBarStart { boost } => boost.is_finite(),
                PerformOp::NeighborVelocitySmooth { weight }
                | PerformOp::MixVelocity { weight, .. } => (0.0..=1.0).contains(&weight),
                PerformOp::LoadVelocity { .. } => true,
            };
            if !valid {
                return Err(PerformError::InvalidOperand);
            }
        }
        Ok(())
    }

    pub fn execute(
        &self,
        tones: &mut [PerformedTone],
        spine: &FormSpine,
    ) -> Result<(), PerformError> {
        self.verify()?;
        let prior: Vec<_> = if self.ops.iter().any(|op| {
            matches!(
                op,
                PerformOp::LoadVelocity { .. } | PerformOp::NeighborVelocitySmooth { .. }
            )
        }) {
            tones.iter().map(|t| t.velocity).collect()
        } else {
            Vec::new()
        };
        for (i, t) in tones.iter_mut().enumerate() {
            let mut registers = [0.0; 8];
            for &op in &self.ops {
                let tick = t.tick_span.start;
                match op {
                    PerformOp::HumanizeTiming { max_seconds, seed } => {
                        let shift = (max_seconds * noise(t, seed)).max(-t.onset.0);
                        t.onset.0 += shift;
                        t.release.0 += shift;
                    }
                    PerformOp::HumanizeVelocity { max_delta, seed } => {
                        t.velocity = (t.velocity + max_delta * noise(t, seed) as f32).clamp(0., 1.)
                    }
                    PerformOp::SwingEighths { ratio }
                        if tick.0.rem_euclid(CANONICAL_PPQ) == CANONICAL_PPQ / 2 =>
                    {
                        let swung = ScoreTick(
                            tick.0 - CANONICAL_PPQ / 2
                                + (CANONICAL_PPQ as f64 * ratio).round() as i64,
                        );
                        let shift =
                            spine.ticks_to_seconds(swung).0 - spine.ticks_to_seconds(tick).0;
                        t.onset.0 += shift;
                        t.release.0 += shift;
                    }
                    PerformOp::SwingEighths { .. } => {}
                    PerformOp::SwingGrid { ratio, grid_ticks } => {
                        let pair_ticks = grid_ticks * 2;
                        if pair_ticks > 0 && tick.0.rem_euclid(pair_ticks) == grid_ticks {
                            let swung = ScoreTick(
                                tick.0 - grid_ticks
                                    + (pair_ticks as f64 * ratio).round() as i64,
                            );
                            let shift =
                                spine.ticks_to_seconds(swung).0 - spine.ticks_to_seconds(tick).0;
                            t.onset.0 = (t.onset.0 + shift).max(0.0);
                            t.release.0 = (t.release.0 + shift).max(t.onset.0);
                        }
                    }
                    PerformOp::Displace { offset_seconds } => {
                        let shift = offset_seconds.max(-t.onset.0);
                        t.onset.0 += shift;
                        t.release.0 += shift;
                    }
                    PerformOp::Rubato {
                        amount_seconds,
                        period_beats,
                    } => {
                        let beats = tick.0 as f64 / CANONICAL_PPQ as f64;
                        let phase = std::f64::consts::TAU * beats / period_beats;
                        let shift = (amount_seconds * phase.sin()).max(-t.onset.0);
                        t.onset.0 += shift;
                        t.release.0 += shift;
                    }
                    PerformOp::GateScale { factor } => {
                        t.release.0 = t.onset.0 + (t.release.0 - t.onset.0).max(0.) * factor
                    }
                    PerformOp::AccentBarStart { boost } => {
                        if spine.sections.iter().any(|s| {
                            tick >= s.span.start
                                && tick < s.span.end
                                && (tick.0 - s.span.start.0) % s.meter.bar_ticks().0 == 0
                        }) {
                            t.velocity = (t.velocity + boost).clamp(0., 1.);
                        }
                    }
                    PerformOp::NeighborVelocitySmooth { weight } => {
                        let neighbors = [i.checked_sub(1), Some(i + 1)];
                        let mut sum = 0.;
                        let mut count = 0;
                        for v in neighbors.into_iter().flatten().filter_map(|n| prior.get(n)) {
                            sum += v;
                            count += 1;
                        }
                        if count > 0 {
                            t.velocity += (sum / count as f32 - t.velocity) * weight;
                        }
                    }
                    PerformOp::LoadVelocity {
                        register,
                        neighbor_offset,
                    } => {
                        registers[register as usize] = i
                            .checked_add_signed(neighbor_offset as isize)
                            .and_then(|j| prior.get(j))
                            .copied()
                            .unwrap_or(prior[i]);
                    }
                    PerformOp::MixVelocity { register, weight } => {
                        t.velocity += (registers[register as usize] - t.velocity) * weight
                    }
                }
            }
        }
        Ok(())
    }
}

/// Complete lowered performance stream for a single part, including voice allocations,
/// per-tone MPE expression/articulation metadata, and timed CC/PitchBend/Keyswitch gestures.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformedPart {
    pub tones: Vec<PerformedTone>,
    pub allocations: Vec<(u16, bool)>,
    pub tone_meta: BTreeMap<DefId, TonePerformanceMeta>,
    pub extra_gestures: Vec<(Seconds, GestureKind)>,
}

/// Executes all `.mz` `with ...` performance modifiers and attaches score-level & per-tone
/// CC, PitchBend, Keyswitch, and MPE expression gestures.
pub fn apply_part_performance(
    tones: &mut Vec<PerformedTone>,
    perf: &PartPerformanceData,
    spine: &FormSpine,
) -> Vec<(Seconds, GestureKind)> {
    let mut extra_gestures: Vec<(Seconds, GestureKind)> = Vec::new();
    let mut ops: Vec<PerformOp> = Vec::new();
    let mut next_synth_id: u64 = 1_000_000_000;

    for m in &perf.modifiers {
        match m {
            PerformModifier::Humanize {
                timing_s,
                velocity,
                seed,
            } => {
                if *timing_s > 0.0 {
                    ops.push(PerformOp::HumanizeTiming {
                        max_seconds: *timing_s,
                        seed: *seed,
                    });
                }
                if *velocity > 0.0 {
                    ops.push(PerformOp::HumanizeVelocity {
                        max_delta: *velocity,
                        seed: seed.wrapping_add(17),
                    });
                }
            }
            PerformModifier::Swing { ratio, grid_beats } => {
                let grid_ticks = (*grid_beats * CANONICAL_PPQ as f64).round().max(1.0) as i64;
                ops.push(PerformOp::SwingGrid {
                    ratio: *ratio,
                    grid_ticks,
                });
            }
            PerformModifier::Displace { offset_s } => {
                ops.push(PerformOp::Displace {
                    offset_seconds: *offset_s,
                });
            }
            PerformModifier::Rubato {
                amount_s,
                period_beats,
            } => {
                ops.push(PerformOp::Rubato {
                    amount_seconds: *amount_s,
                    period_beats: *period_beats,
                });
            }
            PerformModifier::AccentBarStart { boost } => {
                ops.push(PerformOp::AccentBarStart { boost: *boost });
            }
            _ => {}
        }
    }

    if !ops.is_empty() {
        let prog = PerformProgram { radius: 1, ops };
        let _ = prog.execute(tones, spine);
    }

    // Apply structural & gesture-emitting modifiers in declared order
    for m in &perf.modifiers {
        match m {
            PerformModifier::Groove {
                timing_offsets_s,
                velocity_scales,
                grid_beats,
            } => {
                let grid_ticks = (*grid_beats * CANONICAL_PPQ as f64).round().max(1.0) as i64;
                for t in tones.iter_mut() {
                    let step = (t.tick_span.start.0.div_euclid(grid_ticks)) as usize;
                    if !timing_offsets_s.is_empty() {
                        let off = timing_offsets_s[step % timing_offsets_s.len()].max(-t.onset.0);
                        t.onset.0 += off;
                        t.release.0 += off;
                    }
                    if !velocity_scales.is_empty() {
                        let sc = velocity_scales[step % velocity_scales.len()];
                        t.velocity = (t.velocity * sc).clamp(0.0, 1.0);
                    }
                }
            }
            PerformModifier::Dynamics {
                start_scale,
                end_scale,
            } => {
                if tones.len() >= 2 {
                    let t0 = tones.first().unwrap().onset.0;
                    let t1 = tones.last().unwrap().onset.0;
                    let span = (t1 - t0).max(1e-6);
                    for t in tones.iter_mut() {
                        let u = ((t.onset.0 - t0) / span).clamp(0.0, 1.0) as f32;
                        let sc = start_scale + (end_scale - start_scale) * u;
                        t.velocity = (t.velocity * sc).clamp(0.0, 1.0);
                    }
                }
            }
            PerformModifier::Flam {
                grace_offset_s,
                velocity_scale,
            } => {
                let mut expanded = Vec::with_capacity(tones.len() * 2);
                for t in tones.iter() {
                    let mut grace = t.clone();
                    grace.tone_id = DefId(next_synth_id);
                    next_synth_id += 1;
                    grace.voicing_id = DefId(next_synth_id);
                    next_synth_id += 1;
                    grace.onset = Seconds((t.onset.0 - *grace_offset_s).max(0.0));
                    grace.release = Seconds(t.onset.0.max(grace.onset.0 + 0.01));
                    grace.velocity = (t.velocity * *velocity_scale).clamp(0.05, 1.0);
                    grace.tie_from = None;
                    expanded.push(grace);
                    expanded.push(t.clone());
                }
                *tones = expanded;
            }
            PerformModifier::Roll {
                subdivisions,
                start_vel_scale,
                end_vel_scale,
            } => {
                let n = (*subdivisions).max(2);
                let mut expanded = Vec::with_capacity(tones.len() * n as usize);
                for t in tones.iter() {
                    let dur = (t.release.0 - t.onset.0).max(0.01);
                    let step = dur / n as f64;
                    for k in 0..n {
                        let mut hit = t.clone();
                        if k > 0 {
                            hit.tone_id = DefId(next_synth_id);
                            next_synth_id += 1;
                            hit.voicing_id = DefId(next_synth_id);
                            next_synth_id += 1;
                            hit.tie_from = None;
                        }
                        let u = k as f32 / (n - 1) as f32;
                        let sc = start_vel_scale + (end_vel_scale - start_vel_scale) * u;
                        hit.onset = Seconds(t.onset.0 + k as f64 * step);
                        hit.release = Seconds(t.onset.0 + (k + 1) as f64 * step * 0.9);
                        hit.velocity = (t.velocity * sc).clamp(0.05, 1.0);
                        expanded.push(hit);
                    }
                }
                *tones = expanded;
            }
            PerformModifier::Releases {
                release_pitch_offset,
                velocity_scale,
                duration_s,
            } => {
                let mut extra = Vec::with_capacity(tones.len());
                for t in tones.iter() {
                    let mut rel = t.clone();
                    rel.tone_id = DefId(next_synth_id);
                    next_synth_id += 1;
                    rel.voicing_id = DefId(next_synth_id);
                    next_synth_id += 1;
                    rel.onset = t.release;
                    rel.release = Seconds(t.release.0 + duration_s.max(0.01));
                    rel.pitch_midi = t.pitch_midi + *release_pitch_offset;
                    rel.velocity = (t.velocity * *velocity_scale).clamp(0.05, 1.0);
                    rel.tie_from = None;
                    extra.push(rel);
                }
                tones.extend(extra);
                tones.sort_by(|a, b| a.onset.0.total_cmp(&b.onset.0));
            }
            PerformModifier::Slur { glide_s } => {
                // Only tie/slur consecutive notes when the gap between previous note end
                // and next note start is <= 0.125 beats (never across rests — avoids stuck notes).
                const MAX_SLUR_GAP_TICKS: i64 = CANONICAL_PPQ / 8;
                for idx in 1..tones.len() {
                    if tones[idx].voicing_id != tones[idx - 1].voicing_id
                        && tones[idx].tie_from.is_none()
                    {
                        let prev = &tones[idx - 1];
                        let has_tick_spans = prev.tick_span.end.0 > prev.tick_span.start.0
                            || tones[idx].tick_span.start.0 > 0;
                        let within_gap = if has_tick_spans {
                            let gap_ticks = tones[idx].tick_span.start.0 - prev.tick_span.end.0;
                            gap_ticks <= MAX_SLUR_GAP_TICKS
                        } else {
                            let beat_s = (spine
                                .ticks_to_seconds(ScoreTick(CANONICAL_PPQ))
                                .0
                                - spine.ticks_to_seconds(ScoreTick::ZERO).0)
                                .max(0.05);
                            (tones[idx].onset.0 - prev.release.0) <= 0.125 * beat_s + 1e-6
                        };
                        if within_gap {
                            let prev_id = prev.tone_id;
                            tones[idx].tie_from = Some(TieFrom {
                                prev_tone: prev_id,
                                glide: Seconds(*glide_s),
                            });
                        }
                    }
                }
            }
            PerformModifier::Pedal {
                cc,
                re_pedal_gap_s,
                half_pedal,
            } => {
                let mut seen_onsets: Vec<f64> = Vec::new();
                for t in tones.iter() {
                    if seen_onsets
                        .last()
                        .is_none_or(|&prev| (t.onset.0 - prev).abs() > 0.01)
                    {
                        seen_onsets.push(t.onset.0);
                    }
                }
                for (idx, &on) in seen_onsets.iter().enumerate() {
                    if idx > 0 {
                        let lift_at = (on - *re_pedal_gap_s).max(0.0);
                        extra_gestures.push((
                            Seconds(lift_at),
                            GestureKind::ControlChange {
                                cc: *cc,
                                value: 0.0,
                            },
                        ));
                    }
                    extra_gestures.push((
                        Seconds(on),
                        GestureKind::ControlChange {
                            cc: *cc,
                            value: *half_pedal,
                        },
                    ));
                }
                if let Some(last_rel) = tones.iter().map(|t| t.release.0).reduce(f64::max) {
                    extra_gestures.push((
                        Seconds(last_rel),
                        GestureKind::ControlChange {
                            cc: *cc,
                            value: 0.0,
                        },
                    ));
                }
            }
            PerformModifier::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } => {
                let depth_st = (*depth_cents / 100.0) as f32;
                for t in tones.iter() {
                    let dur = t.release.0 - t.onset.0;
                    if dur <= *delay_s + 0.02 || *rate_hz <= 0.0 {
                        continue;
                    }
                    let start = t.onset.0 + *delay_s;
                    let step = (1.0 / (rate_hz * 8.0)).clamp(0.005, 0.025);
                    let mut cur = start;
                    while cur < t.release.0 {
                        let elapsed = cur - start;
                        let ramp = (elapsed / 0.12).clamp(0.0, 1.0) as f32;
                        let semitones =
                            depth_st * ramp * (std::f64::consts::TAU * rate_hz * elapsed).sin() as f32;
                        extra_gestures.push((Seconds(cur), GestureKind::PitchBend { semitones }));
                        cur += step;
                    }
                    extra_gestures.push((Seconds(t.release.0), GestureKind::PitchBend { semitones: 0.0 }));
                }
            }
            _ => {}
        }
    }

    // Score-level explicit gestures
    for g in &perf.gestures {
        match *g {
            ScoreGesture::ControlChange { at, cc, value } => {
                extra_gestures.push((
                    spine.ticks_to_seconds(at),
                    GestureKind::ControlChange { cc, value },
                ));
            }
            ScoreGesture::PitchBend { at, semitones } => {
                extra_gestures.push((
                    spine.ticks_to_seconds(at),
                    GestureKind::PitchBend { semitones },
                ));
            }
            ScoreGesture::Keyswitch { at, key } => {
                extra_gestures.push((
                    spine.ticks_to_seconds(at),
                    GestureKind::Keyswitch { key },
                ));
            }
        }
    }

    // Per-tone articulation/CC/bend/keyswitch gestures
    for t in tones.iter() {
        if let Some(meta) = perf.tone_meta.get(&t.tone_id) {
            if let Some(ks) = meta.keyswitch {
                extra_gestures.push((t.onset, GestureKind::Keyswitch { key: ks }));
            }
            for &(cc, value) in &meta.cc {
                extra_gestures.push((t.onset, GestureKind::ControlChange { cc, value }));
            }
            if let Some(st) = meta.bend_semitones {
                extra_gestures.push((t.onset, GestureKind::PitchBend { semitones: st }));
                extra_gestures.push((t.release, GestureKind::PitchBend { semitones: 0.0 }));
            }
        }
    }

    extra_gestures
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{DefId, Seconds, TickSpan};

    #[test]
    fn immutable_neighbor_window_and_register_validation() {
        let tone = PerformedTone {
            tone_id: DefId(0),
            voicing_id: DefId(1),
            tick_span: TickSpan::default(),
            onset: Seconds(1.),
            release: Seconds(2.),
            pitch_midi: 60.,
            velocity: 0.,
            tie_from: None,
            phones: vec![],
            lyric: String::new(),
        };
        let mut tones = vec![tone; 4];
        tones[0].velocity = 1.;
        let copy = [
            PerformOp::LoadVelocity {
                register: 0,
                neighbor_offset: -1,
            },
            PerformOp::MixVelocity {
                register: 0,
                weight: 1.,
            },
        ];
        let program = PerformProgram {
            radius: 1,
            ops: copy.repeat(2),
        };
        program.execute(&mut tones, &FormSpine::default()).unwrap();
        assert_eq!(
            tones.iter().map(|t| t.velocity).collect::<Vec<_>>(),
            [1., 1., 0., 0.]
        );
        assert_eq!(
            PerformProgram {
                radius: 1,
                ops: vec![copy[1]]
            }
            .verify(),
            Err(PerformError::UninitializedRegister(0))
        );
        assert_eq!(
            PerformProgram {
                radius: 1,
                ops: vec![PerformOp::LoadVelocity {
                    register: 8,
                    neighbor_offset: 0
                }]
            }
            .verify(),
            Err(PerformError::InvalidRegister(8))
        );
    }

    #[test]
    fn slur_ties_adjacent_notes_but_never_across_rests() {
        let mk_tone = |id: u64, start_beats: f64, end_beats: f64, pitch: f64| PerformedTone {
            tone_id: DefId(id),
            voicing_id: DefId(id),
            tick_span: TickSpan {
                start: ScoreTick((start_beats * CANONICAL_PPQ as f64).round() as i64),
                end: ScoreTick((end_beats * CANONICAL_PPQ as f64).round() as i64),
            },
            onset: Seconds(start_beats * 0.5),
            release: Seconds(end_beats * 0.5),
            pitch_midi: pitch,
            velocity: 0.8,
            tie_from: None,
            phones: vec![],
            lyric: String::new(),
        };
        // Note 0 -> Note 1: gap = 0.08 beats (<= 0.125 beats, typical 92% gate) -> MUST slur
        // Note 1 -> Note 2: gap = 0.5 beats (rest) -> MUST NOT slur
        // Note 2 -> Note 3: gap = 0.125 beats (exact boundary) -> MUST slur
        let mut tones = vec![
            mk_tone(1, 0.0, 0.92, 60.0),
            mk_tone(2, 1.0, 1.92, 62.0),
            mk_tone(3, 2.5, 3.0, 64.0),
            mk_tone(4, 3.125, 4.0, 65.0),
        ];
        let perf = PartPerformanceData {
            modifiers: vec![PerformModifier::Slur { glide_s: 0.03 }],
            ..Default::default()
        };
        apply_part_performance(&mut tones, &perf, &FormSpine::default());
        assert!(tones[0].tie_from.is_none());
        assert_eq!(tones[1].tie_from.map(|t| t.prev_tone), Some(DefId(1)));
        assert!(
            tones[2].tie_from.is_none(),
            "slur must not tie across a rest (> 0.125 beats)"
        );
        assert_eq!(tones[3].tie_from.map(|t| t.prev_tone), Some(DefId(3)));
    }
}
