//! The executor's side of the kernel contract: blocks a kernel declared
//! silent are skipped until input or an event arrives, and the block size is
//! a setting under which renders and exact ranges keep their guarantees.
#![allow(non_snake_case)]

mod E_graph_support;
use E_graph_support::*;
use muz_graph::{
    CheckpointStore, GraphError, GraphExecutor, MAX_BLOCK_FRAMES, RangeRequest, RangeStart,
};
use muz_kernels::instantiate_kernel;
use muz_perform::{GestureSchedule, PerformedPart};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::*;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

/// Pass-through that counts its blocks and the largest one, and (when
/// `sleeps`) reports `Tail::Silent` after a block of silent input.
struct Sleepy {
    id: NodeId,
    sleeps: bool,
    calls: Arc<AtomicUsize>,
    largest: Arc<AtomicUsize>,
    gain: f32,
}
impl SnapshotBlob for Sleepy {
    fn snapshot_byte_len(&self) -> usize {
        0
    }
    fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
        Ok(0)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
        Ok(())
    }
}
impl AudioKernel for Sleepy {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.largest.fetch_max(audio.frames, Ordering::Relaxed);
        for event in events {
            if let GestureKind::ParamSet { value, .. } = event.kind {
                self.gain = value;
            }
        }
        let mut quiet = true;
        for i in 0..audio.frames {
            for ch in 0..2 {
                let x = audio.inputs[ch][i];
                quiet &= x == 0.;
                audio.outputs[ch][i] = self.gain * x;
            }
        }
        ProcessStatus::silent_if(self.sleeps && quiet)
    }
}

struct Counters {
    calls: Arc<AtomicUsize>,
    largest: Arc<AtomicUsize>,
}

/// Clicks at `clicks` through `Sleepy` and a 37-frame look-ahead into a
/// master bus.
fn session(clicks: &[u64], sleeps: bool) -> (SessionTopology, GraphExecutor, Counters) {
    let counters = Counters {
        calls: Arc::default(),
        largest: Arc::default(),
    };
    let mut s = Session::new();
    let source = s.instrument(Clicks {
        id: NodeId(1),
        frames: clicks.to_vec(),
        amp: 1.,
        latency: 0,
    });
    let sleepy = s.effect(Sleepy {
        id: NodeId(2),
        sleeps,
        calls: counters.calls.clone(),
        largest: counters.largest.clone(),
        gain: 1.,
    });
    let look = s.effect(Lookahead::new(NodeId(3), 37));
    let bus = s.effect(Pass(NodeId(4)));
    s.track("t", source, &[sleepy, look], Some(bus));
    s.master(bus, &[]);
    let (topo, exec) = s.build();
    (topo, exec, counters)
}

#[test]
fn X_kernels_silent_kernels_are_skipped_until_input_or_an_event() {
    let clicks = [0, 256 * 30 + 5];
    let frames = 256 * 40;
    // A ParamSet to the sleeping node in block 20 wakes it for that block.
    let events = |id: NodeId, slice: TransportSlice, out: &mut Vec<GestureEvent>| {
        let at = 256 * 20 + 9;
        if id == NodeId(2) && (slice.start_frame..slice.start_frame + 256).contains(&at) {
            out.push(GestureEvent {
                sample_offset: (at - slice.start_frame) as u32,
                kind: GestureKind::ParamSet {
                    param: ParamIdx(0),
                    value: 0.5,
                },
            });
        }
    };
    let (topo, mut awake, awake_counts) = session(&clicks, false);
    let expected = awake
        .try_render_with_events(&topo.spine, RATE, 0, frames, events, None)
        .unwrap();
    let (topo, mut sleeping, counts) = session(&clicks, true);
    let found = sleeping
        .try_render_with_events(&topo.spine, RATE, 0, frames, events, None)
        .unwrap();
    assert_eq!(found, expected);
    assert_eq!(non_zero(&found.0), [(0, 1.), (256 * 30 + 5, 0.5)]);
    // Processed: the priming block (with the first click), the first silent
    // block, the event block, and the second click block and the one after.
    assert_eq!(awake_counts.calls.load(Ordering::Relaxed), 41);
    assert_eq!(counts.calls.load(Ordering::Relaxed), 5);
}

#[test]
fn X_kernels_block_size_is_a_setting() {
    let clicks = [3, 700, 1_234, 5_000];
    let (topo, mut reference, _) = session(&clicks, false);
    let mut stems = BTreeMap::new();
    let expected = reference
        .try_render_with_events(&topo.spine, RATE, 0, 6_000, no_events, Some(&mut stems))
        .unwrap();
    let (topo, mut exec, counts) = session(&clicks, false);
    assert_eq!(exec.block_frames(), 256);
    assert_eq!(
        exec.set_block_frames(0),
        Err(GraphError::InvalidBlockFrames { frames: 0 })
    );
    assert_eq!(
        exec.set_block_frames(MAX_BLOCK_FRAMES + 1),
        Err(GraphError::InvalidBlockFrames {
            frames: MAX_BLOCK_FRAMES + 1
        })
    );
    exec.set_block_frames(100).unwrap();
    assert_eq!(exec.block_frames(), 100);
    let mut found_stems = BTreeMap::new();
    let found = exec
        .try_render_with_events(
            &topo.spine,
            RATE,
            0,
            6_000,
            no_events,
            Some(&mut found_stems),
        )
        .unwrap();
    assert_eq!(found, expected);
    assert_eq!(found_stems, stems);
    assert_eq!(counts.largest.load(Ordering::Relaxed), 100);

    // Live blocks are cut at the block size too.
    exec.set_block_frames(64).unwrap();
    let (mut l, mut r) = (vec![0.; 300], vec![0.; 300]);
    exec.try_render_block_live(
        &topo.spine,
        RATE,
        0,
        300,
        no_events,
        &BTreeMap::new(),
        &[],
        &mut l,
        &mut r,
        &mut [],
        &mut [],
    )
    .unwrap();
    assert_eq!(counts.largest.load(Ordering::Relaxed), 100);
    assert_eq!(non_zero(&l), [(3 + 37, 1.)]);
}

const SECTION_END: u64 = 4 * RATE as u64;
const SECTION_START: u64 = 2 * RATE as u64 + 1_000;

/// A studio synth through a reverb into a stereo bus: two one-bar sections.
fn synth_piece() -> (SessionTopology, GestureSchedule) {
    let mut topo = SessionTopology::default();
    for (id, bars) in [("a", 0..1), ("b", 1..2)] {
        topo.spine.sections.push(SectionSpine {
            id: id.into(),
            span: TickSpan {
                start: ScoreTick(CANONICAL_PPQ * 4 * bars.start),
                end: ScoreTick(CANONICAL_PPQ * 4 * bars.end),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.),
            harmony: vec![],
            meter_changes: vec![],
        });
    }
    let types = ["synth.studio", "fx.reverb", "bus.stereo"];
    for (i, ty) in types.iter().enumerate() {
        topo.devices.push(DeviceInstanceSpec {
            node_id: NodeId(i as u32 + 1),
            path: format!("n{}", i + 1),
            spec: builtin_device_spec(ty).unwrap(),
            param_values: vec![],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
    }
    for from in 1..3 {
        topo.edges.push(AudioEdge {
            from: NodeId(from),
            to: NodeId(from + 1),
            gain_db: 0.,
            is_sidechain: false,
        });
    }
    topo.tracks.push(TrackBinding {
        track_id: "t".into(),
        part_id: None,
        instrument_node: Some(NodeId(1)),
        insert_nodes: vec![NodeId(2)],
        output_bus: "master".into(),
        send_gain_db: 0.,
        pan: 0.,
        solo: false,
        extra_sends: vec![],
    });
    topo.buses.push(BusBinding {
        bus_id: "master".into(),
        node_id: NodeId(3),
        insert_nodes: vec![],
        output_bus: None,
        gain_db: 0.,
        pan: 0.,
    });
    let mut schedule = GestureSchedule::new(&topo.automations, &topo.spine, RATE);
    let note = |at: f64, pitch: f64, on: bool| {
        let kind = if on {
            GestureKind::NoteOn {
                voice_slot: pitch as u16,
                voicing_id: DefId(1),
                tone_id: DefId(pitch as u64),
                pitch_midi: pitch,
                velocity: 0.8,
            }
        } else {
            GestureKind::NoteOff {
                voice_slot: pitch as u16,
                tone_id: DefId(pitch as u64),
                release_velocity: 0.,
            }
        };
        (Seconds(at), kind)
    };
    schedule.add_part(
        NodeId(1),
        &PerformedPart {
            extra_gestures: vec![
                note(0.1, 48., true),
                note(0.6, 48., false),
                note(1.5, 60., true),
                note(3.0, 60., false),
            ],
            ..Default::default()
        },
    );
    (topo, schedule)
}

fn synth_executor(topo: &SessionTopology, block: usize) -> GraphExecutor {
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for d in &topo.devices {
        let mut kernel = instantiate_kernel(d, RATE).unwrap();
        kernel.reset(RATE);
        kernels.insert(d.node_id, kernel);
    }
    let mut exec = GraphExecutor::new(topo, kernels).unwrap();
    exec.set_block_frames(block).unwrap();
    exec
}

#[test]
fn X_kernels_exact_ranges_hold_at_another_block_size() {
    let (topo, schedule) = synth_piece();
    let full = synth_executor(&topo, 100)
        .try_render_scheduled(&schedule, RATE, 0, SECTION_END as usize)
        .unwrap();
    let range = SECTION_START as usize..SECTION_END as usize;
    let expected = (full.0[range.clone()].to_vec(), full.1[range].to_vec());
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30).unwrap();
    for warm in [false, true] {
        let render = synth_executor(&topo, 100)
            .render_exact(
                &schedule,
                RATE,
                RangeRequest::new(SECTION_START..SECTION_END),
                Some(&store),
            )
            .unwrap();
        assert_eq!(
            matches!(render.start, RangeStart::Checkpoint { .. }),
            warm,
            "{:?}",
            render.issues
        );
        assert!(render.master == expected, "warm: {warm}");
    }
    // Checkpoints taken on a 100-frame grid are not restored on another.
    let render = synth_executor(&topo, 256)
        .render_exact(
            &schedule,
            RATE,
            RangeRequest::new(SECTION_START..SECTION_END),
            Some(&store),
        )
        .unwrap();
    assert_eq!(render.start, RangeStart::Beginning);
}

/// Sections of `bars` 4/4 bars each, back to back at `bpm`.
fn spine(bars: &[i64], bpm: f64) -> FormSpine {
    let mut spine = FormSpine::default();
    let mut start = 0;
    for (i, &length) in bars.iter().enumerate() {
        let end = start + length * 4 * CANONICAL_PPQ;
        spine.sections.push(SectionSpine {
            id: format!("s{i}"),
            span: TickSpan {
                start: ScoreTick(start),
                end: ScoreTick(end),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(bpm),
            harmony: vec![],
            meter_changes: vec![],
        });
        start = end;
    }
    spine
}

#[test]
fn X_kernels_the_last_section_ends_on_the_form_end_frame() {
    // 60 + 2 bars at 100 bpm end at 148.8 s, frame 7,142,400 exactly; the
    // sum of the section lengths in seconds lands a hair above it.
    let two = spine(&[60, 2], 100.);
    let end = two.ticks_to_seconds(two.sections[1].span.end).0;
    assert!(end * f64::from(RATE) > 7_142_400.);
    assert_eq!(muz_graph::form_end_frame(&two, RATE), 7_142_400);
    let last = muz_graph::plan_section_render(&two, "s1", RATE).unwrap();
    assert_eq!((last.start_frame, last.end_frame), (6_912_000, 7_142_400));
    assert!(last.ends_form);
    // The same section followed by another ends where the next one starts.
    let three = spine(&[60, 2, 2], 100.);
    let middle = muz_graph::plan_section_render(&three, "s1", RATE).unwrap();
    let after = muz_graph::plan_section_render(&three, "s2", RATE).unwrap();
    assert_eq!((middle.end_frame, middle.ends_form), (7_142_400, false));
    assert_eq!((after.start_frame, after.end_frame), (7_142_400, 7_372_800));
    // A form end between frames still rounds up.
    assert_eq!(muz_graph::ceil_frame(1.5 / f64::from(RATE), RATE), 2);
    assert_eq!(muz_graph::ceil_frame(2. / f64::from(RATE), RATE), 2);
}

/// A constant source behind a fader at zero gain: master is silent while the
/// source node keeps sounding.
fn hidden_drone() -> (SessionTopology, GraphExecutor) {
    let mut s = Session::new();
    let source = s.instrument(Ramp(NodeId(1)));
    let fader = s.effect(Gain {
        id: NodeId(2),
        gain: 0.,
    });
    let bus = s.effect(Pass(NodeId(3)));
    s.track("t", source, &[fader], Some(bus));
    s.master(bus, &[]);
    s.build()
}

/// The tail length is decided by master alone, so a render that also
/// captures stems and nodes (`mz check --audio`) is as long as one that asks
/// for master only (`mz render`).
#[test]
fn X_kernels_captures_do_not_change_where_the_tail_stops() {
    let (topo, mut exec) = hidden_drone();
    let schedule = GestureSchedule::new(&topo.automations, &topo.spine, RATE);
    let range = 0..u64::from(RATE);
    let tail = muz_graph::TailPolicy::UntilSilent {
        max_frames: 4 * u64::from(RATE),
        quiet_from: 0,
        quiet_frames: u64::from(RATE) / 2,
        peak: 0.000_031_622_777,
    };
    let master_only = exec
        .render_exact(
            &schedule,
            RATE,
            RangeRequest::new(range.clone()).tail(tail),
            None,
        )
        .unwrap();
    assert_eq!(master_only.tail_frames, u64::from(RATE) / 2);

    let (_, mut exec) = hidden_drone();
    let mut stems: BTreeMap<String, muz_graph::StereoBuffer> = BTreeMap::new();
    let mut nodes: BTreeMap<NodeId, muz_graph::StereoBuffer> =
        BTreeMap::from([(NodeId(1), Default::default())]);
    let captured = exec
        .render_exact(
            &schedule,
            RATE,
            RangeRequest::new(range.clone())
                .tail(tail)
                .stems(&mut stems)
                .node_captures(&mut nodes),
            None,
        )
        .unwrap();
    assert_eq!(captured.tail_frames, master_only.tail_frames);
    assert!(captured.master == master_only.master);
    let length = master_only.master.0.len();
    assert_eq!(nodes[&NodeId(1)].0.len(), length);
    assert!(
        nodes[&NodeId(1)].0[length - 1].abs() > 0.1,
        "the source still sounds"
    );
    assert_eq!(stems["t"].0.len(), length);
}
