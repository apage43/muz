use super::*;
use muz_rt::{AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::{
    BusBinding, DeviceCategory, DeviceInstanceSpec, DeviceSpec, Meter, RenderHorizon, ScoreTick,
    SectionSpine, TempoCurve, TickSpan, TrackBinding, VoiceMode,
};

struct ConstKernel(NodeId, f32);
impl SnapshotBlob for ConstKernel {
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
impl AudioKernel for ConstKernel {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            audio.outputs[0][i] = self.1;
            audio.outputs[1][i] = self.1;
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

struct PassKernel(NodeId);
impl SnapshotBlob for PassKernel {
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
impl AudioKernel for PassKernel {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            audio.outputs[0][i] = audio.inputs[0][i];
            audio.outputs[1][i] = audio.inputs[1][i];
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

#[test]
fn render_block_live_applies_mix_overrides_and_reports_peaks() {
    let spine = FormSpine {
        key: None,
        pickup_ticks: ScoreTick(0),
        tail_s: None,
        sections: vec![SectionSpine {
            id: "s1".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(Meter { beats: 4, unit: 4 }.bar_ticks().0),
            },
            meter: Meter { beats: 4, unit: 4 },
            meter_changes: vec![],
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: vec![],
        }],
        part_overrides: BTreeMap::new(),
        section_keys: BTreeMap::new(),
    };
    let topo = SessionTopology {
        piece_name: "live_test".into(),
        spine: spine.clone(),
        devices: vec![
            DeviceInstanceSpec {
                node_id: NodeId(1),
                path: "a".into(),
                spec: DeviceSpec {
                    type_id: "const".into(),
                    category: DeviceCategory::Instrument,
                    audio_in_channels: 0,
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: vec![],
                    supports_exact_checkpoint: true,
                },
                param_values: vec![],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            },
            DeviceInstanceSpec {
                node_id: NodeId(2),
                path: "master".into(),
                spec: DeviceSpec {
                    type_id: "bus.stereo".into(),
                    category: DeviceCategory::BusFx,
                    audio_in_channels: 2,
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: vec![],
                    supports_exact_checkpoint: true,
                },
                param_values: vec![],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            },
        ],
        edges: vec![AudioEdge {
            from: NodeId(1),
            to: NodeId(2),
            gain_db: 0.0,
            is_sidechain: false,
        }],
        tracks: vec![TrackBinding {
            track_id: "a".into(),
            part_id: None,
            instrument_node: Some(NodeId(1)),
            insert_nodes: vec![],
            output_bus: "master".into(),
            send_gain_db: 0.0,
            pan: 0.0,
            solo: false,
            extra_sends: vec![],
        }],
        buses: vec![BusBinding {
            bus_id: "master".into(),
            node_id: NodeId(2),
            insert_nodes: vec![],
            output_bus: None,
            gain_db: 0.0,
            pan: 0.0,
        }],
        automations: vec![],
        gates: vec![],
    };
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    kernels.insert(NodeId(1), Box::new(ConstKernel(NodeId(1), 0.5)));
    kernels.insert(NodeId(2), Box::new(PassKernel(NodeId(2))));
    let mut exec = GraphExecutor::new(&topo, kernels).unwrap();

    let mut out_l = [0.0_f32; 256];
    let mut out_r = [0.0_f32; 256];
    let mut peaks_l = [0.0_f32; 1];
    let mut peaks_r = [0.0_f32; 1];

    // A frozen strip uses absolute frames and keeps downstream meters and pan live.
    let pcm = Arc::new((vec![0.25; 300], vec![0.75; 300]));
    exec.set_frozen_stem(NodeId(1), pcm);
    let frozen_mix = BTreeMap::from([(NodeId(1), LiveMixOverride::from_db_delta(0., 1., true))]);
    exec.try_render_block_live(
        &spine,
        48_000,
        298,
        4,
        |_, _, _| {},
        &frozen_mix,
        &[NodeId(1)],
        &mut out_l,
        &mut out_r,
        &mut peaks_l,
        &mut peaks_r,
    )
    .unwrap();
    assert_eq!(&out_l[..4], &[0.; 4]);
    assert_eq!(&out_r[..4], &[0.75, 0.75, 0., 0.]);
    assert_eq!(peaks_r[0], 0.75);
    exec.clear_frozen_stem(NodeId(1));

    // Hard-pan right
    let mut ov = BTreeMap::new();
    ov.insert(NodeId(1), LiveMixOverride::from_db_delta(0.0, 1.0, true));
    let (ml, mr) = exec
        .try_render_block_live(
            &spine,
            48_000,
            0,
            256,
            |_, _, _| {},
            &ov,
            &[NodeId(1)],
            &mut out_l,
            &mut out_r,
            &mut peaks_l,
            &mut peaks_r,
        )
        .unwrap();
    assert!(ml < 1e-6);
    assert!((mr - 0.5).abs() < 1e-5);
    assert!(peaks_l[0] < 1e-6);
    assert!((peaks_r[0] - 0.5).abs() < 1e-5);

    // Muted: the strip fades out over the fader glide, then stays silent.
    ov.insert(NodeId(1), LiveMixOverride::from_db_delta(0.0, 0.0, false));
    let glide = (FADER_RAMP_SECONDS * 48_000.) as u64;
    let mut start = 256;
    while start < 256 + glide {
        exec.try_render_block_live(
            &spine,
            48_000,
            start,
            256,
            |_, _, _| {},
            &ov,
            &[NodeId(1)],
            &mut out_l,
            &mut out_r,
            &mut peaks_l,
            &mut peaks_r,
        )
        .unwrap();
        start += 256;
    }
    let (ml2, mr2) = exec
        .try_render_block_live(
            &spine,
            48_000,
            start,
            256,
            |_, _, _| {},
            &ov,
            &[NodeId(1)],
            &mut out_l,
            &mut out_r,
            &mut peaks_l,
            &mut peaks_r,
        )
        .unwrap();
    assert_eq!(ml2, 0.0);
    assert_eq!(mr2, 0.0);
}
