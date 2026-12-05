//! Layer `G` (`muz-graph`): audio/modulation DAG topology, topological wave
//! scheduling, latency-compensation alignment, four-tier `RenderHorizon`
//! section/stem planning, and exact range renders restored from a bounded
//! on-disk [`CheckpointStore`].
//!
//! Latency model. Every node has an *arrival* latency (the largest latency
//! accumulated on any path into it) and an *output* latency (arrival plus its
//! own). Edges into a node are delayed so all inputs share the node's arrival.
//! Offline renders process the graph's total latency ahead of the requested
//! timeline range and delay every tapped output to that total, so the master,
//! track stems and node captures all start on the requested timeline frame
//! and sum in phase. Each node receives the transport and gesture events of
//! the timeline position its input audio belongs to.

use muz_types::{DeviceSpec, NodeId, RenderHorizon};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: NodeId,
    pub path: String,
    pub spec: DeviceSpec,
    pub horizon: RenderHorizon,
    pub latency_frames: u32,
}

mod audition;
pub use audition::AuditionCache;
mod checkpoint_store;
pub use checkpoint_store::*;
mod executor;
pub use executor::*;
use muz_rt::{AudioKernel, SnapshotError};
use muz_types::{AudioEdge, DeviceCategory, FormSpine, SessionTopology};
use std::collections::BTreeMap;

/// Which rendered output a [`GraphError::NonFiniteOutput`] was found on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphOutput {
    Master,
    Stem(String),
    Node(NodeId),
}

/// A kernel reported a latency different from the one the graph was compensated for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LatencyChange {
    pub node: NodeId,
    pub from_frames: u32,
    pub to_frames: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphError {
    CycleDetected,
    UnknownNode(NodeId),
    DuplicateNode(NodeId),
    UnknownSection,
    PreviewDisallowedForMaster,
    KernelSnapshot(SnapshotError),
    /// `node`'s kernel panicked while processing a block. Its state is no
    /// longer trustworthy, so the executor refuses all further processing.
    KernelPanicked {
        node: NodeId,
    },
    /// A DSP worker or offline stage thread stopped without handing its chain
    /// back. The executor refuses all further processing.
    WorkerLost,
    /// An offline render produced a NaN or infinite sample. `frame` is the
    /// timeline frame of the first one on `output`. `source` is a hint: the
    /// earliest node in processing order whose own output was non-finite in
    /// the block where the sample reached `output`. A value that passed
    /// through a latent device surfaces blocks later, so the hint can name a
    /// node downstream of the true origin on the same path.
    NonFiniteOutput {
        output: GraphOutput,
        frame: u64,
        channel: u8,
        source: Option<NodeId>,
    },
    /// A kernel's latency changed in the middle of a contiguous offline
    /// render. Compensation has already been recomputed; the audio rendered so
    /// far is misaligned with what would follow, so the render must restart.
    LatencyChanged(LatencyChange),
    /// An earlier offline render stopped part-way through the parallel
    /// pipeline, leaving chains at different positions. Call
    /// [`GraphExecutor::reset_all`] before rendering again.
    ResetRequired,
    /// A range render was asked for frames `start..end` with `start > end`.
    InvalidRange {
        start: u64,
        end: u64,
    },
    /// A range render's progress callback asked it to stop.
    Cancelled,
    /// [`GraphExecutor::set_block_frames`] was given a block size outside
    /// `1..=MAX_BLOCK_FRAMES`.
    InvalidBlockFrames {
        frames: usize,
    },
}
impl From<SnapshotError> for GraphError {
    fn from(error: SnapshotError) -> Self {
        Self::KernelSnapshot(error)
    }
}
#[derive(Clone, Debug)]
pub struct CompiledGraph {
    pub waves: Vec<Vec<NodeId>>,
    pub edge_compensation_frames: Vec<u64>,
    nodes: BTreeMap<NodeId, GraphNode>,
    edges: Vec<AudioEdge>,
    incoming: BTreeMap<NodeId, Vec<usize>>,
    input_digests: BTreeMap<NodeId, u64>,
    arrival_frames: BTreeMap<NodeId, u64>,
    total_latency_frames: u64,
    // Per-node digest of everything except upstream state, kept so the
    // propagated digests can be rebuilt when compensation changes.
    local_digests: BTreeMap<NodeId, [u8; 32]>,
    // Nodes whose horizon digest is derived from the propagated input digest.
    derived_horizons: std::collections::BTreeSet<NodeId>,
}
/// Frames and per-node horizons of one section. To render it, pass
/// `start_frame..end_frame` to [`GraphExecutor::render_exact`] (with the full
/// render's tail policy when `ends_form`), or to
/// [`GraphExecutor::render_preview`] for an approximate audition. The
/// per-node fields describe each horizon's requirement; the exact render
/// does not start at `render_from_frame`, which only bounds how far back a
/// cold start would have to begin for nodes with finite history.
#[derive(Debug, Default)]
pub struct SectionRenderPlan {
    pub start_frame: u64,
    /// Rounded like `start_frame`, except that the section ending the form
    /// ends on the full render's last frame (`ceil` of the form's length).
    pub end_frame: u64,
    /// Whether this section ends the form, so its render takes the tail.
    pub ends_form: bool,
    pub render_from_frame: u64,
    pub node_start_frames: BTreeMap<NodeId, u64>,
    pub checkpoints: BTreeMap<NodeId, (u64, u64)>,
    pub cached_stems: BTreeMap<NodeId, u64>,
    pub upstream_stems: BTreeMap<NodeId, Vec<(NodeId, u64)>>,
}

impl CompiledGraph {
    pub fn from_topology(topology: &SessionTopology) -> Result<Self, GraphError> {
        Self::from_topology_with_sources(topology, &BTreeMap::new())
    }
    pub fn from_topology_with_sources(
        topology: &SessionTopology,
        source_digests: &BTreeMap<NodeId, u64>,
    ) -> Result<Self, GraphError> {
        let nodes = topology.devices.iter().map(|d| GraphNode {
            id: d.node_id,
            path: d.path.clone(),
            spec: d.spec.clone(),
            latency_frames: 0,
            horizon: if d.spec.supports_exact_checkpoint {
                RenderHorizon::ExactCheckpoint {
                    prefix_digest: 0,
                    max_interval_frames: 48000,
                }
            } else if d.spec.category == DeviceCategory::ExternalPlugin {
                RenderHorizon::OpaqueCachedStem { input_digest: 0 }
            } else if d.spec.type_id == "fx.gain" {
                RenderHorizon::ExactFiniteHistory { frames: 0 }
            } else {
                RenderHorizon::ApproximateAudition {
                    pre_roll_frames: 48000,
                    noise_floor_db: -90.,
                }
            },
        });
        let graph = Self::compile(nodes, &topology.edges)?;
        Ok(graph.bind_inputs(topology, source_digests))
    }
    pub fn from_kernels(
        topology: &SessionTopology,
        kernels: &BTreeMap<NodeId, Box<dyn AudioKernel>>,
    ) -> Result<Self, GraphError> {
        Self::from_kernels_with_sources(topology, kernels, &BTreeMap::new())
    }
    fn from_kernels_with_sources(
        topology: &SessionTopology,
        kernels: &BTreeMap<NodeId, Box<dyn AudioKernel>>,
        sources: &BTreeMap<NodeId, u64>,
    ) -> Result<Self, GraphError> {
        let mut nodes = Vec::new();
        for d in &topology.devices {
            let k = kernels
                .get(&d.node_id)
                .ok_or(GraphError::UnknownNode(d.node_id))?;
            if k.node_id() != d.node_id {
                return Err(GraphError::UnknownNode(k.node_id()));
            }
            nodes.push(GraphNode {
                id: d.node_id,
                path: d.path.clone(),
                spec: d.spec.clone(),
                horizon: k.horizon(),
                latency_frames: k.latency_frames(),
            });
        }
        let graph = Self::compile(nodes, &topology.edges)?;
        if let Some(&id) = kernels.keys().find(|id| !graph.nodes.contains_key(id)) {
            return Err(GraphError::UnknownNode(id));
        }
        Ok(graph.bind_inputs(topology, sources))
    }
    pub fn compile(
        nodes: impl IntoIterator<Item = GraphNode>,
        edges: &[AudioEdge],
    ) -> Result<Self, GraphError> {
        let mut map = BTreeMap::new();
        for node in nodes {
            let id = node.id;
            if map.insert(id, node).is_some() {
                return Err(GraphError::DuplicateNode(id));
            }
        }
        let mut incoming: BTreeMap<_, Vec<usize>> = map.keys().map(|&id| (id, vec![])).collect();
        let mut outgoing = incoming.clone();
        for (i, e) in edges.iter().enumerate() {
            outgoing
                .get_mut(&e.from)
                .ok_or(GraphError::UnknownNode(e.from))?
                .push(i);
            incoming
                .get_mut(&e.to)
                .ok_or(GraphError::UnknownNode(e.to))?
                .push(i);
        }
        let mut pending: BTreeMap<_, _> = incoming.iter().map(|(&id, v)| (id, v.len())).collect();
        let mut wave: Vec<_> = pending
            .keys()
            .copied()
            .filter(|id| pending[id] == 0)
            .collect();
        let mut waves = vec![];
        let mut placed = 0;
        while !wave.is_empty() {
            let mut next = vec![];
            for &id in &wave {
                placed += 1;
                for &i in &outgoing[&id] {
                    let dest = edges[i].to;
                    let n = pending.get_mut(&dest).unwrap();
                    *n -= 1;
                    if *n == 0 {
                        next.push(dest);
                    }
                }
            }
            waves.push(wave);
            next.sort_unstable();
            wave = next;
        }
        if placed != map.len() {
            return Err(GraphError::CycleDetected);
        }
        let mut graph = Self {
            waves,
            edge_compensation_frames: vec![0; edges.len()],
            nodes: map,
            edges: edges.to_vec(),
            incoming,
            input_digests: BTreeMap::new(),
            arrival_frames: BTreeMap::new(),
            total_latency_frames: 0,
            local_digests: BTreeMap::new(),
            derived_horizons: Default::default(),
        };
        graph.compensate();
        Ok(graph)
    }
    /// Recomputes arrival latencies, edge compensation delays and the total
    /// from the nodes' current `latency_frames`.
    fn compensate(&mut self) {
        let mut finish = BTreeMap::new();
        self.total_latency_frames = 0;
        for &id in self.waves.iter().flatten() {
            let inputs = &self.incoming[&id];
            let arrival = inputs
                .iter()
                .map(|&i| finish[&self.edges[i].from])
                .max()
                .unwrap_or(0u64);
            for &i in inputs {
                self.edge_compensation_frames[i] = arrival - finish[&self.edges[i].from];
            }
            let done = arrival + u64::from(self.nodes[&id].latency_frames);
            self.arrival_frames.insert(id, arrival);
            finish.insert(id, done);
            self.total_latency_frames = self.total_latency_frames.max(done);
        }
    }
    /// Largest output latency of any node: how far an offline render runs
    /// ahead of the timeline range it returns.
    pub fn total_latency_frames(&self) -> u64 {
        self.total_latency_frames
    }
    /// Latency accumulated upstream of `id`. The audio at its input on
    /// processing step `p` belongs to timeline frame `p - arrival`.
    pub fn node_arrival_frames(&self, id: NodeId) -> Option<u64> {
        self.arrival_frames.get(&id).copied()
    }
    /// Arrival latency plus the node's own latency.
    pub fn node_output_latency_frames(&self, id: NodeId) -> Option<u64> {
        Some(self.arrival_frames.get(&id)? + u64::from(self.nodes.get(&id)?.latency_frames))
    }
    /// Replaces the latency of the listed nodes, then recomputes compensation
    /// and the propagated digests. Returns whether anything changed.
    pub fn set_node_latencies(
        &mut self,
        latencies: impl IntoIterator<Item = (NodeId, u32)>,
    ) -> bool {
        let mut changed = false;
        for (id, frames) in latencies {
            if let Some(node) = self.nodes.get_mut(&id)
                && node.latency_frames != frames
            {
                node.latency_frames = frames;
                changed = true;
            }
        }
        if changed {
            self.compensate();
            self.propagate_digests();
        }
        changed
    }
    fn bind_inputs(mut self, topology: &SessionTopology, sources: &BTreeMap<NodeId, u64>) -> Self {
        use sha2::{Digest, Sha256};
        let devices: BTreeMap<_, _> = topology.devices.iter().map(|d| (d.node_id, d)).collect();
        let transport = Sha256::digest(format!("{:?}", topology.spine).as_bytes());
        for &id in self.waves.iter().flatten() {
            let mut hash = Sha256::new();
            // v2: stems and node captures are timeline-aligned (latency trimmed).
            hash.update(b"muz-graph-v2");
            hash.update(transport);
            hash.update(format!("{:?}", devices[&id]).as_bytes());
            for automation in topology.automations.iter().filter(|a| a.target_node == id) {
                hash.update(format!("{automation:?}").as_bytes());
            }
            if let Some(seed) = sources.get(&id) {
                hash.update(seed.to_le_bytes());
            }
            self.local_digests.insert(id, hash.finalize().into());
            if matches!(
                self.nodes[&id].horizon,
                RenderHorizon::OpaqueCachedStem { input_digest: 0 }
                    | RenderHorizon::ExactCheckpoint {
                        prefix_digest: 0,
                        ..
                    }
            ) {
                self.derived_horizons.insert(id);
            }
        }
        self.propagate_digests();
        self
    }
    fn propagate_digests(&mut self) {
        use sha2::{Digest, Sha256};
        for &id in self.waves.iter().flatten() {
            let (Some(local), Some(node)) = (self.local_digests.get(&id), self.nodes.get_mut(&id))
            else {
                continue;
            };
            let mut hash = Sha256::new();
            hash.update(local);
            for &i in &self.incoming[&id] {
                let edge = &self.edges[i];
                hash.update(edge.from.0.to_le_bytes());
                hash.update(self.input_digests[&edge.from].to_le_bytes());
                hash.update(edge.gain_db.to_bits().to_le_bytes());
                hash.update([edge.is_sidechain as u8]);
                hash.update(self.edge_compensation_frames[i].to_le_bytes());
            }
            // A derived horizon digest is hashed as zero so a recomputation
            // reproduces the digest of a freshly compiled graph.
            let derived = self.derived_horizons.contains(&id);
            let bind = |node: &mut GraphNode, value: u64| match &mut node.horizon {
                RenderHorizon::OpaqueCachedStem { input_digest } if derived => {
                    *input_digest = value
                }
                RenderHorizon::ExactCheckpoint { prefix_digest, .. } if derived => {
                    *prefix_digest = value
                }
                _ => {}
            };
            bind(node, 0);
            hash.update(format!("{:?}", node.horizon).as_bytes());
            let digest = u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap());
            bind(node, digest);
            self.input_digests.insert(id, digest);
        }
    }
    /// Returns the propagated content digest for `id`, including upstream topology,
    /// device configuration, automations, and caller-supplied source digests.
    pub fn node_input_digest(&self, id: NodeId) -> Option<u64> {
        self.input_digests.get(&id).copied()
    }

    /// Returns `(node_id, input_digest)` for all `OpaqueCachedStem` nodes in topological order.
    pub fn opaque_stem_nodes(&self) -> Vec<(NodeId, u64)> {
        self.waves
            .iter()
            .flatten()
            .filter_map(|&id| match self.nodes.get(&id)?.horizon {
                RenderHorizon::OpaqueCachedStem { input_digest } => {
                    let digest = if input_digest != 0 {
                        input_digest
                    } else {
                        self.input_digests.get(&id).copied().unwrap_or(0)
                    };
                    Some((id, digest))
                }
                _ => None,
            })
            .collect()
    }

    pub fn plan_section_render(
        &self,
        spine: &FormSpine,
        section_id: &str,
        sample_rate: u32,
        allow_preview: bool,
    ) -> Result<SectionRenderPlan, GraphError> {
        let section = spine
            .sections
            .iter()
            .find(|s| s.id == section_id)
            .ok_or(GraphError::UnknownSection)?;
        let seconds = |tick| spine.ticks_to_seconds(tick).0 * sample_rate as f64;
        let frame = |tick| seconds(tick).round() as u64;
        let start_frame = frame(section.span.start);
        let form_end = spine.sections.iter().map(|s| s.span.end).max();
        let ends_form = form_end.is_none_or(|end| section.span.end >= end);
        let mut plan = SectionRenderPlan {
            start_frame,
            end_frame: if ends_form {
                seconds(section.span.end).ceil() as u64
            } else {
                frame(section.span.end)
            },
            ends_form,
            render_from_frame: start_frame,
            ..Default::default()
        };
        let mut needed = BTreeMap::new();
        for wave in self.waves.iter().rev() {
            for &id in wave {
                let until = *needed.get(&id).unwrap_or(&start_frame);
                let from = match self.nodes[&id].horizon {
                    RenderHorizon::ExactFiniteHistory { frames } => until.saturating_sub(frames),
                    RenderHorizon::ExactCheckpoint {
                        prefix_digest,
                        max_interval_frames,
                    } => {
                        let boundary = until - until % max_interval_frames.max(1);
                        plan.checkpoints.insert(id, (boundary, prefix_digest));
                        boundary
                    }
                    RenderHorizon::OpaqueCachedStem { input_digest } => {
                        plan.cached_stems.insert(id, input_digest);
                        until
                    }
                    RenderHorizon::ApproximateAudition {
                        pre_roll_frames, ..
                    } if allow_preview => until.saturating_sub(pre_roll_frames),
                    RenderHorizon::ApproximateAudition { .. } => {
                        return Err(GraphError::PreviewDisallowedForMaster);
                    }
                };
                plan.node_start_frames.insert(id, from);
                plan.render_from_frame = plan.render_from_frame.min(from);
                for &i in &self.incoming[&id] {
                    let input = from.saturating_sub(self.edge_compensation_frames[i]);
                    needed
                        .entry(self.edges[i].from)
                        .and_modify(|x: &mut u64| *x = (*x).min(input))
                        .or_insert(input);
                }
            }
        }
        for &id in self.waves.iter().flatten() {
            let mut dependencies = BTreeMap::new();
            for &i in &self.incoming[&id] {
                dependencies.extend(plan.upstream_stems[&self.edges[i].from].iter().copied());
            }
            if let Some(&digest) = plan.cached_stems.get(&id) {
                dependencies.insert(id, digest);
            }
            plan.upstream_stems
                .insert(id, dependencies.into_iter().collect());
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests;
