use super::*;
use muz_perform::frame_to_transport_slice;
use muz_rt::AudioBlock;
use muz_types::{GestureEvent, TransportSlice};

const BLOCK: usize = 256;
pub type StereoBuffer = (Vec<f32>, Vec<f32>);
type Block = [[f32; BLOCK]; 2];

/// Real-time per-node mix override applied during [`GraphExecutor::render_block_live`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveMixOverride {
    /// Linear gain multiplier applied on top of the topology's edge gain (`1.0` = unity).
    pub gain_scale: f32,
    /// Stereo balance pan in `-1.0..=1.0` (`0.0` = center).
    pub pan: f32,
    /// When `false` (muted or excluded by solo), output is silenced before downstream routing.
    pub audible: bool,
}

impl Default for LiveMixOverride {
    fn default() -> Self {
        Self {
            gain_scale: 1.0,
            pan: 0.0,
            audible: true,
        }
    }
}

impl LiveMixOverride {
    pub fn from_db_delta(delta_db: f32, pan: f32, audible: bool) -> Self {
        Self {
            gain_scale: if audible {
                10.0_f32.powf(delta_db / 20.0)
            } else {
                0.0
            },
            pan: pan.clamp(-1.0, 1.0),
            audible,
        }
    }
}
#[derive(Clone)]
struct Delay {
    ring: Vec<[f32; 2]>,
    cursor: usize,
}
impl Delay {
    fn push(&mut self, input: [f32; 2]) -> [f32; 2] {
        if self.ring.is_empty() {
            return input;
        }
        let output = std::mem::replace(&mut self.ring[self.cursor], input);
        self.cursor = (self.cursor + 1) % self.ring.len();
        output
    }
}

#[derive(Clone)]
pub struct GraphCheckpoint {
    input_digests: BTreeMap<NodeId, u64>,
    rate: u32,
    states: BTreeMap<NodeId, Vec<u8>>,
    delays: Vec<Delay>,
    edges: Vec<AudioEdge>,
    nodes: BTreeMap<NodeId, GraphNode>,
}
pub struct GraphExecutor {
    graph: CompiledGraph,
    kernels: BTreeMap<NodeId, Box<dyn AudioKernel>>,
    delays: Vec<Delay>,
    buffers: BTreeMap<NodeId, Block>,
    master: Option<NodeId>,
    tracks: BTreeMap<String, NodeId>,
}
impl GraphExecutor {
    pub fn graph(&self) -> &CompiledGraph {
        &self.graph
    }
    pub fn new(
        topology: &SessionTopology,
        kernels: BTreeMap<NodeId, Box<dyn AudioKernel>>,
    ) -> Result<Self, GraphError> {
        Self::with_source_digests(topology, kernels, &BTreeMap::new())
    }
    pub fn with_source_digests(
        topology: &SessionTopology,
        kernels: BTreeMap<NodeId, Box<dyn AudioKernel>>,
        sources: &BTreeMap<NodeId, u64>,
    ) -> Result<Self, GraphError> {
        let graph = CompiledGraph::from_kernels_with_sources(topology, &kernels, sources)?;
        let delays = graph
            .edge_compensation_frames
            .iter()
            .map(|&n| Delay {
                ring: vec![[0.; 2]; n as usize],
                cursor: 0,
            })
            .collect();
        let mut tracks = BTreeMap::new();
        let check = |id| {
            if graph.nodes.contains_key(&id) {
                Ok(id)
            } else {
                Err(GraphError::UnknownNode(id))
            }
        };
        for t in &topology.tracks {
            if let Some(id) = t.insert_nodes.last().copied().or(t.instrument_node) {
                tracks.insert(t.track_id.clone(), check(id)?);
            }
        }
        let master = topology
            .buses
            .iter()
            .find(|b| b.bus_id == "master")
            .or_else(|| topology.buses.iter().find(|b| b.output_bus.is_none()))
            .map(|b| check(b.insert_nodes.last().copied().unwrap_or(b.node_id)))
            .transpose()?
            .or_else(|| graph.waves.last()?.last().copied());
        let buffers = graph
            .nodes
            .keys()
            .map(|&id| (id, [[0.; BLOCK]; 2]))
            .collect();
        Ok(Self {
            graph,
            kernels,
            delays,
            buffers,
            master,
            tracks,
        })
    }
    pub fn save_checkpoints(&self, sample_rate: u32) -> Result<GraphCheckpoint, GraphError> {
        let mut states = BTreeMap::new();
        for (&id, k) in &self.kernels {
            let mut buf = vec![0; k.snapshot_byte_len()];
            let n = k.write_snapshot(sample_rate, &mut buf)?;
            buf.truncate(n);
            states.insert(id, buf);
        }
        Ok(GraphCheckpoint {
            input_digests: self.graph.input_digests.clone(),
            rate: sample_rate,
            states,
            delays: self.delays.clone(),
            edges: self.graph.edges.clone(),
            nodes: self.graph.nodes.clone(),
        })
    }
    pub fn restore_checkpoints(
        &mut self,
        sample_rate: u32,
        checkpoint: &GraphCheckpoint,
    ) -> Result<(), GraphError> {
        if checkpoint.rate != sample_rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: sample_rate,
                found: checkpoint.rate,
            }
            .into());
        }
        if checkpoint.input_digests != self.graph.input_digests
            || checkpoint.edges != self.graph.edges
            || checkpoint.nodes != self.graph.nodes
            || checkpoint.states.keys().ne(self.kernels.keys())
        {
            return Err(SnapshotError::CorruptPayload.into());
        }
        let backup = self.save_checkpoints(sample_rate)?;
        for (&id, k) in &mut self.kernels {
            if let Err(err) = k.read_snapshot(sample_rate, &checkpoint.states[&id]) {
                for (&prior, k) in self.kernels.range_mut(..=id) {
                    k.read_snapshot(sample_rate, &backup.states[&prior])?;
                }
                return Err(err.into());
            }
        }
        self.delays.clone_from(&checkpoint.delays);
        Ok(())
    }
    pub fn render(
        &mut self,
        spine: &FormSpine,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        mut events: impl FnMut(NodeId, TransportSlice) -> Vec<GestureEvent>,
        mut stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    ) -> StereoBuffer {
        let mut master = (Vec::with_capacity(frames), Vec::with_capacity(frames));
        for offset in (0..frames).step_by(BLOCK) {
            let n = (frames - offset).min(BLOCK);
            let transport = frame_to_transport_slice(
                spine,
                sample_rate,
                start_frame.saturating_add(offset as u64),
                n as u32,
            );
            for &id in self.graph.waves.iter().flatten() {
                let mut main = [[0.; BLOCK]; 2];
                let mut side = [[0.; BLOCK]; 2];
                let mut has_side = false;
                for &i in &self.graph.incoming[&id] {
                    let edge = &self.graph.edges[i];
                    let gain = 10f32.powf(edge.gain_db / 20.);
                    let source = &self.buffers[&edge.from];
                    let dest = if edge.is_sidechain {
                        has_side = true;
                        &mut side
                    } else {
                        &mut main
                    };
                    for frame in 0..n {
                        let pair = self.delays[i].push([source[0][frame], source[1][frame]]);
                        for ch in 0..2 {
                            dest[ch][frame] += gain * pair[ch];
                        }
                    }
                }
                let [l, r] = self.buffers.get_mut(&id).unwrap();
                l[..n].fill(0.);
                r[..n].fill(0.);
                let side_channels = [&side[0][..n], &side[1][..n]];
                self.kernels.get_mut(&id).unwrap().process(
                    transport,
                    &events(id, transport),
                    &mut AudioBlock {
                        inputs: &[&main[0][..n], &main[1][..n]],
                        sidechain: if has_side { &side_channels } else { &[] },
                        outputs: &mut [&mut l[..n], &mut r[..n]],
                        frames: n,
                        sample_rate,
                    },
                );
            }
            if let Some(stems) = stems.as_deref_mut() {
                for (track, id) in &self.tracks {
                    let buf = stems.entry(track.clone()).or_default();
                    append(buf, &self.buffers[id], n);
                }
            }
            if let Some(id) = self.master {
                append(&mut master, &self.buffers[&id], n);
            } else {
                master.0.resize(offset + n, 0.);
                master.1.resize(offset + n, 0.);
            }
        }
        master
    }

    /// Reset all kernels and delay compensation lines to a clean initial state.
    pub fn reset_all(&mut self, sample_rate: u32) {
        for kernel in self.kernels.values_mut() {
            kernel.reset(sample_rate);
        }
        for delay in &mut self.delays {
            delay.ring.fill([0.0; 2]);
            delay.cursor = 0;
        }
        for buf in self.buffers.values_mut() {
            buf[0].fill(0.0);
            buf[1].fill(0.0);
        }
    }

    /// Render a single live block (up to 256 frames per chunk) directly into pre-allocated
    /// stereo output slices, applying real-time mute/solo/gain/pan overrides and computing
    /// per-strip and master peak levels with zero output `Vec` allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn render_block_live(
        &mut self,
        spine: &FormSpine,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        mut events: impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        mix_overrides: &BTreeMap<NodeId, LiveMixOverride>,
        strip_nodes: &[NodeId],
        out_l: &mut [f32],
        out_r: &mut [f32],
        strip_peaks_l: &mut [f32],
        strip_peaks_r: &mut [f32],
    ) -> (f32, f32) {
        let total = frames.min(out_l.len()).min(out_r.len());
        out_l[..total].fill(0.0);
        out_r[..total].fill(0.0);
        for p in strip_peaks_l.iter_mut() {
            *p = 0.0;
        }
        for p in strip_peaks_r.iter_mut() {
            *p = 0.0;
        }
        let mut master_peak_l = 0.0_f32;
        let mut master_peak_r = 0.0_f32;
        let mut scratch_events: Vec<GestureEvent> = Vec::new();

        for offset in (0..total).step_by(BLOCK) {
            let n = (total - offset).min(BLOCK);
            let transport = frame_to_transport_slice(
                spine,
                sample_rate,
                start_frame.saturating_add(offset as u64),
                n as u32,
            );
            for &id in self.graph.waves.iter().flatten() {
                let mut main = [[0.; BLOCK]; 2];
                let mut side = [[0.; BLOCK]; 2];
                let mut has_side = false;
                for &i in &self.graph.incoming[&id] {
                    let edge = &self.graph.edges[i];
                    let gain = 10f32.powf(edge.gain_db / 20.);
                    let source = &self.buffers[&edge.from];
                    let dest = if edge.is_sidechain {
                        has_side = true;
                        &mut side
                    } else {
                        &mut main
                    };
                    for frame in 0..n {
                        let pair = self.delays[i].push([source[0][frame], source[1][frame]]);
                        for ch in 0..2 {
                            dest[ch][frame] += gain * pair[ch];
                        }
                    }
                }
                let [l, r] = self.buffers.get_mut(&id).unwrap();
                l[..n].fill(0.);
                r[..n].fill(0.);
                let side_channels = [&side[0][..n], &side[1][..n]];
                scratch_events.clear();
                events(id, transport, &mut scratch_events);
                self.kernels.get_mut(&id).unwrap().process(
                    transport,
                    &scratch_events,
                    &mut AudioBlock {
                        inputs: &[&main[0][..n], &main[1][..n]],
                        sidechain: if has_side { &side_channels } else { &[] },
                        outputs: &mut [&mut l[..n], &mut r[..n]],
                        frames: n,
                        sample_rate,
                    },
                );
                if let Some(ov) = mix_overrides.get(&id) {
                    if !ov.audible {
                        l[..n].fill(0.0);
                        r[..n].fill(0.0);
                    } else {
                        let pan = ov.pan.clamp(-1.0, 1.0);
                        let gl = ov.gain_scale * (1.0 - pan.max(0.0));
                        let gr = ov.gain_scale * (1.0 + pan.min(0.0));
                        for frame in 0..n {
                            l[frame] *= gl;
                            r[frame] *= gr;
                        }
                    }
                }
            }

            let meter_count = strip_nodes
                .len()
                .min(strip_peaks_l.len())
                .min(strip_peaks_r.len());
            for si in 0..meter_count {
                if let Some([bl, br]) = self.buffers.get(&strip_nodes[si]) {
                    let mut pl = strip_peaks_l[si];
                    let mut pr = strip_peaks_r[si];
                    for frame in 0..n {
                        pl = pl.max(bl[frame].abs());
                        pr = pr.max(br[frame].abs());
                    }
                    strip_peaks_l[si] = pl;
                    strip_peaks_r[si] = pr;
                }
            }

            if let Some(id) = self.master
                && let Some([ml, mr]) = self.buffers.get(&id)
            {
                for frame in 0..n {
                    let sl = ml[frame];
                    let sr = mr[frame];
                    out_l[offset + frame] = sl;
                    out_r[offset + frame] = sr;
                    master_peak_l = master_peak_l.max(sl.abs());
                    master_peak_r = master_peak_r.max(sr.abs());
                }
            }
        }
        (master_peak_l, master_peak_r)
    }
}

fn append(target: &mut StereoBuffer, source: &Block, n: usize) {
    target.0.extend_from_slice(&source[0][..n]);
    target.1.extend_from_slice(&source[1][..n]);
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use muz_rt::{AudioKernel, SnapshotBlob, SnapshotError};
    use muz_types::{
        BusBinding, DeviceCategory, DeviceInstanceSpec, DeviceSpec, Meter, RenderHorizon,
        ScoreTick, SectionSpine, TempoCurve, TickSpan, TrackBinding, VoiceMode,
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
        fn process(&mut self, _: TransportSlice, _: &[GestureEvent], audio: &mut AudioBlock<'_>) {
            for i in 0..audio.frames {
                audio.outputs[0][i] = self.1;
                audio.outputs[1][i] = self.1;
            }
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
        fn process(&mut self, _: TransportSlice, _: &[GestureEvent], audio: &mut AudioBlock<'_>) {
            for i in 0..audio.frames {
                audio.outputs[0][i] = audio.inputs[0][i];
                audio.outputs[1][i] = audio.inputs[1][i];
            }
        }
    }

    #[test]
    fn render_block_live_applies_mix_overrides_and_reports_peaks() {
        let spine = FormSpine {
            key: None,
            pickup_ticks: ScoreTick(0),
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
                mute: false,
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

        // Hard-pan right
        let mut ov = BTreeMap::new();
        ov.insert(NodeId(1), LiveMixOverride::from_db_delta(0.0, 1.0, true));
        let (ml, mr) = exec.render_block_live(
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
        );
        assert!(ml < 1e-6);
        assert!((mr - 0.5).abs() < 1e-5);
        assert!(peaks_l[0] < 1e-6);
        assert!((peaks_r[0] - 0.5).abs() < 1e-5);

        // Muted
        ov.insert(NodeId(1), LiveMixOverride::from_db_delta(0.0, 0.0, false));
        let (ml2, mr2) = exec.render_block_live(
            &spine,
            48_000,
            256,
            256,
            |_, _, _| {},
            &ov,
            &[NodeId(1)],
            &mut out_l,
            &mut out_r,
            &mut peaks_l,
            &mut peaks_r,
        );
        assert_eq!(ml2, 0.0);
        assert_eq!(mr2, 0.0);
    }
}
