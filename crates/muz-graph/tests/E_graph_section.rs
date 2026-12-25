//! Exact range renders with real kernels. A section rendered on its own, from
//! a cold or a warm checkpoint store, is sample-identical to the same frames
//! of a full render: a synth with a long release into delay and reverb, a
//! note held across the boundary, an automation ramp in progress, and a
//! track of free-running effects (chorus, tape with hiss, rotary) that is
//! silent before the boundary, behind a look-ahead limiter on the master.
#![allow(non_snake_case)]

use muz_graph::{
    CheckpointIssueKind, CheckpointStore, GraphError, GraphExecutor, RangeRequest, RangeStart,
    StereoBuffer, TailPolicy,
};
use muz_kernels::{builtin_device_specs, instantiate_kernel};
use muz_perform::{GestureSchedule, PerformedPart};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::*;
use std::collections::BTreeMap;

const RATE: u32 = 48_000;
/// Two 4-second sections at 120 bpm.
const END: u64 = 8 * RATE as u64;
/// The section boundary: a whole second, on the block grid.
const B: u64 = 4 * RATE as u64;
/// Checkpoint spacing used by the store tests: about a second, rounded up
/// to whole 256-frame blocks as the store does.
const STEP: u64 = 48_128;

fn spine() -> FormSpine {
    let mut spine = FormSpine::default();
    for (id, bars) in [("a", 0..2), ("b", 2..4)] {
        spine.sections.push(SectionSpine {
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
    spine
}

struct Piece {
    topo: SessionTopology,
    schedule: GestureSchedule,
}

fn note(at: f64, pitch: f64, on: bool) -> (Seconds, GestureKind) {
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
}

/// `lead` (long release, delay, reverb) and `pad` (chorus, tape, rotary,
/// silent until 4.5 s) into a master with a 5 ms look-ahead limiter.
/// `variant` changes one note, to give the piece another identity.
fn piece(variant: bool) -> Piece {
    let specs = builtin_device_specs();
    let spec = |id: &str| specs.iter().find(|s| s.type_id == id).unwrap().clone();
    let mut topo = SessionTopology {
        spine: spine(),
        ..Default::default()
    };
    let mut dev = |id: u32, ty: &str, params: Vec<(u16, f32)>| {
        topo.devices.push(DeviceInstanceSpec {
            node_id: NodeId(id),
            path: format!("n{id}"),
            spec: spec(ty),
            param_values: params.into_iter().map(|(i, v)| (ParamIdx(i), v)).collect(),
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
    };
    dev(1, "synth.studio", vec![(7, 2.5)]);
    dev(2, "fx.delay", vec![(0, 0.3), (1, 0.5), (2, 0.4)]);
    dev(3, "fx.reverb", vec![(2, 0.35)]);
    dev(4, "synth.studio", vec![]);
    dev(5, "fx.chorus", vec![]);
    // Hiss far below the tail's silence floor, but still noise to keep in step.
    dev(6, "fx.tape", vec![(5, -140.)]);
    dev(7, "fx.rotary", vec![]);
    dev(8, "fx.gain", vec![]);
    dev(9, "fx.limiter", vec![(2, 5.0), (0, 0.0)]);
    for (from, to) in [
        (1, 2),
        (2, 3),
        (3, 8),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 8),
        (8, 9),
    ] {
        topo.edges.push(AudioEdge {
            from: NodeId(from),
            to: NodeId(to),
            gain_db: 0.,
            is_sidechain: false,
        });
    }
    for (name, inst, inserts) in [("lead", 1, vec![2, 3]), ("pad", 4, vec![5, 6, 7])] {
        topo.tracks.push(TrackBinding {
            track_id: name.into(),
            part_id: None,
            instrument_node: Some(NodeId(inst)),
            insert_nodes: inserts.into_iter().map(NodeId).collect(),
            output_bus: "master".into(),
            send_gain_db: 0.,
            pan: 0.,
            solo: false,
            extra_sends: vec![],
        });
    }
    topo.buses.push(BusBinding {
        bus_id: "master".into(),
        node_id: NodeId(8),
        insert_nodes: vec![NodeId(9)],
        output_bus: None,
        gain_db: 0.,
        pan: 0.,
    });
    // The lead's cutoff ramps from 3 s to 5 s, through the boundary.
    topo.automations.push(AutomationSegment {
        target_node: NodeId(1),
        node_path: "n1".into(),
        param: ParamIdx(1),
        span: TickSpan {
            start: ScoreTick(CANONICAL_PPQ * 6),
            end: ScoreTick(CANONICAL_PPQ * 10),
        },
        from_value: 400.,
        to_value: 4000.,
        smooth: false,
        waypoints: vec![],
    });
    let mut schedule = GestureSchedule::new(&topo.automations, &topo.spine, RATE);
    let short = if variant { 62. } else { 60. };
    schedule.add_part(
        NodeId(1),
        &PerformedPart {
            extra_gestures: vec![
                // Released at 1 s: its release, echoes and reverb ring on.
                note(0.25, short, true),
                note(1.0, short, false),
                // Held across the boundary at 4 s and at 4.8 s.
                note(2.0, 64., true),
                note(6.3, 64., false),
            ],
            ..Default::default()
        },
    );
    schedule.add_part(
        NodeId(4),
        &PerformedPart {
            extra_gestures: vec![note(4.5, 55., true), note(5.5, 55., false)],
            ..Default::default()
        },
    );
    Piece { topo, schedule }
}

fn executor(piece: &Piece) -> GraphExecutor {
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for d in &piece.topo.devices {
        let mut k = instantiate_kernel(d, RATE).expect("kernel");
        k.reset(RATE);
        kernels.insert(d.node_id, k);
    }
    GraphExecutor::new(&piece.topo, kernels).unwrap()
}

/// One uninterrupted render of `0..END` with stems, by the block path.
fn reference(piece: &Piece) -> (StereoBuffer, BTreeMap<String, StereoBuffer>) {
    let mut exec = executor(piece);
    let mut stems = BTreeMap::new();
    let master = exec
        .try_render_with_events_and_nodes(
            &piece.schedule.tempo,
            RATE,
            0,
            END as usize,
            |id, t, out| {
                piece
                    .schedule
                    .events_for_block(id, t.start_frame, t.frames, out)
            },
            Some(&mut stems),
            None,
        )
        .unwrap();
    (master, stems)
}

fn slice((l, r): &StereoBuffer, range: std::ops::Range<u64>) -> StereoBuffer {
    let range = range.start as usize..range.end as usize;
    (l[range.clone()].to_vec(), r[range].to_vec())
}

fn assert_identical(found: &StereoBuffer, expected: &StereoBuffer, label: &str) {
    assert_eq!(found.0.len(), expected.0.len(), "{label}: length");
    for (channel, (a, b)) in [(&found.0, &expected.0), (&found.1, &expected.1)]
        .into_iter()
        .enumerate()
    {
        if let Some(i) = a
            .iter()
            .zip(b)
            .position(|(x, y)| x.to_bits() != y.to_bits())
        {
            panic!(
                "{label}: channel {channel} differs first at frame {i}: {} vs {}",
                a[i], b[i]
            );
        }
    }
}

fn rms(buffer: &[f32]) -> f32 {
    (buffer.iter().map(|x| x * x).sum::<f32>() / buffer.len().max(1) as f32).sqrt()
}

fn render_section(
    exec: &mut GraphExecutor,
    piece: &Piece,
    range: std::ops::Range<u64>,
    store: Option<&CheckpointStore>,
) -> (muz_graph::RangeRender, BTreeMap<String, StereoBuffer>) {
    let mut stems = BTreeMap::new();
    let render = exec
        .render_exact(
            &piece.schedule,
            RATE,
            RangeRequest::new(range).stems(&mut stems),
            store,
        )
        .unwrap();
    (render, stems)
}

fn check_section(
    render: &muz_graph::RangeRender,
    stems: &BTreeMap<String, StereoBuffer>,
    full: &(StereoBuffer, BTreeMap<String, StereoBuffer>),
    range: std::ops::Range<u64>,
    label: &str,
) {
    assert!(render.is_exact(), "{label}");
    assert_eq!(render.tail_frames, 0, "{label}");
    assert_identical(&render.master, &slice(&full.0, range.clone()), label);
    for name in ["lead", "pad"] {
        assert_identical(
            &stems[name],
            &slice(&full.1[name], range.clone()),
            &format!("{label}, stem {name}"),
        );
    }
}

#[test]
fn the_material_crosses_the_boundary_and_a_cold_start_misses_it() {
    let piece = piece(false);
    let full = reference(&piece);
    // Something is sounding at the boundary on both tracks' paths: the held
    // note and the lead's tails, and the pad's hiss and modulators.
    let lead = slice(&full.1["lead"], B..B + 4800);
    assert!(rms(&lead.0) > 1e-3, "lead sounds at the boundary");
    let pad = slice(&full.1["pad"], B..B + 4800);
    assert!(
        rms(&pad.0) > 0.,
        "the tape's hiss runs before the pad plays"
    );

    // What section renders used to do: reset kernels and start at the
    // boundary with no pre-roll (the whole-second case). The explicit
    // preview mode does exactly that and says so.
    let mut exec = executor(&piece);
    let mut stems: BTreeMap<String, (Vec<f32>, Vec<f32>)> = BTreeMap::new();
    let preview = exec
        .render_preview(
            &piece.schedule,
            RATE,
            RangeRequest::new(B..END).stems(&mut stems),
            0,
        )
        .unwrap();
    // The pad plays only after the boundary, yet its free-running chorus,
    // tape and rotary are in another phase after a cold start.
    let pad = |(l, _): &StereoBuffer| l[24_000..72_000].to_vec();
    let expected_pad = pad(&slice(&full.1["pad"], B..END));
    let found_pad = pad(&stems["pad"]);
    assert!(rms(&expected_pad) > 1e-3, "the pad plays");
    let pad_diff: Vec<f32> = found_pad
        .iter()
        .zip(&expected_pad)
        .map(|(a, b)| a - b)
        .collect();
    assert!(
        rms(&pad_diff) > 1e-4,
        "free-running effects restart on a cold start"
    );
    assert_eq!(preview.start, RangeStart::Preview { from_frame: B });
    assert!(!preview.is_exact());
    let expected = slice(&full.0, B..END);
    assert_eq!(preview.master.0.len(), expected.0.len());
    let diff: Vec<f32> = preview
        .master
        .0
        .iter()
        .zip(&expected.0)
        .map(|(a, b)| a - b)
        .collect();
    assert!(
        rms(&diff[..48_000]) > 1e-3,
        "a cold start misses the held note and the tails"
    );
}

#[test]
fn sections_without_a_store_match_the_full_render() {
    let piece = piece(false);
    let full = reference(&piece);
    let mut exec = executor(&piece);
    // On a whole second, a later block-aligned start, an unaligned start,
    // a range ending mid-block, and the whole piece.
    for range in [B..END, 230_400..300_000, 197_923..END, 1000..B + 77, 0..END] {
        let label = format!("range {range:?}");
        let (render, stems) = render_section(&mut exec, &piece, range.clone(), None);
        assert_eq!(render.start, RangeStart::Beginning, "{label}");
        assert_eq!(render.checkpoints_written, 0, "{label}");
        check_section(&render, &stems, &full, range, &label);
    }
}

#[test]
fn sections_from_a_cold_then_warm_store_match_the_full_render() {
    let piece = piece(false);
    let full = reference(&piece);
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30)
        .unwrap()
        .with_interval_frames(u64::from(RATE));
    assert_eq!(STEP, u64::from(RATE).div_ceil(256) * 256);

    // Cold: the prefix is rendered from the start and checkpoints written.
    let (render, stems) = render_section(&mut executor(&piece), &piece, B..END, Some(&store));
    assert_eq!(render.start, RangeStart::Beginning);
    assert!(render.issues.is_empty(), "{:?}", render.issues);
    // Seven steps on the way, the start (4 s) and the range end (8 s).
    assert_eq!(render.checkpoints_written, 9);
    check_section(&render, &stems, &full, B..END, "cold store");

    // Warm, with fresh kernels: restored right at the boundary.
    let (render, stems) = render_section(&mut executor(&piece), &piece, B..END, Some(&store));
    assert_eq!(render.start, RangeStart::Checkpoint { frame: B });
    assert_eq!(render.checkpoints_written, 0);
    check_section(&render, &stems, &full, B..END, "warm store at the start");

    // Warm, between checkpoints and off the block grid; the same executor
    // is reused, which must not leak state between renders. Each render
    // also checkpoints the block containing its start and its end.
    let mut exec = executor(&piece);
    for (range, from) in [
        (230_400..300_000, 4 * STEP),
        (197_923..END, 4 * STEP),
        (300_001..310_000, 299_776),
        (1000..B + 77, 0),
        (230_400..300_000, 230_400),
        (197_923..B + 150_000, 197_888),
    ] {
        let label = format!("warm store, range {range:?}");
        let (render, stems) = render_section(&mut exec, &piece, range.clone(), Some(&store));
        let expected = if from == 0 {
            RangeStart::Beginning
        } else {
            RangeStart::Checkpoint { frame: from }
        };
        assert_eq!(render.start, expected, "{label}");
        assert!(render.issues.is_empty(), "{label}: {:?}", render.issues);
        check_section(&render, &stems, &full, range, &label);
    }
}

#[test]
fn another_piece_never_restores_these_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30).unwrap();
    let first = piece(false);
    let (render, _) = render_section(&mut executor(&first), &first, B..END, Some(&store));
    assert_eq!(render.start, RangeStart::Beginning);
    let other = piece(true);
    let full = reference(&other);
    let (render, stems) = render_section(&mut executor(&other), &other, B..END, Some(&store));
    assert_eq!(render.start, RangeStart::Beginning, "different notes");
    check_section(&render, &stems, &full, B..END, "other piece");
    // A rebuilt binary (another salt) does not read them either.
    let rebuilt = store.clone().with_salt(store.salt() ^ 1);
    let (render, _) = render_section(&mut executor(&first), &first, B..END, Some(&rebuilt));
    assert_eq!(render.start, RangeStart::Beginning, "another build");
}

#[test]
fn a_damaged_checkpoint_is_reported_removed_and_skipped() {
    let piece = piece(false);
    let full = reference(&piece);
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30)
        .unwrap()
        .with_interval_frames(u64::from(RATE));
    render_section(&mut executor(&piece), &piece, B..END, Some(&store));
    let files: Vec<_> = walk(dir.path());
    let at_boundary = files
        .iter()
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{B:016x}-"))
                && path.extension().unwrap() == "mzck"
        })
        .expect("a checkpoint at the boundary")
        .clone();
    let mut bytes = std::fs::read(&at_boundary).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x40;
    std::fs::write(&at_boundary, bytes).unwrap();

    let (render, stems) = render_section(&mut executor(&piece), &piece, B..END, Some(&store));
    assert_eq!(render.start, RangeStart::Checkpoint { frame: 3 * STEP });
    assert_eq!(render.issues.len(), 1, "{:?}", render.issues);
    assert_eq!(render.issues[0].kind, CheckpointIssueKind::Corrupt);
    assert_eq!(render.issues[0].path, at_boundary);
    check_section(&render, &stems, &full, B..END, "after a damaged checkpoint");
    // Rewritten from the earlier checkpoint.
    assert_eq!(render.checkpoints_written, 1);
    assert!(at_boundary.exists());
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() {
            files.extend(walk(&entry.path()));
        } else {
            files.push(entry.path());
        }
    }
    files
}

#[test]
fn the_store_keeps_to_its_budget() {
    let piece = piece(false);
    let dir = tempfile::tempdir().unwrap();
    let probe = CheckpointStore::open(dir.path().join("probe"), 1 << 30)
        .unwrap()
        .with_interval_frames(u64::from(RATE));
    let (render, _) = render_section(&mut executor(&piece), &piece, 0..END, Some(&probe));
    let one = probe.total_bytes().unwrap() / render.checkpoints_written as u64;
    assert!(one > 0);

    let budget = one * 3 + one / 2;
    let store = CheckpointStore::open(dir.path().join("bounded"), budget)
        .unwrap()
        .with_interval_frames(u64::from(RATE));
    let full = reference(&piece);
    let (render, stems) = render_section(&mut executor(&piece), &piece, B..END, Some(&store));
    assert!(store.total_bytes().unwrap() <= budget);
    assert!(render.checkpoints_written > 3);
    check_section(&render, &stems, &full, B..END, "bounded store");
    // The most recent checkpoints survive and still restore exactly.
    let (render, stems) =
        render_section(&mut executor(&piece), &piece, 7 * STEP..END, Some(&store));
    assert_eq!(render.start, RangeStart::Checkpoint { frame: 7 * STEP });
    check_section(&render, &stems, &full, 7 * STEP..END, "after eviction");
    assert!(store.total_bytes().unwrap() <= budget);
}

fn tail_policy(piece: &Piece) -> TailPolicy {
    TailPolicy::UntilSilent {
        max_frames: 10 * u64::from(RATE),
        quiet_from: piece.schedule.last_event_frame().unwrap() + 1,
        quiet_frames: u64::from(RATE) / 2,
        peak: 0.000_031_622_777,
    }
}

#[test]
fn the_last_section_rings_out_like_the_full_render() {
    let piece = piece(false);
    let reference = reference(&piece);
    for tail in [tail_policy(&piece), TailPolicy::Fixed { frames: 30_000 }] {
        let mut full_stems: BTreeMap<String, (Vec<f32>, Vec<f32>)> = BTreeMap::new();
        let full = executor(&piece)
            .render_exact(
                &piece.schedule,
                RATE,
                RangeRequest::new(0..END).tail(tail).stems(&mut full_stems),
                None,
            )
            .unwrap();
        assert!(full.tail_frames > 0, "{tail:?}");
        let length = END + full.tail_frames;
        assert_eq!(full.master.0.len() as u64, length);
        assert_identical(&slice(&full.master, 0..END), &reference.0, "full body");
        if let TailPolicy::Fixed { frames } = tail {
            assert_eq!(full.tail_frames, frames);
        } else {
            assert!(
                full.tail_frames < 10 * u64::from(RATE),
                "the tail fell silent"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::open(dir.path(), 1 << 30).unwrap();
        for pass in ["cold", "warm"] {
            let mut stems: BTreeMap<String, (Vec<f32>, Vec<f32>)> = BTreeMap::new();
            let section = executor(&piece)
                .render_exact(
                    &piece.schedule,
                    RATE,
                    RangeRequest::new(B..END).tail(tail).stems(&mut stems),
                    Some(&store),
                )
                .unwrap();
            let label = format!("{tail:?}, {pass} store");
            assert_eq!(section.tail_frames, full.tail_frames, "{label}");
            assert_identical(&section.master, &slice(&full.master, B..length), &label);
            for name in ["lead", "pad"] {
                assert_identical(
                    &stems[name],
                    &slice(&full_stems[name], B..length),
                    &format!("{label}, stem {name}"),
                );
            }
        }
    }
}

#[test]
fn a_reversed_range_is_an_error() {
    let piece = piece(false);
    let mut exec = executor(&piece);
    let error = exec
        .render_exact(
            &piece.schedule,
            RATE,
            RangeRequest::new(std::ops::Range { start: 10, end: 5 }),
            None,
        )
        .unwrap_err();
    assert_eq!(error, GraphError::InvalidRange { start: 10, end: 5 });
}

/// An external-plugin stand-in: its state cannot be checkpointed.
struct Opaque(NodeId, f32);
impl SnapshotBlob for Opaque {
    fn snapshot_byte_len(&self) -> usize {
        4
    }
    fn write_snapshot(&self, _: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        dst[..4].copy_from_slice(&self.1.to_le_bytes());
        Ok(4)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
        Ok(())
    }
}
impl AudioKernel for Opaque {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::OpaqueCachedStem { input_digest: 0 }
    }
    fn reset(&mut self, _: u32) {
        self.1 = 0.;
    }
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            // A one-pole smoother: state that a parameter-only save loses.
            for ch in 0..2 {
                self.1 += 0.001 * (audio.inputs[ch][i] - self.1);
                audio.outputs[ch][i] = self.1 + audio.inputs[ch][i];
            }
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

#[test]
fn a_graph_with_an_opaque_plugin_renders_from_the_start() {
    let piece = piece(false);
    let mut exec = executor_with_plugin(&piece);
    let full = exec
        .try_render_scheduled(&piece.schedule, RATE, 0, END as usize)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30).unwrap();
    for _ in 0..2 {
        let render = exec
            .render_exact(
                &piece.schedule,
                RATE,
                RangeRequest::new(B..END),
                Some(&store),
            )
            .unwrap();
        assert_eq!(render.start, RangeStart::Beginning);
        assert_eq!(render.checkpoints_written, 0);
        assert_eq!(
            render.issues.iter().map(|i| &i.kind).collect::<Vec<_>>(),
            [&CheckpointIssueKind::NotCheckpointable { node: NodeId(3) }]
        );
        assert_identical(&render.master, &slice(&full, B..END), "opaque plugin");
    }
    assert_eq!(store.total_bytes().unwrap(), 0);
}

/// `piece(false)` with the lead's reverb replaced by an opaque plugin.
fn executor_with_plugin(piece: &Piece) -> GraphExecutor {
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for d in &piece.topo.devices {
        let mut k: Box<dyn AudioKernel> = if d.node_id == NodeId(3) {
            Box::new(Opaque(d.node_id, 0.))
        } else {
            instantiate_kernel(d, RATE).expect("kernel")
        };
        k.reset(RATE);
        kernels.insert(d.node_id, k);
    }
    GraphExecutor::new(&piece.topo, kernels).unwrap()
}

#[test]
fn a_frozen_plugin_leaves_the_native_graph_checkpointable() {
    let piece = piece(false);
    let mut captures = BTreeMap::from([(NodeId(3), StereoBuffer::default())]);
    let full = executor_with_plugin(&piece)
        .render_exact(
            &piece.schedule,
            RATE,
            RangeRequest::new(0..END).node_captures(&mut captures),
            None,
        )
        .unwrap()
        .master;
    let stem = std::sync::Arc::new(captures.remove(&NodeId(3)).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30).unwrap();
    for expected in [RangeStart::Beginning, RangeStart::Checkpoint { frame: B }] {
        let mut exec = executor_with_plugin(&piece);
        exec.set_frozen_stem(NodeId(3), stem.clone());
        let render = exec
            .render_exact(
                &piece.schedule,
                RATE,
                RangeRequest::new(B..END),
                Some(&store),
            )
            .unwrap();
        assert!(render.issues.is_empty(), "{:?}", render.issues);
        assert_eq!(render.start, expected);
        assert_identical(&render.master, &slice(&full, B..END), "warm plugin stem");

        // Thawed after a restore, the plugin starts over with the others.
        exec.clear_frozen_stem(NodeId(3));
        let thawed = exec
            .render_exact(&piece.schedule, RATE, RangeRequest::new(0..END), None)
            .unwrap();
        assert_identical(&thawed.master, &full, "thawed plugin");
    }
}

#[test]
fn frozen_stems_are_part_of_the_checkpoint_identity() {
    let piece = piece(false);
    // Freeze the pad's last insert with its own captured output.
    let mut captures = BTreeMap::from([(NodeId(7), StereoBuffer::default())]);
    executor(&piece)
        .render_exact(
            &piece.schedule,
            RATE,
            RangeRequest::new(0..END).node_captures(&mut captures),
            None,
        )
        .unwrap();
    let stem = std::sync::Arc::new(captures.remove(&NodeId(7)).unwrap());
    let frozen = |stem: &std::sync::Arc<StereoBuffer>| {
        let mut exec = executor(&piece);
        exec.set_frozen_stem(NodeId(7), stem.clone());
        assert!(!exec.is_slot_needed(NodeId(5)), "the pad's chain is pruned");
        exec
    };
    let full = frozen(&stem)
        .try_render_scheduled(&piece.schedule, RATE, 0, END as usize)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30).unwrap();
    for expected in [RangeStart::Beginning, RangeStart::Checkpoint { frame: B }] {
        let render = frozen(&stem)
            .render_exact(
                &piece.schedule,
                RATE,
                RangeRequest::new(B..END),
                Some(&store),
            )
            .unwrap();
        assert_eq!(render.start, expected);
        assert!(render.issues.is_empty(), "{:?}", render.issues);
        assert_identical(&render.master, &slice(&full, B..END), "frozen pad");
    }
    // Other frozen audio is another graph state.
    let quieter = std::sync::Arc::new((
        stem.0.iter().map(|x| x * 0.5).collect(),
        stem.1.iter().map(|x| x * 0.5).collect(),
    ));
    let render = frozen(&quieter)
        .render_exact(
            &piece.schedule,
            RATE,
            RangeRequest::new(B..END),
            Some(&store),
        )
        .unwrap();
    assert_eq!(render.start, RangeStart::Beginning);
    // And so is the same graph un-frozen.
    let render = executor(&piece)
        .render_exact(
            &piece.schedule,
            RATE,
            RangeRequest::new(B..END),
            Some(&store),
        )
        .unwrap();
    assert_eq!(render.start, RangeStart::Beginning);
}

#[test]
fn the_last_section_ends_on_the_full_renders_last_frame() {
    let mut piece = piece(false);
    for section in &mut piece.topo.spine.sections {
        section.tempo = TempoCurve::ConstantBpm(121.);
    }
    let spine = &piece.topo.spine;
    let a = muz_graph::plan_section_render(spine, "a", RATE).unwrap();
    let b = muz_graph::plan_section_render(spine, "b", RATE).unwrap();
    // 16 beats at 121 bpm are 380,826.45 frames.
    let exact = 16. * 60. / 121. * f64::from(RATE);
    assert!(!a.ends_form);
    assert_eq!(a.end_frame, (exact / 2.).round() as u64);
    assert_eq!(b.start_frame, a.end_frame);
    assert!(b.ends_form);
    assert_eq!(b.end_frame, 380_827);
}

#[test]
fn unavailable_checkpoint_store_replays_exactly() {
    let piece = piece(false);
    let full = reference(&piece);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    let store = CheckpointStore::open(&root, 1 << 30).unwrap();
    std::fs::remove_dir(&root).unwrap();
    std::fs::write(&root, b"occupied").unwrap();
    let (render, stems) = render_section(&mut executor(&piece), &piece, B..END, Some(&store));
    assert_eq!(render.start, RangeStart::Beginning);
    assert_eq!(render.checkpoints_written, 0);
    assert!(
        render
            .issues
            .iter()
            .any(|issue| matches!(issue.kind, CheckpointIssueKind::Io(_)))
    );
    check_section(&render, &stems, &full, B..END, "unavailable store");
}

#[test]
fn prefix_covers_lookahead_glides_expression_automation_and_sidechains() {
    fn scheduled(piece: &Piece, grid: usize) -> GraphExecutor {
        let kernels = piece
            .topo
            .devices
            .iter()
            .map(|d| {
                let mut k = instantiate_kernel(d, RATE).unwrap();
                k.reset(RATE);
                (d.node_id, k)
            })
            .collect();
        let mut exec = GraphExecutor::with_scheduled_sources(
            &piece.topo,
            kernels,
            &BTreeMap::new(),
            &piece.schedule,
        )
        .unwrap();
        exec.set_block_frames(grid).unwrap();
        exec.reserve_gestures(&piece.schedule);
        exec
    }
    let make = |variant: &str| {
        let mut p = piece(false);
        p.topo.edges.push(AudioEdge {
            from: NodeId(4),
            to: NodeId(9),
            is_sidechain: true,
            gain_db: if variant == "route" { -9. } else { -3. },
        });
        let add = |p: &mut Piece, id, events| {
            p.schedule.add_part(
                NodeId(id),
                &PerformedPart {
                    extra_gestures: events,
                    ..Default::default()
                },
            )
        };
        add(
            &mut p,
            1,
            vec![
                (
                    Seconds(3.5),
                    GestureKind::VoiceExpressionRamp {
                        voice_slot: 64,
                        param: ParamIdx(0),
                        target: if variant == "expression" { 0.3 } else { 0.7 },
                        duration_frames: RATE,
                    },
                ),
                (
                    Seconds(3.8),
                    GestureKind::NoteGlide {
                        voice_slot: 64,
                        voicing_id: DefId(1),
                        tone_id: DefId(65),
                        predecessor_tone_id: DefId(64),
                        target_pitch_midi: if variant == "glide" { 67. } else { 65. },
                        glide_frames: RATE,
                        velocity: 0.7,
                    },
                ),
            ],
        );
        let key = if variant == "sidechain" { 44. } else { 45. };
        add(
            &mut p,
            4,
            vec![
                note(3.4, key, true),
                note(3.55, key, false),
                note(4.001, if variant == "lookahead" { 61. } else { 60. }, true),
                note(5.8, if variant == "future" { 72. } else { 71. }, true),
            ],
        );
        if variant == "automation" {
            add(
                &mut p,
                1,
                vec![(
                    Seconds(3.7),
                    GestureKind::ParamLinearRamp {
                        param: ParamIdx(1),
                        target: 2300.,
                        duration_frames: RATE,
                    },
                )],
            );
        }
        if variant == "clock" {
            let mut time = spine();
            time.sections[0].tempo = TempoCurve::ConstantBpm(110.);
            p.schedule.tempo = muz_types::TempoMap::new(&time);
        }
        p
    };
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30)
        .unwrap()
        .with_interval_frames(0);
    for grid in [128, 256] {
        for variant in [
            "base",
            "future",
            "lookahead",
            "sidechain",
            "route",
            "expression",
            "glide",
            "clock",
            "automation",
            "future",
        ] {
            let p = make(variant);
            let mut exec = scheduled(&p, grid);
            assert!(exec.total_latency_frames() > 48);
            let (out, stems) = render_section(&mut exec, &p, B..END, Some(&store));
            let expected = if variant == "future" {
                RangeStart::Checkpoint { frame: B }
            } else {
                RangeStart::Beginning
            };
            assert_eq!(out.start, expected, "{variant} {grid}");
            assert!(out.issues.is_empty(), "{variant} {:?}", out.issues);
            let (full, all) = render_section(&mut scheduled(&p, grid), &p, 0..END, None);
            check_section(&out, &stems, &(full.master, all), B..END, variant);
        }
    }
}
