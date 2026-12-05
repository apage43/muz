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
        let mut k = instantiate_kernel(d, RATE);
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
    for (at, on) in [(0u64, true), (12_000, false)] {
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

fn onset(x: &[f32]) -> usize {
    x.iter().position(|v| v.abs() > 1e-4).unwrap()
}

#[test]
fn real_limiter_alignment() {
    for (lim, mlim) in [(false, false), (true, false), (false, true), (true, true)] {
        let (topo, mut exec) = build(lim, mlim);
        let mut stems = BTreeMap::new();
        let (l, _r) = exec
            .try_render_with_events(&topo.spine, RATE, 0, 30_000, events, Some(&mut stems))
            .unwrap();
        let resid = (0..l.len())
            .map(|i| (stems["ta"].0[i] + stems["tb"].0[i] - l[i]).abs())
            .fold(0f32, f32::max);
        let peak = l.iter().fold(0f32, |a, b| a.max(b.abs()));
        eprintln!(
            "lim={lim} mlim={mlim} total={} onset master={} ta={} tb={} peak={peak} stems-master residual={resid} last={}",
            exec.total_latency_frames(),
            onset(&l),
            onset(&stems["ta"].0),
            onset(&stems["tb"].0),
            l[29_999]
        );
        let (topo2, mut exec2) = build(lim, mlim);
        let mut joined = Vec::new();
        for (s, n) in [(0u64, 1000usize), (1000, 4096), (5096, 24_904)] {
            joined.extend(
                exec2
                    .try_render_with_events(&topo2.spine, RATE, s, n, events, None)
                    .unwrap()
                    .0,
            );
        }
        assert!(joined == l, "continuation differs");
    }
}
