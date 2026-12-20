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
pub mod identity;

/// Whether a native (non-opaque) device `type_id` is expensive enough that its
/// full-piece stereo output should be memoized in the on-disk stem cache across
/// downstream mix edits.
pub fn is_cacheable_native_stem_type(type_id: &str) -> bool {
    matches!(type_id, "synth.string_instrument" | "synth.woodwind")
}

/// Classification of a node whose full-piece stereo output may be memoized in
/// the on-disk stem cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StemCacheKind {
    /// External plugin (`RenderHorizon::OpaqueCachedStem`): cannot be
    /// checkpointed, so partial renders pre-render the full piece on miss.
    Opaque,
    /// Expensive native instrument (for example `synth.string_instrument`):
    /// replayed from cache on hit in both full and partial renders, populated
    /// during full renders (or when an opaque plugin already forces a full
    /// pass), and falls back to exact checkpoints or preview pre-roll on
    /// partial miss.
    Native,
}

/// A graph node eligible for on-disk stem caching, paired with its propagated
/// content digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheableStemNode {
    pub node_id: NodeId,
    pub input_digest: u64,
    pub kind: StemCacheKind,
}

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
    /// A range render's capture sink refused the audio of `output` (it keeps
    /// the reason, a write that failed for example).
    CaptureFailed {
        output: GraphOutput,
    },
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
/// The frames of one section. To render it, pass `start_frame..end_frame` to
/// [`GraphExecutor::render_exact`] (with the full render's tail policy when
/// `ends_form`), or to [`GraphExecutor::render_preview`] for an approximate
/// audition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SectionRenderPlan {
    /// The section's start, rounded to the nearest frame.
    pub start_frame: u64,
    /// Rounded like `start_frame`, except that the section ending the form
    /// ends on the full render's last frame ([`form_end_frame`]).
    pub end_frame: u64,
    /// Whether this section ends the form, so its render takes the tail.
    pub ends_form: bool,
}

/// The first frame at or after `seconds`. A product that lands within a
/// millionth of a frame of a whole frame is that frame: summing section
/// lengths in floating point must not push an exact end one frame late.
pub fn ceil_frame(seconds: f64, sample_rate: u32) -> u64 {
    let frames = seconds * f64::from(sample_rate);
    let nearest = frames.round();
    if (frames - nearest).abs() < 1e-6 {
        nearest as u64
    } else {
        frames.ceil() as u64
    }
}

/// First frame after the form: the end of its last section, rounded up with
/// [`ceil_frame`]. A full render's form ends here, and so does the render of
/// the section that ends the form.
pub fn form_end_frame(spine: &FormSpine, sample_rate: u32) -> u64 {
    let end = spine
        .sections
        .iter()
        .map(|s| s.span.end)
        .max()
        .unwrap_or(muz_types::ScoreTick::ZERO);
    ceil_frame(spine.ticks_to_seconds(end).0, sample_rate)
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
            } else if d.is_external_plugin() {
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
    fn from_kernels(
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
    fn bind_inputs(self, topology: &SessionTopology, sources: &BTreeMap<NodeId, u64>) -> Self {
        self.bind_build(
            topology,
            sources,
            identity::AUDIO_BUILD_ID,
            identity::DSP_ID,
        )
    }
    fn bind_build(
        mut self,
        topology: &SessionTopology,
        sources: &BTreeMap<NodeId, u64>,
        build: &str,
        dsp: &str,
    ) -> Self {
        let devices: BTreeMap<_, _> = topology
            .devices
            .iter()
            .map(|dev| (dev.node_id, dev))
            .collect();
        let transport = identity::audio_digest("transport", &topology.spine);
        for &id in self.waves.iter().flatten() {
            let dev = devices[&id];
            // Runtime node numbers can change when an unrelated strip is
            // inserted. Use the path and the ordered automation on that path.
            let lanes: Vec<_> = topology
                .automations
                .iter()
                .filter(|a| a.target_node == id)
                .map(|a| {
                    (
                        &a.node_path,
                        a.param,
                        a.span,
                        a.from_value.to_bits(),
                        a.to_value.to_bits(),
                        a.smooth,
                        a.waypoints
                            .iter()
                            .map(|(at, v, ramp)| (*at, v.to_bits(), *ramp))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            let params: Vec<_> = dev
                .param_values
                .iter()
                .map(|(k, v)| (*k, v.to_bits()))
                .collect();
            let digest = identity::audio_digest(
                "node-v4",
                &(
                    build,
                    dsp,
                    transport,
                    &dev.path,
                    &dev.spec,
                    params,
                    &dev.voice_mode,
                    &dev.patch,
                    &dev.asset_path,
                    &dev.plugin_bundle_id,
                    &dev.extra,
                    lanes,
                    sources.get(&id),
                ),
            );
            self.local_digests.insert(id, digest);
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
            let Some(local) = self.local_digests.get(&id) else {
                continue;
            };
            let mut hash = Sha256::new();
            hash.update(b"mz-routes-v2");
            hash.update(local);
            hash.update((self.incoming[&id].len() as u64).to_le_bytes());
            for &i in &self.incoming[&id] {
                let edge = &self.edges[i];
                if let Some(upstream) = self.nodes.get(&edge.from) {
                    hash.update((upstream.path.len() as u64).to_le_bytes());
                    hash.update(upstream.path.as_bytes());
                }
                hash.update(self.input_digests[&edge.from].to_le_bytes());
                hash.update(edge.gain_db.to_bits().to_le_bytes());
                hash.update([edge.is_sidechain as u8]);
                hash.update(self.edge_compensation_frames[i].to_le_bytes());
            }
            let Some(node) = self.nodes.get_mut(&id) else {
                continue;
            };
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
            hash.update(node.latency_frames.to_le_bytes());
            hash.update(identity::audio_digest("horizon", &node.horizon));
            let digest = u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap());
            bind(node, digest);
            self.input_digests.insert(id, digest);
        }
    }
    /// Returns the graph node metadata for `id`, if present.
    pub fn node(&self, id: NodeId) -> Option<&GraphNode> {
        self.nodes.get(&id)
    }

    /// Returns the propagated content digest for `id`, including upstream topology,
    /// device configuration, automations, and caller-supplied source digests.
    pub fn node_input_digest(&self, id: NodeId) -> Option<u64> {
        self.input_digests.get(&id).copied()
    }

    /// Returns `(node_id, input_digest)` for all `OpaqueCachedStem` nodes in topological order.
    pub fn opaque_stem_nodes(&self) -> Vec<(NodeId, u64)> {
        self.cacheable_stem_nodes_matching(|_| false)
            .into_iter()
            .filter(|entry| entry.kind == StemCacheKind::Opaque)
            .map(|entry| (entry.node_id, entry.input_digest))
            .collect()
    }

    /// Returns all nodes eligible for on-disk stem caching in topological order:
    /// every `OpaqueCachedStem` plugin plus expensive native instruments selected
    /// by [`is_cacheable_native_stem_type`].
    pub fn cacheable_stem_nodes(&self) -> Vec<CacheableStemNode> {
        self.cacheable_stem_nodes_matching(|node| is_cacheable_native_stem_type(&node.spec.type_id))
    }

    /// Returns all `OpaqueCachedStem` nodes and any non-opaque nodes matching
    /// `is_cacheable_native`, in topological order.
    pub fn cacheable_stem_nodes_matching(
        &self,
        is_cacheable_native: impl Fn(&GraphNode) -> bool,
    ) -> Vec<CacheableStemNode> {
        self.waves
            .iter()
            .flatten()
            .filter_map(|&id| {
                let node = self.nodes.get(&id)?;
                match node.horizon {
                    RenderHorizon::OpaqueCachedStem { input_digest } => {
                        // A nonzero host fingerprint describes that plugin,
                        // never the native graph feeding its input.
                        let digest = self.input_digests.get(&id).copied().unwrap_or(input_digest);
                        Some(CacheableStemNode {
                            node_id: id,
                            input_digest: digest,
                            kind: StemCacheKind::Opaque,
                        })
                    }
                    _ if is_cacheable_native(node) => Some(CacheableStemNode {
                        node_id: id,
                        input_digest: self.input_digests.get(&id).copied().unwrap_or(0),
                        kind: StemCacheKind::Native,
                    }),
                    _ => None,
                }
            })
            .collect()
    }
}

/// The frames of section `section_id` of `spine`.
pub fn plan_section_render(
    spine: &FormSpine,
    section_id: &str,
    sample_rate: u32,
) -> Result<SectionRenderPlan, GraphError> {
    let section = spine
        .sections
        .iter()
        .find(|s| s.id == section_id)
        .ok_or(GraphError::UnknownSection)?;
    let frame = |tick| (spine.ticks_to_seconds(tick).0 * f64::from(sample_rate)).round() as u64;
    let form_end = spine.sections.iter().map(|s| s.span.end).max();
    let ends_form = form_end.is_none_or(|end| section.span.end >= end);
    Ok(SectionRenderPlan {
        start_frame: frame(section.span.start),
        end_frame: if ends_form {
            form_end_frame(spine, sample_rate)
        } else {
            frame(section.span.end)
        },
        ends_form,
    })
}

#[cfg(test)]
mod tests;
