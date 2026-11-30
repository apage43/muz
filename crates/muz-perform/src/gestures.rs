use super::{PerformedPart, PerformedTone};
use muz_score::{ExpressCurve, expression_lane_slot};
use muz_types::{
    AutomationSegment, FormSpine, GestureEvent, GestureKind, NodeId, ParamIdx, ScoreTick, Seconds,
    TransportSlice,
};
use std::collections::BTreeSet;

pub fn seconds_to_tick(spine: &FormSpine, target: Seconds) -> ScoreTick {
    let mut lo = 0;
    let mut hi = spine.sections.last().map_or(0, |s| s.span.end.0.max(0));
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if spine.ticks_to_seconds(ScoreTick(mid)).0 < target.0 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let prev = ScoreTick(lo.saturating_sub(1).max(0));
    if (spine.ticks_to_seconds(prev).0 - target.0).abs()
        < (spine.ticks_to_seconds(ScoreTick(lo)).0 - target.0).abs()
    {
        prev
    } else {
        ScoreTick(lo)
    }
}

pub fn frame_to_transport_slice(
    spine: &FormSpine,
    sample_rate: u32,
    start_frame: u64,
    frames: u32,
) -> TransportSlice {
    let tick = |f: u64| seconds_to_tick(spine, Seconds(f as f64 / sample_rate.max(1) as f64));
    TransportSlice {
        start_tick: tick(start_frame),
        end_tick: tick(start_frame.saturating_add(frames.into())),
        start_frame,
        frames,
    }
}

fn emit_automations(
    automations: &[AutomationSegment],
    target_node: Option<NodeId>,
    spine: &FormSpine,
    sample_rate: u32,
    start_frame: u64,
    frames: u32,
    events: &mut Vec<GestureEvent>,
) {
    let frame = |t: Seconds| (t.0 * sample_rate as f64).round() as u64;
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

    for a in automations
        .iter()
        .filter(|a| target_node.is_none_or(|id| id == a.target_node))
    {
        if !a.waypoints.is_empty() {
            for (idx, &(tick, val, smooth)) in a.waypoints.iter().enumerate() {
                let t0 = frame(spine.ticks_to_seconds(tick));
                emit(
                    t0,
                    GestureKind::ParamSet {
                        param: a.param,
                        value: val,
                    },
                );
                if smooth {
                    if let Some(&(next_tick, next_val, _)) = a.waypoints.get(idx + 1) {
                        let t1 = frame(spine.ticks_to_seconds(next_tick));
                        if t1 > t0 {
                            emit(
                                t0,
                                GestureKind::ParamLinearRamp {
                                    param: a.param,
                                    target: next_val,
                                    duration_frames: (t1 - t0).min(u32::MAX.into()) as u32,
                                },
                            );
                        }
                    }
                }
            }
            continue;
        }
        let start = frame(spine.ticks_to_seconds(a.span.start));
        let end = frame(spine.ticks_to_seconds(a.span.end));
        emit(
            start,
            GestureKind::ParamSet {
                param: a.param,
                value: a.from_value,
            },
        );
        if a.smooth && end > start {
            emit(
                start,
                GestureKind::ParamLinearRamp {
                    param: a.param,
                    target: a.to_value,
                    duration_frames: (end - start).min(u32::MAX.into()) as u32,
                },
            );
        } else {
            emit(
                end,
                GestureKind::ParamSet {
                    param: a.param,
                    value: a.to_value,
                },
            );
        }
    }
}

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
    let frame = |t: Seconds| (t.0 * sample_rate as f64).round() as u64;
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
            if is_glide {
                GestureKind::NoteGlide {
                    voice_slot,
                    voicing_id,
                    tone_id,
                    target_pitch_midi: t.pitch_midi,
                    glide_frames: t
                        .tie_from
                        .map_or(0, |tie| frame(tie.glide).min(u32::MAX.into()) as u32),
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
        emit(
            onset,
            GestureKind::VoiceExpression {
                voice_slot,
                param: ParamIdx(0),
                value: velocity,
            },
        );
        if !sustained.contains(&tone_id) {
            emit(
                frame(t.release).max(onset),
                GestureKind::NoteOff {
                    voice_slot,
                    tone_id,
                    release_velocity: 0.,
                },
            );
        }
    }
    emit_automations(
        automations,
        target_node,
        spine,
        sample_rate,
        start_frame,
        frames,
        &mut events,
    );
    events.sort_by_key(|e| e.sample_offset);
    events
}

fn gesture_priority(kind: &GestureKind) -> u8 {
    match kind {
        GestureKind::Keyswitch { .. } => 0,
        GestureKind::ControlChange { .. } | GestureKind::PitchBend { .. } => 1,
        GestureKind::ParamSet { .. } | GestureKind::ParamLinearRamp { .. } => 2,
        GestureKind::NoteOn { .. } | GestureKind::NoteGlide { .. } => 3,
        GestureKind::VoiceExpression { .. } => 4,
        GestureKind::NoteOff { .. } => 5,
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
    let mut events = lower_to_gestures(
        &performed.tones,
        &performed.allocations,
        automations,
        target_node,
        spine,
        sample_rate,
        start_frame,
        frames,
    );
    let frame = |t: Seconds| (t.0 * sample_rate as f64).round() as u64;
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

    // Emit timed CC / PitchBend / Keyswitch gestures
    for &(at_s, kind) in &performed.extra_gestures {
        emit(frame(at_s), kind);
    }

    // Emit per-note MPE VoiceExpression curves (brightness/pressure/expression/tuning)
    for (t, &(voice_slot, _)) in performed.tones.iter().zip(&performed.allocations) {
        let Some(meta) = performed.tone_meta.get(&t.tone_id) else {
            continue;
        };
        let dur_s = (t.release.0 - t.onset.0).max(0.0);
        for (lane_name, curve) in &meta.express {
            let Some(slot) = expression_lane_slot(lane_name) else {
                continue;
            };
            match curve {
                ExpressCurve::Scalar(v) => {
                    emit(
                        frame(t.onset),
                        GestureKind::VoiceExpression {
                            voice_slot,
                            param: ParamIdx(slot),
                            value: *v,
                        },
                    );
                }
                ExpressCurve::Piecewise(_) => {
                    let steps = ((dur_s / 0.015).ceil() as usize).clamp(2, 64);
                    for s in 0..=steps {
                        let u = s as f32 / steps as f32;
                        let at_s = Seconds(t.onset.0 + dur_s * u as f64);
                        emit(
                            frame(at_s),
                            GestureKind::VoiceExpression {
                                voice_slot,
                                param: ParamIdx(slot),
                                value: curve.sample(u),
                            },
                        );
                    }
                }
            }
        }
    }

    events.sort_by_key(|e| (e.sample_offset, gesture_priority(&e.kind)));
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PerformError, PerformOp, PerformProgram, lower_part_performed};
    use muz_score::compile_source_str;
    use muz_types::*;

    #[test]
    fn verified_neighbor_offsets() {
        for offset in [-2, 2, i16::MIN] {
            let op = PerformOp::LoadVelocity {
                neighbor_offset: offset,
                register: 0,
            };
            assert_eq!(
                PerformProgram {
                    radius: 1,
                    ops: vec![op]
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
                ops: vec![PerformOp::NeighborVelocitySmooth { weight: 0.5 }]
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
        };
        let events = lower_to_gestures(&[tone], &[(0, true)], &[], None, &spine, 1000, 120, 130);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].sample_offset, 5);
        assert!(matches!(
            events[0].kind,
            GestureKind::NoteGlide {
                glide_frames: 38,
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
            smooth: true,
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
    fn full_perform_modifiers_mpe_and_gestures_lower_cleanly() {
        let src = r#"piece perf_demo
meter 4/4
tempo 120bpm
form verse:2

let mel = seq([
  note(E4, 2beats, velocity = 0.75).express({ brightness: [[0, 0.2], [1, 0.9]], pressure: 0.5 }),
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
            &ws.parts["lead"],
            ws.part_performance.get("lead"),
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
        assert!(gestures.iter().any(|g| matches!(g.kind, GestureKind::ControlChange { cc: 64, .. })));
        assert!(gestures.iter().any(|g| matches!(g.kind, GestureKind::PitchBend { .. })));
        assert!(gestures.iter().any(|g| matches!(g.kind, GestureKind::VoiceExpression { param: ParamIdx(1), .. })));
        assert!(gestures.iter().any(|g| matches!(g.kind, GestureKind::ParamLinearRamp { .. })));

        let performed_ks = lower_part_performed(
            &ws.parts["ks_part"],
            ws.part_performance.get("ks_part"),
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
        assert!(ks_gestures.iter().any(|g| matches!(g.kind, GestureKind::Keyswitch { key: 24 })));
        assert!(ks_gestures.iter().any(|g| matches!(g.kind, GestureKind::ControlChange { cc: 1, .. })));
        assert!(ks_gestures.iter().any(|g| matches!(g.kind, GestureKind::PitchBend { semitones, .. } if (semitones - (-2.0)).abs() < 1e-4)));
    }
}
