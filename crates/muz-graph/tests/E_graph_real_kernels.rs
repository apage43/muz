//! Offline alignment with real kernels: the stock look-ahead limiter on a
//! track insert, on the master, or both, leaves master and stems
//! sample-identical to the same graph without latency, and the last frames
//! of the requested range are kept.
#![allow(non_snake_case)]

use muz_graph::GraphExecutor;
use muz_kernels::{builtin_device_specs, instantiate_kernel};
use muz_rt::AudioKernel;
use muz_types::*;
use std::collections::BTreeMap;

const RATE: u32 = 48_000;

fn build(limiter: bool, master_limiter: bool) -> (SessionTopology, GraphExecutor) {
    let specs = builtin_device_specs();
    let spec = |id: &str| specs.iter().find(|s| s.type_id == id).unwrap().clone();
    let mut topo = SessionTopology::default();
    topo.spine.sections.push(SectionSpine {
        id: "a".into(),
        span: TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(CANONICAL_PPQ * 16),
        },
        meter: Meter { beats: 4, unit: 4 },
        tempo: TempoCurve::ConstantBpm(120.),
        harmony: vec![],
        meter_changes: vec![],
    });
    let mut dev = |id: u32, ty: &str, params: Vec<(ParamIdx, f32)>| {
        topo.devices.push(DeviceInstanceSpec {
            node_id: NodeId(id),
            path: format!("n{id}"),
            spec: spec(ty),
            param_values: params,
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
    };
    // 5 ms look-ahead (240 frames at 48 kHz), ceiling well above the signal
    // so the limiter is transparent and only its latency differs.
    let lim = || vec![(ParamIdx(2), 5.0), (ParamIdx(0), 0.0)];
    dev(1, "synth.studio", vec![]);
    if limiter {
        dev(2, "fx.limiter", lim());
    } else {
        dev(2, "fx.gain", vec![]);
    }
    dev(3, "synth.studio", vec![]);
    dev(4, "fx.gain", vec![]);
    if master_limiter {
        dev(5, "fx.limiter", lim());
    } else {
        dev(5, "fx.gain", vec![]);
    }
    for (from, to) in [(1, 2), (2, 4), (3, 4), (4, 5)] {
        topo.edges.push(AudioEdge {
            from: NodeId(from),
            to: NodeId(to),
            gain_db: 0.,
            is_sidechain: false,
        });
    }
    for (name, inst, ins) in [("ta", 1, vec![NodeId(2)]), ("tb", 3, vec![])] {
        topo.tracks.push(TrackBinding {
            track_id: name.into(),
            part_id: None,
            instrument_node: Some(NodeId(inst)),
            insert_nodes: ins,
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
        node_id: NodeId(4),
        insert_nodes: vec![NodeId(5)],
        output_bus: None,
        gain_db: 0.,
        pan: 0.,
    });
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for d in &topo.devices {
        let mut k = instantiate_kernel(d, RATE).expect("kernel");
        k.reset(RATE);
        kernels.insert(d.node_id, k);
    }
    let exec = GraphExecutor::new(&topo, kernels).unwrap();
    (topo, exec)
}

fn events(id: NodeId, t: TransportSlice, out: &mut Vec<GestureEvent>) {
    if id != NodeId(1) && id != NodeId(3) {
        return;
    }
    let end = t.start_frame + t.frames as u64;
    let pitch = if id == NodeId(1) { 60. } else { 67. };
    // Track `ta` is still sounding at the end of the render.
    let off = if id == NodeId(1) { 40_000 } else { 12_000 };
    for (at, on) in [(0u64, true), (off, false)] {
        if (t.start_frame..end).contains(&at) {
            out.push(GestureEvent {
                sample_offset: (at - t.start_frame) as u32,
                kind: if on {
                    GestureKind::NoteOn {
                        voice_slot: 0,
                        voicing_id: DefId(1),
                        tone_id: DefId(1),
                        pitch_midi: pitch,
                        velocity: 0.8,
                    }
                } else {
                    GestureKind::NoteOff {
                        voice_slot: 0,
                        tone_id: DefId(1),
                        release_velocity: 0.,
                    }
                },
            });
        }
    }
}

type Render = (Vec<f32>, BTreeMap<String, (Vec<f32>, Vec<f32>)>);

fn render(limiter: bool, master_limiter: bool) -> (u64, Render) {
    let (topo, mut exec) = build(limiter, master_limiter);
    let mut stems = BTreeMap::new();
    let (left, _) = exec
        .try_render_with_events(&topo.spine, RATE, 0, FRAMES, events, Some(&mut stems))
        .unwrap();
    (exec.total_latency_frames(), (left, stems))
}

const FRAMES: usize = 30_000;

#[test]
fn limiter_latency_leaves_master_and_stems_on_the_timeline() {
    let (none, dry) = render(false, false);
    assert_eq!(none, 0);
    assert!(
        dry.0[FRAMES - 1].abs() > 1e-4,
        "the dry render still sounds at its end"
    );
    for (limiter, master_limiter, latency) in
        [(true, false, 240), (false, true, 240), (true, true, 480)]
    {
        let label = format!("track limiter {limiter}, master limiter {master_limiter}");
        let (total, (master, stems)) = render(limiter, master_limiter);
        assert_eq!(total, latency, "{label}");
        assert_eq!(master, dry.0, "{label}: master moved or lost its end");
        for name in ["ta", "tb"] {
            assert_eq!(stems[name].0, dry.1[name].0, "{label}: stem {name}");
        }
        let summed = stems["ta"].0.iter().zip(&stems["tb"].0).map(|(a, b)| a + b);
        assert!(
            summed.eq(master.iter().copied()),
            "{label}: stems do not sum to master"
        );

        // The same range rendered in pieces is one continuous stream.
        let (topo, mut exec) = build(limiter, master_limiter);
        let mut joined = Vec::new();
        for (start, frames) in [(0u64, 1000usize), (1000, 4096), (5096, 24_904)] {
            let (left, _) = exec
                .try_render_with_events(&topo.spine, RATE, start, frames, events, None)
                .unwrap();
            joined.extend(left);
        }
        assert_eq!(joined, master, "{label}: continuation differs");
    }
}
