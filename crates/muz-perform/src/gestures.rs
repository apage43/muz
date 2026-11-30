use super::PerformedTone;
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
    for a in automations
        .iter()
        .filter(|a| target_node.is_none_or(|id| id == a.target_node))
    {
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
    events.sort_by_key(|e| e.sample_offset);
    events
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PerformError, PerformOp, PerformProgram};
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
}
