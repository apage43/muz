use super::*;
use muz_perform::frame_to_transport_slice;
use muz_rt::AudioBlock;
use muz_types::{GestureEvent, TransportSlice};

const BLOCK: usize = 256;
pub type StereoBuffer = (Vec<f32>, Vec<f32>);
type Block = [[f32; BLOCK]; 2];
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
}

fn append(target: &mut StereoBuffer, source: &Block, n: usize) {
    target.0.extend_from_slice(&source[0][..n]);
    target.1.extend_from_slice(&source[1][..n]);
}
