//! Executor blocks never touch the heap: a live block allocates nothing on
//! any thread (the caller's, or a DSP worker's), and an offline render
//! allocates its output buffers once, however many blocks it processes.
//!
//! The allocator counts every thread, so this file holds a single test.
#![allow(non_snake_case)]

use muz_graph::GraphExecutor;
use muz_kernels::instantiate_kernel;
use muz_rt::AudioKernel;
use muz_types::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static COUNTING: AtomicBool = AtomicBool::new(false);
static HEAP_OPS: AtomicU64 = AtomicU64::new(0);

struct Counting;

fn bump() {
    if COUNTING.load(Ordering::Relaxed) {
        HEAP_OPS.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        bump();
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocator calls made by every thread while running `f`.
fn heap_ops_during<T>(f: impl FnOnce() -> T) -> (u64, T) {
    let before = HEAP_OPS.load(Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let value = f();
    COUNTING.store(false, Ordering::SeqCst);
    (HEAP_OPS.load(Ordering::SeqCst) - before, value)
}

const RATE: u32 = 48_000;

fn device(id: u32, type_id: &str) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(id),
        path: format!("n{id}"),
        spec: builtin_device_spec(type_id).unwrap(),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

/// Two tracks (`synth.studio -> fx.eq`, `synth.drums -> fx.comp`) into a
/// stereo master bus with a reverb insert: wide enough for DSP workers.
fn executor() -> (SessionTopology, GraphExecutor) {
    let mut topo = SessionTopology::default();
    topo.spine.sections.push(SectionSpine {
        id: "a".into(),
        span: TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(CANONICAL_PPQ * 4 * 16),
        },
        meter: Meter { beats: 4, unit: 4 },
        tempo: TempoCurve::ConstantBpm(120.),
        harmony: vec![],
        meter_changes: vec![],
    });
    for (id, ty) in [
        (1, "synth.studio"),
        (2, "fx.eq"),
        (3, "synth.drums"),
        (4, "fx.comp"),
        (5, "bus.stereo"),
        (6, "fx.reverb"),
    ] {
        topo.devices.push(device(id, ty));
    }
    for (from, to) in [(1, 2), (2, 5), (3, 4), (4, 5), (5, 6)] {
        topo.edges.push(AudioEdge {
            from: NodeId(from),
            to: NodeId(to),
            gain_db: 0.,
            is_sidechain: false,
        });
    }
    for (name, instrument, insert) in [("keys", 1, 2), ("drums", 3, 4)] {
        topo.tracks.push(TrackBinding {
            track_id: name.into(),
            part_id: None,
            instrument_node: Some(NodeId(instrument)),
            insert_nodes: vec![NodeId(insert)],
            output_bus: "master".into(),
            send_gain_db: 0.,
            pan: 0.,
            mute: false,
            solo: false,
            extra_sends: vec![],
        });
    }
    topo.buses.push(BusBinding {
        bus_id: "master".into(),
        node_id: NodeId(5),
        insert_nodes: vec![NodeId(6)],
        output_bus: None,
        gain_db: 0.,
        pan: 0.,
    });
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for d in &topo.devices {
        let mut kernel = instantiate_kernel(d, RATE).unwrap();
        kernel.reset(RATE);
        kernels.insert(d.node_id, kernel);
    }
    let exec = GraphExecutor::new(&topo, kernels).unwrap();
    (topo, exec)
}

/// A note on each instrument every 4096 frames, released 2048 frames later,
/// plus a parameter move on the master reverb: at most two events per block.
fn events(id: NodeId, slice: TransportSlice, out: &mut Vec<GestureEvent>) {
    for frame in slice.start_frame..slice.start_frame + u64::from(slice.frames) {
        let offset = (frame - slice.start_frame) as u32;
        let pitch = 40. + (frame / 4096 % 12) as f64;
        let kind = match (id.0, frame % 4096) {
            (1 | 3, 0) => GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(frame),
                pitch_midi: pitch,
                velocity: 0.7,
            },
            (1 | 3, 2048) => GestureKind::NoteOff {
                voice_slot: 0,
                tone_id: DefId(frame - 2048),
                release_velocity: 0.,
            },
            (6, 1000) => GestureKind::ParamSet {
                param: ParamIdx(0),
                value: 0.3 + (frame / 4096 % 3) as f32 * 0.1,
            },
            _ => continue,
        };
        out.push(GestureEvent {
            sample_offset: offset,
            kind,
        });
    }
}

#[test]
fn X_kernels_executor_blocks_do_not_allocate() {
    let (ops, ()) = heap_ops_during(|| drop(std::hint::black_box(vec![1u8; 64])));
    assert!(ops > 0, "the counter is not counting");

    // Live: after a warm-up pass the same material plays without the heap.
    let (topo, mut exec) = executor();
    let block = 512;
    let (mut left, mut right) = (vec![0.; block], vec![0.; block]);
    let (mut peaks_l, mut peaks_r) = (vec![0.; 2], vec![0.; 2]);
    let mixes = BTreeMap::new();
    let strips = [NodeId(2), NodeId(4)];
    let mut live = |exec: &mut GraphExecutor, from: u64, blocks: u64| {
        for b in 0..blocks {
            exec.try_render_block_live(
                &topo.spine,
                RATE,
                from + b * block as u64,
                block,
                events,
                &mixes,
                &strips,
                &mut left,
                &mut right,
                &mut peaks_l,
                &mut peaks_r,
            )
            .unwrap();
        }
    };
    live(&mut exec, 0, 40);
    let (ops, ()) = heap_ops_during(|| live(&mut exec, 40 * block as u64, 80));
    assert_eq!(ops, 0, "live blocks allocated");

    // Offline: the allocations of a render do not grow with its length.
    let render = |frames: usize| {
        let (topo, mut exec) = executor();
        let mut warm = exec
            .try_render_with_events(&topo.spine, RATE, 0, 8192, events, None)
            .unwrap();
        let (ops, _) = heap_ops_during(|| {
            exec.try_render_with_events(&topo.spine, RATE, 8192, frames, events, None)
                .unwrap()
        });
        warm.0.clear();
        ops
    };
    let short = render(256 * 8);
    let long = render(256 * 200);
    assert_eq!(short, long, "offline blocks allocated");
    assert!(
        short <= 2,
        "{short} allocations for one render's output buffers"
    );
}
