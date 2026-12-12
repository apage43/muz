use super::*;
use muz_rt::{AudioBlock, SnapshotBlob, SnapshotReader, SnapshotWriter};
use muz_types::*;

struct Probe {
    id: NodeId,
    latency: u32,
    counter: u64,
}
impl SnapshotBlob for Probe {
    fn snapshot_byte_len(&self) -> usize {
        18
    }
    fn write_snapshot(&self, rate: u32, buf: &mut [u8]) -> Result<usize, SnapshotError> {
        let mut w = SnapshotWriter::new(buf);
        w.write_header(3, 1, rate)?;
        w.write_u64(self.counter)?;
        Ok(w.position())
    }
    fn read_snapshot(&mut self, rate: u32, buf: &[u8]) -> Result<(), SnapshotError> {
        let mut r = SnapshotReader::new(buf);
        r.read_header(3, 1, rate)?;
        self.counter = r.read_u64()?;
        Ok(())
    }
}
impl AudioKernel for Probe {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactCheckpoint {
            prefix_digest: 13,
            max_interval_frames: 128,
        }
    }
    fn reset(&mut self, _: u32) {
        self.counter = 0;
    }
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                out[i] = if self.id == NodeId(2) {
                    audio.inputs[ch][i]
                } else {
                    self.counter
                        .checked_sub(self.latency as u64)
                        .map_or(0., |t| if t % 97 == 0 { 1. } else { 0. })
                };
            }
            self.counter += 1;
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}
fn session() -> SessionTopology {
    let mut t = SessionTopology::default();
    for id in 0..3 {
        t.devices.push(DeviceInstanceSpec {
            node_id: NodeId(id),
            path: id.to_string(),
            spec: DeviceSpec {
                type_id: "probe".into(),
                category: DeviceCategory::Instrument,
                params: vec![],
                audio_in_channels: 2,
                audio_out_channels: 2,
                sidechain_in_channels: 0,
                supports_exact_checkpoint: true,
            },
            param_values: vec![],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
    }
    for id in 0..2 {
        t.edges.push(AudioEdge {
            from: NodeId(id),
            to: NodeId(2),
            gain_db: 0.,
            is_sidechain: false,
        });
    }
    for i in 0..2 {
        t.spine.sections.push(SectionSpine {
            id: i.to_string(),
            span: TickSpan {
                start: ScoreTick(i * CANONICAL_PPQ),
                end: ScoreTick((i + 1) * CANONICAL_PPQ),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.),
            harmony: vec![],
            meter_changes: vec![],
        });
    }
    t
}
fn executor(t: &SessionTopology) -> GraphExecutor {
    let kernels = (0..3)
        .map(|i| {
            let id = NodeId(i);
            (
                id,
                Box::new(Probe {
                    id,
                    latency: if i == 1 { 64 } else { 0 },
                    counter: 0,
                }) as Box<dyn AudioKernel>,
            )
        })
        .collect();
    GraphExecutor::new(t, kernels).unwrap()
}
#[test]
fn cycle_and_dangling_edge() {
    let mut t = session();
    t.edges.push(AudioEdge {
        from: NodeId(2),
        to: NodeId(0),
        gain_db: 0.,
        is_sidechain: true,
    });
    assert!(matches!(
        CompiledGraph::from_topology(&t),
        Err(GraphError::CycleDetected)
    ));
    t.edges[2].from = NodeId(9);
    assert!(matches!(
        CompiledGraph::from_topology(&t),
        Err(GraphError::UnknownNode(NodeId(9)))
    ));
}
#[test]
fn branches_sum_in_phase_across_blocks() {
    let t = session();
    let mut exec = executor(&t);
    assert_eq!(
        exec.graph().waves,
        [vec![NodeId(0), NodeId(1)], vec![NodeId(2)]]
    );
    assert_eq!(exec.graph().edge_compensation_frames, [64, 0]);
    let (l, r) = exec
        .try_render(&t.spine, 1024, 0, 600, |_, _| vec![], None)
        .unwrap();
    assert_eq!(l, r);
    for (i, v) in l.into_iter().enumerate() {
        assert_eq!(v, if i % 97 == 0 { 2. } else { 0. });
    }
}
#[test]
fn section_checkpoint_restores_delay_and_kernel_state() {
    let t = session();
    let full = executor(&t)
        .try_render(&t.spine, 1024, 0, 1024, |_, _| vec![], None)
        .unwrap();
    let mut running = executor(&t);
    // Section "1" starts on beat 1: frame 512 at 120 bpm and 1024 frames/s.
    let boundary = crate::plan_section_render(&t.spine, "1", 1024)
        .unwrap()
        .start_frame;
    assert_eq!(boundary, 512);
    running
        .try_render(&t.spine, 1024, 0, boundary as usize, |_, _| vec![], None)
        .unwrap();
    let saved = running.save_checkpoints(1024, Default::default()).unwrap();
    let mut resumed = executor(&t);
    resumed.restore_checkpoints(1024, &saved).unwrap();
    let section = resumed
        .try_render(&t.spine, 1024, boundary, 512, |_, _| vec![], None)
        .unwrap();
    assert_eq!(section.0, full.0[512..]);
    assert_eq!(section.1, full.1[512..]);
}
#[test]
fn opaque_digest_follows_inputs() {
    let mut t = session();
    t.devices[2].spec.category = DeviceCategory::ExternalPlugin;
    t.devices[2].spec.supports_exact_checkpoint = false;
    let digest = |t: &SessionTopology, seed| {
        let graph =
            CompiledGraph::from_topology_with_sources(t, &BTreeMap::from([(NodeId(0), seed)]))
                .unwrap();
        let stems = graph.opaque_stem_nodes();
        assert_eq!(stems.len(), 1);
        assert_eq!(stems[0].0, NodeId(2));
        stems[0].1
    };
    let original = digest(&t, 1);
    assert_ne!(original, digest(&t, 2));
    t.devices[0].param_values.push((ParamIdx(1), 5.));
    assert_ne!(original, digest(&t, 1));
}

#[test]
fn sidechain_is_isolated_from_main_and_stems() {
    let mut t = session();
    t.edges[0].gain_db = -6.;
    t.edges[1].is_sidechain = true;
    t.tracks.push(TrackBinding {
        track_id: "a".into(),
        part_id: None,
        instrument_node: Some(NodeId(0)),
        insert_nodes: vec![],
        output_bus: String::new(),
        send_gain_db: 0.,
        pan: 0.,
        solo: false,
        extra_sends: vec![],
    });
    let mut stems = BTreeMap::new();
    let master = executor(&t)
        .try_render(&t.spine, 1024, 0, 128, |_, _| vec![], Some(&mut stems))
        .unwrap();
    assert_eq!(stems["a"].0[0], 1.);
    assert_eq!(master.0[0], 10f32.powf(-6. / 20.));
}

#[test]
fn scheduled_pipeline_preserves_compensation_and_continuation() {
    let t = session();
    let schedule = muz_perform::GestureSchedule::new(&[], &t.spine, 48_000);
    let frames = 256 * 32 * 5 + 3;
    let mut sequential = executor(&t);
    let mut parallel = executor(&t);
    assert_eq!(
        parallel
            .try_render_scheduled(&schedule, 48_000, 0, frames)
            .unwrap(),
        sequential
            .try_render_with_events(
                &schedule.tempo,
                48_000,
                0,
                frames,
                schedule.render_events(),
                None
            )
            .unwrap()
    );
    assert_eq!(
        parallel
            .try_render_scheduled(&schedule, 48_000, frames as u64, 257)
            .unwrap(),
        sequential
            .try_render_with_events(
                &schedule.tempo,
                48_000,
                frames as u64,
                257,
                schedule.render_events(),
                None
            )
            .unwrap()
    );
}

#[test]
fn independent_opaque_processors_can_overlap() {
    if std::thread::available_parallelism().map_or(1, usize::from) < 2 {
        return;
    }
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    struct Peer {
        id: NodeId,
        send: SyncSender<()>,
        receive: Receiver<()>,
    }
    impl SnapshotBlob for Peer {
        fn snapshot_byte_len(&self) -> usize {
            0
        }
        fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
            Err(SnapshotError::UnsupportedByKernel)
        }
        fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
            Err(SnapshotError::UnsupportedByKernel)
        }
    }
    impl AudioKernel for Peer {
        fn node_id(&self) -> NodeId {
            self.id
        }
        fn horizon(&self) -> RenderHorizon {
            RenderHorizon::OpaqueCachedStem { input_digest: 0 }
        }
        fn reset(&mut self, _: u32) {}
        fn process(
            &mut self,
            _: TransportSlice,
            _: &[GestureEvent],
            _: &mut AudioBlock<'_>,
        ) -> muz_rt::ProcessStatus {
            self.send.send(()).unwrap();
            self.receive
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("independent processor was not dispatched");
            muz_rt::ProcessStatus::SOUNDING
        }
    }
    let mut t = session();
    for d in &mut t.devices[..2] {
        d.spec.category = DeviceCategory::ExternalPlugin;
    }
    let (tx1, rx1) = sync_channel(1);
    let (tx2, rx2) = sync_channel(1);
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    kernels.insert(
        NodeId(0),
        Box::new(Peer {
            id: NodeId(0),
            send: tx1,
            receive: rx2,
        }),
    );
    kernels.insert(
        NodeId(1),
        Box::new(Peer {
            id: NodeId(1),
            send: tx2,
            receive: rx1,
        }),
    );
    kernels.insert(
        NodeId(2),
        Box::new(Probe {
            id: NodeId(2),
            latency: 0,
            counter: 0,
        }),
    );
    GraphExecutor::new(&t, kernels)
        .unwrap()
        .try_render(&t.spine, 48_000, 0, 256, |_, _| Vec::new(), None)
        .unwrap();
}

#[test]
fn frozen_downstream_stem_prunes_upstream_slot_needed() {
    let mut t = session();
    // Chain: NodeId(0) (instrument, non-tap) -> NodeId(1) (insert/tap) -> NodeId(2) (master)
    t.edges = vec![
        AudioEdge {
            from: NodeId(0),
            to: NodeId(1),
            gain_db: 0.0,
            is_sidechain: false,
        },
        AudioEdge {
            from: NodeId(1),
            to: NodeId(2),
            gain_db: 0.0,
            is_sidechain: false,
        },
    ];
    t.tracks = vec![TrackBinding {
        track_id: "lead".into(),
        part_id: None,
        instrument_node: Some(NodeId(0)),
        insert_nodes: vec![NodeId(1)],
        output_bus: "master".into(),
        send_gain_db: 0.0,
        pan: 0.0,
        solo: false,
        extra_sends: Vec::new(),
    }];
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for id in [NodeId(0), NodeId(1), NodeId(2)] {
        kernels.insert(
            id,
            Box::new(Probe {
                id,
                latency: 0,
                counter: 0,
            }),
        );
    }
    let mut exec = GraphExecutor::new(&t, kernels).unwrap();
    assert!(exec.is_slot_needed(NodeId(0)));
    assert!(exec.is_slot_needed(NodeId(1)));
    assert!(exec.is_slot_needed(NodeId(2)));

    exec.set_frozen_stem(
        NodeId(1),
        std::sync::Arc::new((vec![0.5; 256], vec![0.5; 256])),
    );
    assert!(
        !exec.is_slot_needed(NodeId(0)),
        "upstream node behind a frozen stem must not be marked needed"
    );
    assert!(exec.is_slot_needed(NodeId(1)));
    assert!(exec.is_slot_needed(NodeId(2)));

    exec.clear_frozen_stem(NodeId(1));
    assert!(exec.is_slot_needed(NodeId(0)));
}

#[test]
fn cacheable_stem_nodes_includes_string_instrument_and_custom_predicate() {
    let mut t = session();
    t.devices[0].spec.type_id = "synth.string_instrument".into();
    t.devices[0].spec.category = DeviceCategory::Instrument;
    t.devices[0].spec.supports_exact_checkpoint = true;
    t.devices[1].spec.type_id = "synth.studio".into();
    t.devices[1].spec.category = DeviceCategory::Instrument;
    t.devices[1].spec.supports_exact_checkpoint = true;
    t.devices[2].spec.category = DeviceCategory::ExternalPlugin;
    t.devices[2].spec.supports_exact_checkpoint = false;

    let graph = CompiledGraph::from_topology(&t).unwrap();
    let default_nodes = graph.cacheable_stem_nodes();
    assert_eq!(default_nodes.len(), 2);
    assert_eq!(default_nodes[0].node_id, NodeId(0));
    assert_eq!(default_nodes[0].kind, StemCacheKind::Native);
    assert_eq!(default_nodes[1].node_id, NodeId(2));
    assert_eq!(default_nodes[1].kind, StemCacheKind::Opaque);

    // Custom predicates allow other expensive native synths to opt in cleanly.
    let custom_nodes = graph.cacheable_stem_nodes_matching(|node| {
        is_cacheable_native_stem_type(&node.spec.type_id) || node.spec.type_id == "synth.studio"
    });
    assert_eq!(custom_nodes.len(), 3);
    assert_eq!(custom_nodes[1].node_id, NodeId(1));
    assert_eq!(custom_nodes[1].kind, StemCacheKind::Native);
}

#[test]
fn node_input_digest_survives_node_id_renumbering_from_downstream_mix_edits() {
    let mut base = session();
    base.devices[0].spec.type_id = "synth.string_instrument".into();
    base.devices[0].path = "strings.string_instrument".into();
    let g_base =
        CompiledGraph::from_topology_with_sources(&base, &BTreeMap::from([(NodeId(0), 42)]))
            .unwrap();
    let d_base = g_base.node_input_digest(NodeId(0)).unwrap();

    // Simulate adding a downstream bus/insert that renumbers every NodeId.
    let mut shifted = base.clone();
    shifted.devices[0].node_id = NodeId(5);
    shifted.devices[1].node_id = NodeId(6);
    shifted.devices[2].node_id = NodeId(7);
    shifted.edges = vec![
        AudioEdge {
            from: NodeId(5),
            to: NodeId(7),
            gain_db: -3.0,
            is_sidechain: false,
        },
        AudioEdge {
            from: NodeId(6),
            to: NodeId(7),
            gain_db: 0.0,
            is_sidechain: false,
        },
    ];
    let g_shifted =
        CompiledGraph::from_topology_with_sources(&shifted, &BTreeMap::from([(NodeId(5), 42)]))
            .unwrap();
    assert_eq!(
        g_shifted.node_input_digest(NodeId(5)).unwrap(),
        d_base,
        "renumbering NodeIds or changing downstream mix gains must not invalidate upstream stem digest"
    );

    // Mutating an upstream parameter or event digest must invalidate immediately.
    let g_event_change =
        CompiledGraph::from_topology_with_sources(&shifted, &BTreeMap::from([(NodeId(5), 43)]))
            .unwrap();
    assert_ne!(g_event_change.node_input_digest(NodeId(5)).unwrap(), d_base);

    shifted.devices[0].param_values.push((ParamIdx(2), 0.75));
    let g_param_change =
        CompiledGraph::from_topology_with_sources(&shifted, &BTreeMap::from([(NodeId(5), 42)]))
            .unwrap();
    assert_ne!(g_param_change.node_input_digest(NodeId(5)).unwrap(), d_base);
}

#[test]
fn opaque_host_identity_cannot_hide_changed_upstream_audio() {
    let mut topo = session();
    topo.devices[0].spec.type_id = "synth.string_instrument".into();
    topo.devices[2].spec.category = DeviceCategory::ExternalPlugin;
    topo.devices[2].spec.supports_exact_checkpoint = false;

    let keys = |topo: &SessionTopology, dsp: &str, build: &str, latency: u32| {
        let inputs = BTreeMap::from([(NodeId(0), 987u64)]);
        let mut graph = CompiledGraph::from_topology_with_sources(topo, &inputs).unwrap();
        let id = NodeId(2);
        graph.derived_horizons.remove(&id);
        let host = graph.nodes.get_mut(&id).unwrap();
        host.horizon = RenderHorizon::OpaqueCachedStem { input_digest: 42 };
        host.latency_frames = latency;
        let graph = graph.bind_build(topo, &inputs, build, dsp);
        let opaque = graph.opaque_stem_nodes();
        let native = graph.node_input_digest(NodeId(0)).unwrap();
        (native, opaque[0].1)
    };
    // Changing a formula does not require changing a reset snapshot.
    let reset = |gain: f32| {
        let mut probe = Probe {
            id: NodeId(0),
            latency: 0,
            counter: 0,
        };
        probe.reset(48000);
        let mut bytes = vec![0; probe.snapshot_byte_len()];
        probe.write_snapshot(48000, &mut bytes).unwrap();
        let formula = format!("gain-{:08x}", gain.to_bits());
        (bytes, keys(&topo, &formula, "build", 0))
    };
    let (before, a) = reset(1.);
    let (after, b) = reset(0.5);
    assert_eq!(before, after);
    assert_ne!(a.0, b.0);
    assert_ne!(a.1, b.1);

    let base = keys(&topo, "a", "build", 0);
    assert_eq!(base, keys(&topo, "a", "build", 0));
    assert_ne!(base.1, keys(&topo, "a", "rebuilt", 0).1);
    assert_ne!(base.1, keys(&topo, "a", "build", 512).1);
    topo.devices[0].param_values.push((ParamIdx(1), 0.25));
    assert_ne!(base.1, keys(&topo, "a", "build", 0).1);
}

#[test]
fn audio_input_encoding_separates_fields_and_automation() {
    use identity::audio_digest;
    assert_ne!(
        audio_digest("input", &("ab", "c")),
        audio_digest("input", &("a", "bc"))
    );
    assert_ne!(audio_digest("input", &0u32), audio_digest("output", &0u32));
    let mut topo = session();
    topo.automations.push(AutomationSegment {
        target_node: NodeId(0),
        node_path: "0".into(),
        param: ParamIdx(1),
        span: topo.spine.sections[0].span,
        from_value: 0.,
        to_value: 1.,
        smooth: false,
        waypoints: vec![(ScoreTick(30), 0.6, true)],
    });
    let key = |t: &SessionTopology| {
        CompiledGraph::from_topology_with_sources(t, &BTreeMap::new())
            .unwrap()
            .node_input_digest(NodeId(2))
            .unwrap()
    };
    let a = key(&topo);
    topo.automations[0].waypoints[0].1 = 0.7;
    assert_ne!(key(&topo), a);
}
