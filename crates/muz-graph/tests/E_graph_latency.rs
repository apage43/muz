//! Offline renders are aligned to the timeline whatever latency the graph
//! contains: master, stems and node captures start on the requested frame,
//! stems sum to the master, events follow the audio they act on, and a kernel
//! that changes its latency is noticed.
#![allow(non_snake_case)]

mod E_graph_support;
use E_graph_support::*;
use muz_graph::{GraphError, LatencyChange, LiveMixOverride};
use muz_perform::GestureSchedule;
use muz_types::*;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

/// Track `ta` (clicks through a 240-frame look-ahead), dry track `tb`, track
/// `tc` (an instrument that is itself 8 frames late), into a master bus with
/// a 100-frame look-ahead insert.
fn three_tracks(clicks: &[u64], insert: Arc<AtomicU32>) -> Session {
    let mut s = Session::new();
    let a = s.instrument(Clicks {
        id: NodeId(1),
        frames: clicks.to_vec(),
        amp: 1.,
        latency: 0,
    });
    let a_fx = s.effect(Lookahead::shared(NodeId(2), insert));
    let b = s.instrument(Clicks {
        id: NodeId(3),
        frames: clicks.to_vec(),
        amp: 0.5,
        latency: 0,
    });
    let c = s.instrument(Clicks {
        id: NodeId(4),
        frames: clicks.to_vec(),
        amp: 0.25,
        latency: 8,
    });
    let bus = s.effect(Pass(NodeId(5)));
    let bus_fx = s.effect(Lookahead::new(NodeId(6), 100));
    s.track("ta", a, &[a_fx], Some(bus));
    s.track("tb", b, &[], Some(bus));
    s.track("tc", c, &[], Some(bus));
    s.master(bus, &[bus_fx]);
    s
}

fn fixed(frames: u32) -> Arc<AtomicU32> {
    Arc::new(AtomicU32::new(frames))
}

#[test]
fn master_starts_on_the_timeline_and_keeps_its_last_frame() {
    // A click on the first frame and one on the very last frame requested.
    let (topo, mut exec) = three_tracks(&[0, 500, 999], fixed(240)).build();
    assert_eq!(exec.total_latency_frames(), 340);
    let (left, right) = exec
        .try_render_with_events(&topo.spine, RATE, 0, 1000, no_events, None)
        .unwrap();
    assert_eq!(left.len(), 1000);
    assert_eq!(left, right);
    assert_eq!(non_zero(&left), [(0, 1.75), (500, 1.75), (999, 1.75)]);
}

#[test]
fn the_spine_render_entry_point_is_aligned_too() {
    let (topo, mut exec) = three_tracks(&[0, 999], fixed(240)).build();
    let (left, _) = exec
        .try_render(&topo.spine, RATE, 0, 1000, |_, _| vec![], None)
        .unwrap();
    assert_eq!(non_zero(&left), [(0, 1.75), (999, 1.75)]);
}

#[test]
fn stems_are_aligned_and_sum_to_master() {
    let (topo, mut exec) = three_tracks(&[0, 700, 999], fixed(240)).build();
    let mut stems = BTreeMap::new();
    let master = exec
        .try_render_with_events(&topo.spine, RATE, 0, 1000, no_events, Some(&mut stems))
        .unwrap();
    for (name, amp) in [("ta", 1.), ("tb", 0.5), ("tc", 0.25)] {
        assert_eq!(stems[name].0.len(), 1000, "{name}");
        assert_eq!(
            non_zero(&stems[name].0),
            [(0, amp), (700, amp), (999, amp)],
            "stem {name} must carry no latency of its own chain"
        );
    }
    for i in 0..1000 {
        let sum = stems["ta"].0[i] + stems["tb"].0[i] + stems["tc"].0[i];
        assert_eq!(sum, master.0[i], "frame {i}");
    }
}

#[test]
fn split_calls_continue_one_aligned_stream() {
    let clicks = [0, 255, 256, 300, 999, 1000, 1700];
    let (topo, mut whole) = three_tracks(&clicks, fixed(240)).build();
    let mut whole_stems = BTreeMap::new();
    let expected = whole
        .try_render_with_events(
            &topo.spine,
            RATE,
            0,
            2000,
            no_events,
            Some(&mut whole_stems),
        )
        .unwrap();

    let (topo, mut parts) = three_tracks(&clicks, fixed(240)).build();
    let mut stems = BTreeMap::new();
    let mut master = (Vec::new(), Vec::new());
    for (start, frames) in [(0, 300), (300, 1), (301, 699), (1000, 1000)] {
        let (l, r) = parts
            .try_render_with_events(
                &topo.spine,
                RATE,
                start,
                frames,
                no_events,
                Some(&mut stems),
            )
            .unwrap();
        master.0.extend(l);
        master.1.extend(r);
    }
    assert_eq!(master, expected);
    assert_eq!(stems, whole_stems);
}

/// Ramp -> 240-frame look-ahead -> gain -> master. The gain opens with a
/// `ParamSet` on timeline frame `open`. `parallel` adds a silent second
/// track so the graph has chains to run side by side.
fn automated(
    open: u64,
    parallel: bool,
) -> (
    Session,
    impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
) {
    let mut s = Session::new();
    let source = s.instrument(Ramp(NodeId(1)));
    let delay = s.effect(Lookahead::new(NodeId(2), 240));
    let gain = s.effect(Gain {
        id: NodeId(3),
        gain: 0.,
    });
    let bus = s.effect(Pass(NodeId(4)));
    s.track("t", source, &[delay, gain], Some(bus));
    if parallel {
        let silent = s.instrument(Clicks {
            id: NodeId(5),
            frames: vec![],
            amp: 0.,
            latency: 0,
        });
        s.track("u", silent, &[], Some(bus));
    }
    s.master(bus, &[]);
    let events = move |id: NodeId, slice: TransportSlice, out: &mut Vec<GestureEvent>| {
        let end = slice.start_frame + u64::from(slice.frames);
        if id == NodeId(3) && (slice.start_frame..end).contains(&open) {
            out.push(GestureEvent {
                sample_offset: (open - slice.start_frame) as u32,
                kind: GestureKind::ParamSet {
                    param: ParamIdx(0),
                    value: 1.,
                },
            });
        }
    };
    (s, events)
}

#[test]
fn events_follow_the_audio_through_upstream_latency() {
    let (session, events) = automated(1000, false);
    let (topo, mut exec) = session.build();
    let (left, _) = exec
        .try_render_with_events(&topo.spine, RATE, 0, 2000, events, None)
        .unwrap();
    for (i, &value) in left.iter().enumerate() {
        let expected = if i >= 1000 { ramp_value(i as u64) } else { 0. };
        assert_eq!(value, expected, "frame {i}");
    }
}

#[test]
fn each_node_is_asked_for_a_contiguous_timeline_from_the_origin() {
    // A stream that starts mid-timeline: every node's first slice starts on
    // the origin, including the gain that sits behind 240 frames of latency.
    let (session, mut events) = automated(5600, false);
    let (topo, mut exec) = session.build();
    let slices = Mutex::new(BTreeMap::<NodeId, Vec<TransportSlice>>::new());
    let (left, _) = exec
        .try_render_with_events(
            &topo.spine,
            RATE,
            5000,
            1000,
            |id, slice, out| {
                slices.lock().unwrap().entry(id).or_default().push(slice);
                events(id, slice, out);
            },
            None,
        )
        .unwrap();
    for (i, &value) in left.iter().enumerate() {
        let frame = 5000 + i as u64;
        let expected = if frame >= 5600 { ramp_value(frame) } else { 0. };
        assert_eq!(value, expected, "frame {frame}");
    }
    let slices = slices.into_inner().unwrap();
    assert_eq!(slices.len(), 4);
    for (id, seen) in &slices {
        assert_eq!(seen[0].start_frame, 5000, "{id:?} starts on the origin");
        for pair in seen.windows(2) {
            assert_eq!(
                pair[1].start_frame,
                pair[0].start_frame + u64::from(pair[0].frames),
                "{id:?} sees a contiguous timeline"
            );
        }
    }
    // The gain is asked 240 frames less far than the instrument in front of it.
    let end = |id| {
        let last = slices[&NodeId(id)].last().unwrap();
        last.start_frame + u64::from(last.frames)
    };
    assert_eq!(end(1), 6240);
    assert_eq!(end(3), 6000);
}

#[test]
fn scheduled_render_shifts_automation_and_matches_the_block_path() {
    let (session, _) = automated(0, true);
    let mut session = session;
    // One beat is 24,000 frames: the step lands on timeline frame 36,000.
    session.topo.automations.push(AutomationSegment {
        target_node: NodeId(3),
        node_path: "t.gain".into(),
        param: ParamIdx(0),
        span: TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(CANONICAL_PPQ * 2),
        },
        from_value: 0.,
        to_value: 1.,
        smooth: false,
        waypoints: vec![
            (ScoreTick(0), 0., false),
            (ScoreTick(CANONICAL_PPQ * 3 / 2), 1., false),
        ],
    });
    let schedule = GestureSchedule::new(&session.topo.automations, &session.topo.spine, RATE);
    let (_, mut exec) = session.build();
    let frames = 256 * 32 * 5 + 3;
    let (left, _) = exec
        .try_render_scheduled(&schedule, RATE, 0, frames)
        .unwrap();
    assert_eq!(left.len(), frames);
    assert_pipeline_ran(&exec);
    for (i, &value) in left.iter().enumerate() {
        let expected = if i >= 36_000 {
            ramp_value(i as u64)
        } else {
            0.
        };
        assert_eq!(value, expected, "frame {i}");
    }
    // A continuation through the block API stays on the same stream.
    let (tail, _) = exec
        .try_render_with_events(
            &schedule.tempo,
            RATE,
            frames as u64,
            500,
            |id, t, out| schedule.events_for_block(id, t.start_frame, t.frames, out),
            None,
        )
        .unwrap();
    for (i, &value) in tail.iter().enumerate() {
        assert_eq!(value, ramp_value((frames + i) as u64));
    }
}

#[test]
fn scheduled_render_chases_automation_for_latent_nodes_on_a_seek() {
    let (mut session, _) = automated(0, true);
    session.topo.automations.push(AutomationSegment {
        target_node: NodeId(3),
        node_path: "t.gain".into(),
        param: ParamIdx(0),
        span: TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(CANONICAL_PPQ),
        },
        from_value: 1.,
        to_value: 1.,
        smooth: false,
        waypoints: vec![(ScoreTick(0), 1., false)],
    });
    let schedule = GestureSchedule::new(&session.topo.automations, &session.topo.spine, RATE);
    let (_, mut exec) = session.build();
    // The only automation point lies before the seek; it must still apply.
    let (left, _) = exec
        .try_render_scheduled(&schedule, RATE, 9000, 600)
        .unwrap();
    for (i, &value) in left.iter().enumerate() {
        assert_eq!(value, ramp_value(9000 + i as u64), "frame {i}");
    }
}

#[test]
fn node_captures_are_aligned_and_replay_as_frozen_stems() {
    let clicks = [0, 700, 999];
    let (topo, mut exec) = three_tracks(&clicks, fixed(240)).build();
    let mut captures = BTreeMap::from([(NodeId(2), (Vec::new(), Vec::new()))]);
    let master = exec
        .try_render_with_events_and_nodes(
            &topo.spine,
            RATE,
            0,
            1000,
            no_events,
            None,
            Some(&mut captures),
        )
        .unwrap();
    let capture = captures.remove(&NodeId(2)).unwrap();
    assert_eq!(non_zero(&capture.0), [(0, 1.), (700, 1.), (999, 1.)]);

    let (topo, mut frozen) = three_tracks(&clicks, fixed(240)).build();
    frozen.set_frozen_stem(NodeId(2), Arc::new(capture));
    assert!(!frozen.is_slot_needed(NodeId(1)));
    let replay = frozen
        .try_render_with_events(&topo.spine, RATE, 0, 1000, no_events, None)
        .unwrap();
    assert_eq!(replay, master);
}

#[test]
fn latency_change_between_offline_calls_is_an_error_then_recompensated() {
    let insert = fixed(240);
    let (topo, mut exec) = three_tracks(&[0, 700], insert.clone()).build();
    exec.try_render_with_events(&topo.spine, RATE, 0, 512, no_events, None)
        .unwrap();
    insert.store(40, Ordering::Relaxed);
    let change = LatencyChange {
        node: NodeId(2),
        from_frames: 240,
        to_frames: 40,
    };
    assert_eq!(
        exec.try_render_with_events(&topo.spine, RATE, 512, 512, no_events, None),
        Err(GraphError::LatencyChanged(change))
    );
    // Compensation was rebuilt; a restarted render is aligned again.
    assert_eq!(exec.total_latency_frames(), 140);
    assert_eq!(exec.graph().node_arrival_frames(NodeId(5)), Some(40));
    exec.reset_all(RATE);
    let (left, _) = exec
        .try_render_with_events(&topo.spine, RATE, 0, 1000, no_events, None)
        .unwrap();
    assert_eq!(non_zero(&left), [(0, 1.75), (700, 1.75)]);
}

#[test]
fn latency_change_in_the_middle_of_a_render_is_an_error() {
    let insert = fixed(240);
    let (topo, mut exec) = three_tracks(&[0], insert.clone()).build();
    let result = exec.try_render_with_events(
        &topo.spine,
        RATE,
        0,
        8192,
        |_, slice, _| {
            if slice.start_frame >= 2048 {
                insert.store(16, Ordering::Relaxed);
            }
        },
        None,
    );
    assert_eq!(
        result,
        Err(GraphError::LatencyChanged(LatencyChange {
            node: NodeId(2),
            from_frames: 240,
            to_frames: 16,
        }))
    );
    assert_eq!(exec.total_latency_frames(), 116);
}

#[test]
fn latency_change_between_scheduled_calls_is_an_error() {
    let insert = fixed(240);
    let session = three_tracks(&[0], insert.clone());
    let schedule = GestureSchedule::new(&[], &session.topo.spine, RATE);
    let (_, mut exec) = session.build();
    let frames = 256 * 32 * 6;
    exec.try_render_scheduled(&schedule, RATE, 0, frames)
        .unwrap();
    assert_pipeline_ran(&exec);
    insert.store(16, Ordering::Relaxed);
    assert!(matches!(
        exec.try_render_scheduled(&schedule, RATE, frames as u64, frames),
        Err(GraphError::LatencyChanged(change)) if change.node == NodeId(2)
    ));
    assert_eq!(exec.total_latency_frames(), 116);
    // Noticed before anything was processed, so a new stream may start.
    exec.reset_all(RATE);
    let (left, _) = exec.try_render_scheduled(&schedule, RATE, 0, 1000).unwrap();
    assert_eq!(non_zero(&left), [(0, 1.75)]);
}

#[test]
fn latency_change_inside_the_offline_pipeline_is_an_error_and_needs_a_reset() {
    let mut s = Session::new();
    let a = s.instrument(Clicks {
        id: NodeId(1),
        frames: vec![0],
        amp: 1.,
        latency: 0,
    });
    let a_fx = s.effect(Shifting {
        inner: Lookahead::new(NodeId(2), 240),
        after: 100,
        to: 16,
    });
    let b = s.instrument(Clicks {
        id: NodeId(3),
        frames: vec![0],
        amp: 0.5,
        latency: 0,
    });
    let bus = s.effect(Pass(NodeId(4)));
    s.track("ta", a, &[a_fx], Some(bus));
    s.track("tb", b, &[], Some(bus));
    s.master(bus, &[]);
    let schedule = GestureSchedule::new(&[], &s.topo.spine, RATE);
    let (_, mut exec) = s.build();
    assert!(matches!(
        exec.try_render_scheduled(&schedule, RATE, 0, 256 * 32 * 6),
        Err(GraphError::LatencyChanged(change))
            if change == LatencyChange { node: NodeId(2), from_frames: 240, to_frames: 16 }
    ));
    assert_eq!(exec.total_latency_frames(), 16);
    // The stages stopped at different batches: nothing renders until a reset.
    assert_eq!(
        exec.try_render_scheduled(&schedule, RATE, 0, 1000),
        Err(GraphError::ResetRequired)
    );
    exec.reset_all(RATE);
    let (left, _) = exec.try_render_scheduled(&schedule, RATE, 0, 1000).unwrap();
    assert_eq!(non_zero(&left), [(0, 1.5)]);
}

#[test]
fn graph_owner_can_recompensate_on_request() {
    let insert = fixed(240);
    let (_, mut exec) = three_tracks(&[0], insert.clone()).build();
    assert_eq!(exec.refresh_latency(), None);
    // ta -> bus is edge 1, tb -> bus edge 2, tc -> bus edge 3.
    assert_eq!(exec.graph().edge_compensation_frames, [0, 0, 240, 232, 0]);
    let digest = exec.graph().node_input_digest(NodeId(6));
    insert.store(8, Ordering::Relaxed);
    assert_eq!(
        exec.refresh_latency(),
        Some(LatencyChange {
            node: NodeId(2),
            from_frames: 240,
            to_frames: 8,
        })
    );
    assert_eq!(exec.refresh_latency(), None);
    assert_eq!(exec.graph().edge_compensation_frames, [0, 0, 8, 0, 0]);
    assert_eq!(
        exec.graph().node_output_latency_frames(NodeId(6)),
        Some(108)
    );
    assert_eq!(exec.total_latency_frames(), 108);
    assert_ne!(exec.graph().node_input_digest(NodeId(6)), digest);
}

#[test]
fn live_blocks_absorb_a_latency_change() {
    let insert = fixed(240);
    let (topo, mut exec) = three_tracks(&[0, 100], insert.clone()).build();
    let mixes = BTreeMap::<NodeId, LiveMixOverride>::new();
    let live = |exec: &mut muz_graph::GraphExecutor, start: u64| {
        let (mut l, mut r) = ([0.; 256], [0.; 256]);
        exec.try_render_block_live(
            &topo.spine,
            RATE,
            start,
            256,
            no_events,
            &mixes,
            &[],
            &mut l,
            &mut r,
            &mut [],
            &mut [],
        )
        .unwrap();
        l
    };
    live(&mut exec, 0);
    insert.store(8, Ordering::Relaxed);
    live(&mut exec, 256);
    assert_eq!(exec.total_latency_frames(), 108);
    // From a clean state, live output trails the transport by that total.
    exec.reset_all(RATE);
    let block = live(&mut exec, 0);
    assert_eq!(non_zero(&block), [(108, 1.75), (208, 1.75)]);
}

#[test]
fn reset_at_another_rate_refreshes_compensation() {
    let mut s = Session::new();
    let source = s.instrument(Clicks {
        id: NodeId(1),
        frames: vec![0],
        amp: 1.,
        latency: 0,
    });
    let fx = s.effect(RateLatency {
        id: NodeId(2),
        rate: 48_000,
    });
    let bus = s.effect(Pass(NodeId(3)));
    s.track("t", source, &[fx], Some(bus));
    s.master(bus, &[]);
    let (_, mut exec) = s.build();
    assert_eq!(exec.total_latency_frames(), 48);
    exec.reset_all(96_000);
    assert_eq!(exec.total_latency_frames(), 96);
}

#[test]
fn cache_captures_include_audio_outside_the_aligned_output_interval() {
    use muz_graph::RangeRequest;
    let clicks = [0, 700, 999, 1000, 1099, 1100];
    let (topo, mut exec) = three_tracks(&clicks, fixed(240)).build();
    let schedule = GestureSchedule::new(&[], &topo.spine, RATE);
    let mut aligned = BTreeMap::from([(NodeId(2), Default::default())]);
    let mut raw = aligned.clone();
    let output = exec
        .render_exact(
            &schedule,
            RATE,
            RangeRequest::new(0..1000)
                .node_captures(&mut aligned)
                .stem_captures(&mut raw),
            None,
        )
        .unwrap();
    assert_eq!(
        non_zero(&aligned[&NodeId(2)].0),
        [(0, 1.), (700, 1.), (999, 1.)]
    );
    let stem = raw.remove(&NodeId(2)).unwrap();
    assert_eq!(stem.0.len(), 1340);
    assert_eq!(
        non_zero(&stem.0),
        [(240, 1.), (940, 1.), (1239, 1.), (1240, 1.), (1339, 1.)]
    );
    exec.set_cached_stem(NodeId(2), Arc::new(stem));
    let replay = exec
        .render_exact(&schedule, RATE, RangeRequest::new(0..1000), None)
        .unwrap();
    assert_eq!(output.master, replay.master);
}
