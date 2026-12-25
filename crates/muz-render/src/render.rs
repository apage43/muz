//! Render requests: the full piece, an exact section, or a section preview.

use crate::capture::{Capture, CaptureSink, MemoryCaptures};
use crate::coverage::SwitchedKeys;
use crate::error::render_failure;
use crate::topology::{capture_nodes, keep_mix, keep_upstream};
use crate::{
    KeyswitchMiss, PreparedRender, RenderError, RenderWarning, bus_output_node,
    ensure_renderable_topology, piece_tail_policy, resolve_section, song_end_frame,
    total_piece_frames,
};
use muz_graph::{
    CacheableStemNode, CheckpointStore, GraphError, GraphOutput, RangeRender, RangeRequest,
    RangeStart, StemCacheKind, StereoBuffer, TailPolicy,
};
use muz_plugins::stem_cache::DEFAULT_STEM_CACHE_BYTES;
use muz_plugins::{StemCache, StemKey};
use muz_proto::CacheDecision;
use muz_score::CompiledWorkspace;
use muz_types::{AudioEdge, NodeId, SessionTopology};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

// A miss requires an uncompressed stereo buffer until a complete stem
// can enter the disk cache. Admit only whole buffers. Prefer opaque nodes
// so exact section renders can still checkpoint the rest of the graph.
const MISS_CAPTURE_BYTES: usize = 256 * 1024 * 1024;
type StemMiss = (NodeId, StemKey, StemCacheKind);

fn admit_misses(missed: &mut Vec<StemMiss>, mut available: usize) {
    missed.sort_by_key(|(_, _, kind)| *kind == StemCacheKind::Native);
    missed.retain(|(_, key, _)| {
        let Some(bytes) = key.frames.checked_mul(size_of::<[f32; 2]>()) else {
            return false;
        };
        let Some(left) = available.checked_sub(bytes) else {
            return false;
        };
        available = left;
        true
    });
}

fn miss_buffers(missed: &[StemMiss]) -> BTreeMap<NodeId, StereoBuffer> {
    missed
        .iter()
        .map(|(id, key, _)| {
            (
                *id,
                (
                    Vec::with_capacity(key.frames),
                    Vec::with_capacity(key.frames),
                ),
            )
        })
        .collect()
}

/// How far before a previewed section rendering starts, in seconds.
pub const PREVIEW_PRE_ROLL_SECONDS: f64 = 1.0;
/// Renders restarted for latency changes before giving up.
const MAX_ATTEMPTS: u32 = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderScope {
    /// The whole form and the piece's tail.
    Full,
    /// One section: `id` is an exact section id (`chorus#2`) or a name that
    /// occurs once (`bridge`). The section that ends the form takes the
    /// piece's tail.
    Section { id: String, mode: SectionMode },
    /// Timeline frames `frames` (an audition span), without a tail.
    Span {
        frames: Range<u64>,
        mode: SectionMode,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionMode {
    /// Sample-identical to the same frames of the full render: state comes
    /// from a checkpoint or from rendering the prefix.
    Exact,
    /// Approximate audition: a cold start [`PREVIEW_PRE_ROLL_SECONDS`]
    /// before the section. Notes sounding there are struck again and
    /// anything ringing from earlier is missing.
    Preview,
}

/// Which tracks or buses to return.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Selection {
    #[default]
    None,
    All,
    /// These ids; an id the piece does not declare is an error.
    Only(BTreeSet<String>),
}

/// Which part of the piece a render prepares and plays.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RenderOnly {
    #[default]
    Everything,
    /// The mix of these tracks alone, through the buses and sends they use.
    /// Tracks that key a sidechain on that path play into it unheard.
    Tracks(BTreeSet<String>),
    /// What the requested stems and buses need, so those captures are the
    /// ones the whole piece gives. The master is not meaningful.
    Captures,
}

/// Where exact section renders keep their checkpoints.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Checkpoints {
    /// `$XDG_CACHE_HOME/mz/checkpoints` with the default budget.
    #[default]
    Default,
    Dir(PathBuf),
    /// Always render the prefix from the start.
    Off,
}

/// Where external plugins' rendered stems are cached between renders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StemCaching {
    /// `$XDG_CACHE_HOME/mz/stems` with the default budget.
    #[default]
    Default,
    Dir(PathBuf),
    /// Every plugin renders live; nothing is read or written.
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderRequest {
    /// Record a portable manifest and the hash of the rendered PCM.
    pub receipt: bool,
    pub overrides: BTreeMap<String, String>,
    pub scope: RenderScope,
    /// Applied by [`Self::narrow`], before the render is prepared.
    pub only: RenderOnly,
    /// Track stems to return, keyed by track id.
    pub stems: Selection,
    /// Bus outputs to return, keyed by bus id.
    pub buses: Selection,
    /// Outputs of these nodes to return.
    pub nodes: Vec<NodeId>,
    pub checkpoints: Checkpoints,
    /// Re-render external plugins instead of reading their cached stems.
    pub fresh_stem_cache: bool,
    pub stem_cache: StemCaching,
}

impl RenderRequest {
    pub fn full() -> Self {
        Self {
            receipt: false,
            overrides: BTreeMap::new(),
            scope: RenderScope::Full,
            only: RenderOnly::Everything,
            stems: Selection::None,
            buses: Selection::None,
            nodes: Vec::new(),
            checkpoints: Checkpoints::Default,
            fresh_stem_cache: false,
            stem_cache: StemCaching::Default,
        }
    }
    pub fn section(id: impl Into<String>, mode: SectionMode) -> Self {
        Self {
            scope: RenderScope::Section {
                id: id.into(),
                mode,
            },
            ..Self::full()
        }
    }
    pub fn only(mut self, only: RenderOnly) -> Self {
        self.only = only;
        self
    }
    /// The topology to prepare this request with: the renderable one, reduced
    /// to what [`Self::only`] keeps. Parts that nothing kept plays leave `ws`
    /// too, so nobody performs them.
    pub fn narrow(&self, ws: &mut CompiledWorkspace) -> Result<SessionTopology, RenderError> {
        let mut topo = ensure_renderable_topology(ws);
        let track_ids = || topo.tracks.iter().map(|t| t.track_id.clone()).collect();
        match &self.only {
            RenderOnly::Everything => return Ok(topo),
            RenderOnly::Tracks(ids) => {
                select(&Selection::Only(ids.clone()), "track", track_ids())?;
                keep_mix(&mut topo, ids);
            }
            RenderOnly::Captures => {
                let tracks = select(&self.stems, "track", track_ids())?;
                let bus_ids = topo.buses.iter().map(|b| b.bus_id.clone()).collect();
                let buses = select(&self.buses, "bus", bus_ids)?;
                let mut needed = capture_nodes(&topo, &tracks, &buses);
                needed.extend(&self.nodes);
                keep_upstream(&mut topo, needed);
            }
        }
        ws.parts.retain(|id, _| {
            topo.tracks
                .iter()
                .any(|t| t.part_id.as_deref() == Some(id.as_str()))
        });
        Ok(topo)
    }
    pub fn stems(mut self, stems: Selection) -> Self {
        self.stems = stems;
        self
    }
    pub fn buses(mut self, buses: Selection) -> Self {
        self.buses = buses;
        self
    }
    pub fn nodes(mut self, nodes: Vec<NodeId>) -> Self {
        self.nodes = nodes;
        self
    }
    pub fn checkpoints(mut self, checkpoints: Checkpoints) -> Self {
        self.checkpoints = checkpoints;
        self
    }
    pub fn fresh_stem_cache(mut self, fresh: bool) -> Self {
        self.fresh_stem_cache = fresh;
        self
    }
    pub fn stem_cache(mut self, stem_cache: StemCaching) -> Self {
        self.stem_cache = stem_cache;
        self
    }
}

/// How far a render has come, for a progress display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderProgress {
    /// True while preparing missing opaque stems for a partial render.
    pub prepass: bool,
    /// Timeline frame reached (prefix renders included).
    pub frame: u64,
    /// Timeline frame where the render ends at the latest (range end plus
    /// the longest tail).
    pub last_frame: u64,
}

impl RenderProgress {
    /// Completed share in `0.0..=1.0`.
    pub fn fraction(&self) -> f64 {
        if self.last_frame == 0 {
            1.0
        } else {
            (self.frame as f64 / self.last_frame as f64).clamp(0.0, 1.0)
        }
    }
}

/// Whether a render is a slice of the full render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exactness {
    /// Sample-identical to the same frames of the full render. State was
    /// restored from the checkpoint at `from_checkpoint`, or rendered from
    /// the start when `None`.
    Exact { from_checkpoint: Option<u64> },
    /// Approximate: rendering started cold at `from_frame`; notes sounding
    /// there were struck again and earlier tails are missing.
    Preview { from_frame: u64 },
}

#[derive(Debug)]
pub struct RenderOutput {
    pub receipt: Option<Box<muz_proto::RecordingReceipt>>,
    /// The resolved section id, for a section render.
    pub section: Option<String>,
    pub master: StereoBuffer,
    /// The requested captures, from [`PreparedRender::render`]; empty from
    /// [`PreparedRender::render_streamed`], whose sink received them.
    pub stems: BTreeMap<String, StereoBuffer>,
    pub buses: BTreeMap<String, StereoBuffer>,
    pub nodes: BTreeMap<NodeId, StereoBuffer>,
    /// Timeline frame of the first output frame.
    pub start_frame: u64,
    /// Timeline frame where the range ends and the tail (if any) begins.
    pub end_frame: u64,
    pub tail_frames: u64,
    pub exactness: Exactness,
    pub checkpoints_written: usize,
    /// Problems that did not change the audio (prepare warnings excluded;
    /// see [`PreparedRender::warnings`]).
    pub warnings: Vec<RenderWarning>,
    /// The events each hosted plugin lost, anywhere in the piece: the ones
    /// [`RenderWarning::PluginEventsDropped`] counts. [`downstream`] tells what
    /// they are heard in.
    pub lost_events: BTreeMap<NodeId, u64>,
}

/// `nodes` and every node their sound reaches over `edges`, sidechains included.
pub fn downstream<'a>(
    edges: impl IntoIterator<Item = &'a AudioEdge> + Clone,
    nodes: impl IntoIterator<Item = NodeId>,
) -> BTreeSet<NodeId> {
    let mut reached: BTreeSet<NodeId> = nodes.into_iter().collect();
    let mut open: Vec<NodeId> = reached.iter().copied().collect();
    while let Some(from) = open.pop() {
        for edge in edges.clone().into_iter().filter(|edge| edge.from == from) {
            if reached.insert(edge.to) {
                open.push(edge.to);
            }
        }
    }
    reached
}

fn select(
    selection: &Selection,
    kind: &'static str,
    available: Vec<String>,
) -> Result<Vec<String>, RenderError> {
    match selection {
        Selection::None => Ok(Vec::new()),
        Selection::All => Ok(available),
        Selection::Only(ids) => {
            for id in ids {
                if !available.contains(id) {
                    return Err(RenderError::UnknownCapture {
                        kind,
                        name: id.clone(),
                        available,
                    });
                }
            }
            Ok(ids.iter().cloned().collect())
        }
    }
}

impl PreparedRender {
    pub(crate) fn checkpoint_warning(&self, issue: muz_graph::CheckpointIssue) -> RenderWarning {
        use muz_graph::CheckpointIssueKind;
        let node = match &issue.kind {
            CheckpointIssueKind::NotCheckpointable { node }
            | CheckpointIssueKind::Snapshot { node, .. } => *node,
            _ => {
                return RenderWarning::Checkpoint {
                    issue,
                    owner: None,
                    source: None,
                };
            }
        };
        let owner =
            self.topology
                .devices
                .iter()
                .find(|dev| dev.node_id == node)
                .map(|dev| {
                    let route = if let Some(track) = self.topology.tracks.iter().find(|tr| {
                        tr.instrument_node == Some(node) || tr.insert_nodes.contains(&node)
                    }) {
                        format!(
                            "track `{}` into bus `{}`, ",
                            track.track_id, track.output_bus
                        )
                    } else if let Some(bus) = self
                        .topology
                        .buses
                        .iter()
                        .find(|bus| bus.node_id == node || bus.insert_nodes.contains(&node))
                    {
                        format!("bus `{}`, ", bus.bus_id)
                    } else {
                        String::new()
                    };
                    format!("{route}device `{}` ({})", dev.path, dev.spec.type_id)
                });
        let source = self
            .device_origins
            .get(&node)
            .map(|o| (o.file.to_string_lossy().into_owned(), o.constructor));
        RenderWarning::Checkpoint {
            issue,
            owner,
            source,
        }
    }

    /// Renders `request`. The executor is reset first, so one prepared
    /// render can serve several requests.
    pub fn render(&mut self, request: &RenderRequest) -> Result<RenderOutput, RenderError> {
        self.render_monitored(request, &|_| true)
    }

    /// [`Self::render`], reporting progress to `monitor` as it goes; a
    /// `false` from `monitor` stops the render with
    /// [`RenderError::Cancelled`]. The captures are collected in memory.
    pub fn render_monitored(
        &mut self,
        request: &RenderRequest,
        monitor: &dyn Fn(RenderProgress) -> bool,
    ) -> Result<RenderOutput, RenderError> {
        let mut memory = MemoryCaptures::default();
        let mut output = self.render_streamed(request, &mut memory, monitor)?;
        output.stems = memory.stems;
        output.buses = memory.buses;
        output.nodes = memory.nodes;
        Ok(output)
    }

    /// [`Self::render_monitored`], handing the requested stems, buses and
    /// nodes to `sink` while they render instead of collecting them: the
    /// returned output's capture maps are empty. A sink that opts into
    /// streaming the master also leaves the returned master empty.
    pub fn render_streamed(
        &mut self,
        request: &RenderRequest,
        sink: &mut dyn CaptureSink,
        monitor: &dyn Fn(RenderProgress) -> bool,
    ) -> Result<RenderOutput, RenderError> {
        let rate = self.sample_rate;
        let mut warnings = Vec::new();
        for (_, notes) in &self.unanswered {
            notes.clear();
        }
        let tracks = select(
            &request.stems,
            "track",
            self.topology
                .tracks
                .iter()
                .map(|t| t.track_id.clone())
                .collect(),
        )?;
        let bus_ids = select(
            &request.buses,
            "bus",
            self.topology
                .buses
                .iter()
                .map(|b| b.bus_id.clone())
                .collect(),
        )?;
        let bus_nodes: Vec<(String, NodeId)> = bus_ids
            .into_iter()
            .filter_map(|id| {
                let bus = self.topology.buses.iter().find(|b| b.bus_id == id)?;
                Some((id, bus_output_node(bus)))
            })
            .collect();

        let (section, range, tail, mode) = match &request.scope {
            RenderScope::Full => (
                None,
                0..song_end_frame(&self.topology, rate),
                self.full_tail(),
                SectionMode::Exact,
            ),
            RenderScope::Section { id, mode } => {
                let id = resolve_section(&self.topology.spine, id)?.to_owned();
                let plan = muz_graph::plan_section_render(&self.topology.spine, &id, rate)
                    .map_err(RenderError::Render)?;
                let tail = if plan.ends_form {
                    self.full_tail()
                } else {
                    TailPolicy::None
                };
                (Some(id), plan.start_frame..plan.end_frame, tail, *mode)
            }
            RenderScope::Span { frames, mode } => {
                if frames.start > frames.end {
                    return Err(RenderError::Render(GraphError::InvalidRange {
                        start: frames.start,
                        end: frames.end,
                    }));
                }
                (None, frames.clone(), TailPolicy::None, *mode)
            }
        };
        let partial = !matches!(request.scope, RenderScope::Full);
        let last_frame = range.end.saturating_add(match tail {
            TailPolicy::None => 0,
            TailPolicy::Fixed { frames } => frames,
            TailPolicy::UntilSilent { max_frames, .. } => max_frames,
        });

        // External plugins and expensive native instruments render once into the
        // stem cache; later renders replay the cached stem directly.
        let full_frames = total_piece_frames(&self.topology, rate);
        let mut decisions = BTreeMap::new();
        let (stem_cache, mut missed) = self.freeze_cached_stems(
            &request.stem_cache,
            request.fresh_stem_cache,
            full_frames,
            request.receipt.then_some(&mut decisions),
        );
        // Other misses execute normally, as with caching disabled. An
        // unfrozen opaque node forces exact replay from the beginning.
        admit_misses(&mut missed, MISS_CAPTURE_BYTES);
        // A preview starts cold: a plugin without a cached stem plays from
        // the pre-roll like everything else.
        let prepass = partial
            && mode == SectionMode::Exact
            && missed
                .iter()
                .any(|(_, _, kind)| *kind == StemCacheKind::Opaque);
        if request.receipt {
            for (node, _, _) in &missed {
                if let Some(decision) = decisions.get_mut(node) {
                    decision.action = if !partial {
                        "render"
                    } else if prepass {
                        "full_prepass"
                    } else {
                        "render_range"
                    }
                    .into();
                }
            }
        }
        // The most each plugin lost in a pass: this render's own covers no more
        // of the piece than a full one before it.
        let mut lost: BTreeMap<NodeId, u64> = BTreeMap::new();
        if partial {
            if prepass {
                let mut captured = miss_buffers(&missed);
                // Preserve the full render's block boundary at the form end.
                self.run(
                    0..song_end_frame(&self.topology, rate),
                    self.full_tail(),
                    SectionMode::Exact,
                    None,
                    None,
                    Some(&mut captured),
                    &|frame| {
                        monitor(RenderProgress {
                            prepass: true,
                            frame,
                            last_frame: full_frames,
                        })
                    },
                )?;
                lost = self.lost_events();
                let damaged = downstream(&self.topology.edges, lost.keys().copied());
                for (node, key, _) in std::mem::take(&mut missed) {
                    if let Some(mut stem) = captured.remove(&node) {
                        if let Some(cache) = &stem_cache {
                            store_stem(
                                cache,
                                &key,
                                decisions.get_mut(&node),
                                damaged.contains(&node),
                                &mut stem,
                                full_frames.saturating_add(self.executor.total_latency_frames()),
                            );
                        }
                        self.executor.set_cached_stem(node, Arc::new(stem));
                    }
                }
            } else {
                // What misses on a partial render otherwise runs normally (via
                // checkpoints or preview pre-roll) instead of forcing a full-piece
                // pre-render.
                missed.clear();
            }
        }

        let store = match (partial, mode, &request.checkpoints) {
            (true, SectionMode::Exact, Checkpoints::Default) => {
                match CheckpointStore::default_dir() {
                    Some(dir) => open_store(dir, &mut warnings),
                    None => {
                        warnings.push(RenderWarning::CheckpointStoreUnavailable {
                            dir: PathBuf::from("$XDG_CACHE_HOME/mz/checkpoints"),
                            kind: std::io::ErrorKind::NotFound,
                        });
                        None
                    }
                }
            }
            (true, SectionMode::Exact, Checkpoints::Dir(dir)) => {
                open_store(dir.clone(), &mut warnings)
            }
            _ => None,
        };
        let router = RefCell::new(Router {
            hash: (request.receipt && sink.streams_master()).then(Sha256::new),
            tracks: tracks.into_iter().collect(),
            buses: bus_nodes,
            requested: request.nodes.iter().copied().collect(),
            sink: Some(sink),
            error: None,
        });
        let mut stem_captures = miss_buffers(&missed);
        let rendered = self.run(
            range.clone(),
            tail,
            mode,
            store.as_ref(),
            Some(&router),
            (!stem_captures.is_empty()).then_some(&mut stem_captures),
            &|frame| {
                monitor(RenderProgress {
                    prepass: false,
                    frame,
                    last_frame,
                })
            },
        )?;
        for (node, count) in self.lost_events() {
            let most = lost.entry(node).or_default();
            *most = count.max(*most);
        }
        let damaged = downstream(&self.topology.edges, lost.keys().copied());
        for (node, key, _) in &missed {
            if let (Some(cache), Some(mut stem)) = (&stem_cache, stem_captures.remove(node)) {
                store_stem(
                    cache,
                    key,
                    decisions.get_mut(node),
                    damaged.contains(node),
                    &mut stem,
                    full_frames.saturating_add(self.executor.total_latency_frames()),
                );
            }
        }

        warnings.extend(
            rendered
                .issues
                .iter()
                .cloned()
                .map(|issue| self.checkpoint_warning(issue)),
        );
        warnings.extend(
            self.unanswered
                .iter()
                .filter(|(_, notes)| notes.count() > 0)
                .map(|(device, notes)| {
                    let keys = notes.keys();
                    let keyswitch = self
                        .switched
                        .get(device)
                        .and_then(|switched| keyswitch_miss(switched, &keys));
                    RenderWarning::UnansweredNotes {
                        device: device.clone(),
                        count: notes.count(),
                        keys,
                        keyswitch,
                    }
                }),
        );
        warnings.extend(
            lost.iter()
                .map(|(&node, &count)| RenderWarning::PluginEventsDropped {
                    device: self.node_path(node),
                    count,
                }),
        );
        let mut output = RenderOutput {
            receipt: None,
            section,
            master: rendered.master,
            stems: BTreeMap::new(),
            buses: BTreeMap::new(),
            nodes: BTreeMap::new(),
            start_frame: range.start,
            end_frame: range.end,
            tail_frames: rendered.tail_frames,
            exactness: match rendered.start {
                RangeStart::Checkpoint { frame } => Exactness::Exact {
                    from_checkpoint: Some(frame),
                },
                RangeStart::Beginning => Exactness::Exact {
                    from_checkpoint: None,
                },
                RangeStart::Preview { from_frame } => Exactness::Preview { from_frame },
            },
            checkpoints_written: rendered.checkpoints_written,
            warnings,
            lost_events: lost,
        };
        if request.receipt {
            let hash = router.into_inner().hash.unwrap_or_else(|| {
                let mut hash = Sha256::new();
                crate::receipt::hash_frames(&mut hash, &output.master.0, &output.master.1);
                hash
            });
            output.receipt = Some(Box::new(self.receipt(
                request,
                &output,
                decisions,
                format!("{:x}", hash.finalize()),
                rendered.requested_prefix,
            )));
        }
        Ok(output)
    }

    /// The events each hosted plugin lost in the latest attempt of
    /// [`Self::run`], for those that lost any.
    fn lost_events(&self) -> BTreeMap<NodeId, u64> {
        self.plugin_drops
            .iter()
            .map(|(node, dropped)| (*node, dropped.load(Ordering::Relaxed)))
            .filter(|&(_, count)| count > 0)
            .collect()
    }

    fn full_tail(&self) -> TailPolicy {
        let tail = piece_tail_policy(&self.topology, &self.schedule, self.sample_rate);
        // A piece shorter than one block still renders one block.
        let end = song_end_frame(&self.topology, self.sample_rate);
        match tail {
            TailPolicy::Fixed { frames } => TailPolicy::Fixed {
                frames: frames.max(256u64.saturating_sub(end)),
            },
            other => other,
        }
    }

    /// Freezes every external plugin or cacheable native instrument node whose
    /// stem is cached; returns the cache and the nodes still to render with
    /// their keys and cache kinds.
    fn freeze_cached_stems(
        &mut self,
        caching: &StemCaching,
        fresh: bool,
        full_frames: u64,
        mut decisions: Option<&mut BTreeMap<NodeId, CacheDecision>>,
    ) -> (Option<StemCache>, Vec<StemMiss>) {
        self.last_stem_cache_hits.clear();
        let cacheable = self.executor.graph().cacheable_stem_nodes();
        if cacheable.is_empty() {
            return (None, Vec::new());
        }
        // Clear any frozen stems from a previous render on this `PreparedRender`
        // so `--fresh` or `StemCaching::Off` always recomputes live.
        for entry in &cacheable {
            self.executor.clear_frozen_stem(entry.node_id);
        }
        let cache = match caching {
            StemCaching::Default => StemCache::open_default(DEFAULT_STEM_CACHE_BYTES).ok(),
            StemCaching::Dir(dir) => StemCache::new(dir.clone(), DEFAULT_STEM_CACHE_BYTES).ok(),
            StemCaching::Off if decisions.is_none() => return (None, Vec::new()),
            StemCaching::Off => None,
        };
        let mut missed = Vec::new();
        for CacheableStemNode {
            node_id,
            input_digest,
            kind,
        } in cacheable
        {
            let plugin_bundle_id = match kind {
                StemCacheKind::Opaque => self
                    .plugin_labels
                    .get(&node_id)
                    .cloned()
                    .unwrap_or_else(|| format!("node-{}", node_id.0)),
                StemCacheKind::Native => self
                    .native_stem_labels
                    .get(&node_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        let ty = self
                            .executor
                            .graph()
                            .node(node_id)
                            .map_or("native", |n| n.spec.type_id.as_str());
                        format!("native:{ty}:node-{}", node_id.0)
                    }),
            };
            let digest = muz_graph::identity::audio_digest(
                "stem-execution-v2",
                &(
                    input_digest,
                    self.executor.block_frames() as u64,
                    self.executor.total_latency_frames(),
                    self.sample_rate,
                ),
            );
            let key = StemKey {
                plugin_bundle_id,
                input_digest: u64::from_le_bytes(digest[..8].try_into().unwrap()),
                sample_rate: self.sample_rate,
                frames: full_frames.saturating_add(self.executor.total_latency_frames()) as usize,
            };
            let mut hit = false;
            let mut pcm_sha256 = None;
            let lookup = match &cache {
                _ if matches!(caching, StemCaching::Off) => "disabled",
                _ if fresh => "fresh",
                None => "store_unavailable",
                Some(cache) => {
                    let candidate = decisions.is_some() && cache.has_candidate(&key);
                    match cache.get(&key) {
                        Ok(Some(stem)) => {
                            pcm_sha256 = decisions.is_some().then(|| stem_sha256(&stem));
                            self.executor.set_cached_stem(node_id, Arc::new(stem));
                            self.last_stem_cache_hits.insert(node_id);
                            hit = true;
                            "hit"
                        }
                        Ok(None) if candidate => "invalid_entry",
                        Ok(None) => "no_matching_key",
                        Err(_) => "read_error",
                    }
                }
            };
            if let Some(log) = decisions.as_deref_mut() {
                log.insert(
                    node_id,
                    CacheDecision {
                        kind: if kind == StemCacheKind::Opaque {
                            "plugin_stem"
                        } else {
                            "native_stem"
                        }
                        .into(),
                        key: key.digest(),
                        pcm_sha256,
                        lookup: lookup.into(),
                        action: if hit {
                            "play"
                        } else if matches!(caching, StemCaching::Off) {
                            "render"
                        } else {
                            "render_without_write_budget"
                        }
                        .into(),
                    },
                );
            }
            if !hit && !matches!(caching, StemCaching::Off) {
                missed.push((node_id, key, kind));
            }
        }
        // A downstream hit shields earlier nodes from processing.
        missed.retain(|(id, _, _)| {
            let needed = self.executor.is_slot_needed(*id);
            if !needed
                && let Some(decision) = decisions.as_deref_mut().and_then(|log| log.get_mut(id))
            {
                decision.action = "covered_by_downstream_stem".into();
            }
            needed
        });
        (cache, missed)
    }

    /// Renders `range` and its tail, restarting the render when a device's
    /// latency changes or a hosted plugin asks to be restarted mid-render.
    /// Plugin requests are polled wherever the executor reports progress;
    /// one abandons the attempt there, the plugin is reactivated (or, when
    /// all it did was announce a new latency, left running and its latency
    /// read), the graph is recompensated and the render starts again.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        range: Range<u64>,
        tail: TailPolicy,
        mode: SectionMode,
        store: Option<&CheckpointStore>,
        router: Option<&RefCell<Router<'_>>>,
        mut stem_captures: Option<&mut BTreeMap<NodeId, StereoBuffer>>,
        monitor: &dyn Fn(u64) -> bool,
    ) -> Result<RangeRender, RenderError> {
        let rate = self.sample_rate;
        let pre_roll = (PREVIEW_PRE_ROLL_SECONDS * f64::from(rate)).round() as u64;
        let mut attempt = 0;
        loop {
            attempt += 1;
            // What an abandoned attempt or a cancelled render lost is not in this one.
            for (_, dropped) in &self.plugin_drops {
                dropped.store(0, Ordering::Relaxed);
            }
            let signals = &self.restart_signals;
            let health = &self.plugin_health;
            // A plugin whose isolated host failed stops the render at once.
            let progress = |frame: u64| {
                monitor(frame)
                    && !signals.values().any(|flag| flag.load(Ordering::Acquire))
                    && !health.iter().any(|(_, h)| h.failure().is_some())
            };
            let mut master = MasterView(router);
            let mut stems = router.map(StemView);
            let mut nodes = router.map(NodeView);
            let mut request = RangeRequest::new(range.clone())
                .tail(tail)
                .progress(&progress);
            // No router means a cache prepass. Its master is never consumed.
            if router.is_none_or(|r| r.borrow().sink.as_ref().is_some_and(|s| s.streams_master())) {
                request.master_sink = Some(&mut master);
            }
            if let Some(router) = router {
                router.borrow_mut().restart()?;
                let router = router.borrow();
                if router.tracks.is_empty() {
                    stems = None;
                }
                if router.nodes().is_empty() {
                    nodes = None;
                }
            }
            if let Some(captures) = stem_captures.as_deref_mut() {
                for (left, right) in captures.values_mut() {
                    left.clear();
                    right.clear();
                }
                request = request.stem_captures(captures);
            }
            if let Some(stems) = stems.as_mut() {
                request = request.stems(stems);
            }
            if let Some(nodes) = nodes.as_mut() {
                request = request.node_captures(nodes);
            }
            let result = match mode {
                SectionMode::Exact => {
                    self.executor
                        .render_exact(&self.schedule, rate, request, store)
                }
                SectionMode::Preview => {
                    self.executor
                        .render_preview(&self.schedule, rate, request, pre_roll)
                }
            };
            if let Some(error) = self.plugin_failure() {
                return Err(error);
            }
            // A failure of its own is reported as it is, not hidden behind a
            // restart that happens to fail too.
            let result = match result {
                Err(GraphError::CaptureFailed { output }) => {
                    let failed = router.and_then(|router| router.borrow_mut().error.take());
                    return Err(match failed {
                        Some((capture, error)) => RenderError::Capture {
                            capture: Some(capture),
                            error,
                        },
                        None => RenderError::Render(GraphError::CaptureFailed { output }),
                    });
                }
                Err(error)
                    if !matches!(error, GraphError::Cancelled | GraphError::LatencyChanged(_)) =>
                {
                    return Err(render_failure(error, |n| self.node_path(n)));
                }
                other => other,
            };
            let restarted = self.restart_pending_plugins()?;
            let changed = match result {
                Ok(render) if restarted.is_empty() => return Ok(render),
                Ok(_) => restarted[0],
                Err(GraphError::Cancelled) if !restarted.is_empty() => restarted[0],
                Err(GraphError::LatencyChanged(change)) => change.node,
                Err(error) => return Err(render_failure(error, |n| self.node_path(n))),
            };
            if attempt >= MAX_ATTEMPTS {
                return Err(RenderError::LatencyUnsettled {
                    node: self.node_path(changed),
                    attempts: attempt,
                });
            }
        }
    }
}

fn stem_sha256(stem: &StereoBuffer) -> String {
    let mut hash = Sha256::new();
    crate::receipt::hash_frames(&mut hash, &stem.0, &stem.1);
    format!("{:x}", hash.finalize())
}

/// Stores a stem, unless it is `damaged`: made from the sound of a plugin that
/// lost events. A later render would replay that without the warning.
fn store_stem(
    cache: &StemCache,
    key: &StemKey,
    decision: Option<&mut CacheDecision>,
    damaged: bool,
    stem: &mut StereoBuffer,
    frames: u64,
) {
    // A restart can change latency. Never truncate that capture to the
    // old key or store it under the original graph's execution identity.
    let result = if !damaged && frames as usize == key.frames {
        stem.0.resize(key.frames, 0.);
        stem.1.resize(key.frames, 0.);
        cache.put(key, stem)
    } else {
        Ok(false)
    };
    if let Some(decision) = decision {
        decision.pcm_sha256 = Some(stem_sha256(stem));
        decision.action.push_str(match result {
            Ok(true) => "_stored",
            Ok(false) => "_skipped",
            Err(_) => "_write_error",
        });
    }
}

/// Routes the executor's stems and node outputs while a render runs: the
/// selected stems, bus outputs and requested nodes to the caller's sink.
struct Router<'s> {
    hash: Option<Sha256>,
    /// Track stems to hand on.
    tracks: BTreeSet<String>,
    /// Bus ids and the nodes whose outputs they are.
    buses: Vec<(String, NodeId)>,
    /// Nodes whose outputs to hand on as [`Capture::Node`].
    requested: BTreeSet<NodeId>,
    sink: Option<&'s mut dyn CaptureSink>,
    /// The first capture the sink refused, and why.
    error: Option<(Capture, std::io::Error)>,
}

impl<'s> Router<'s> {
    fn nodes(&self) -> Vec<NodeId> {
        let mut nodes: BTreeSet<NodeId> = self.buses.iter().map(|(_, n)| *n).collect();
        nodes.extend(self.requested.iter().copied());
        nodes.into_iter().collect()
    }

    /// Starts every capture over, for a new attempt at the render.
    fn restart(&mut self) -> Result<(), RenderError> {
        self.error = None;
        if let Some(hash) = &mut self.hash {
            hash.reset();
        }
        match self.sink.as_deref_mut().map(|sink| sink.restart()) {
            Some(Err(error)) => Err(RenderError::Capture {
                capture: None,
                error,
            }),
            _ => Ok(()),
        }
    }

    fn send(&mut self, capture: Capture, left: &[f32], right: &[f32]) -> bool {
        if matches!(capture, Capture::Master)
            && let Some(hash) = &mut self.hash
        {
            crate::receipt::hash_frames(hash, left, right);
        }
        let Some(sink) = self.sink.as_deref_mut() else {
            return true;
        };
        match sink.append(&capture, left, right) {
            Ok(()) => true,
            Err(error) => {
                self.error = Some((capture, error));
                false
            }
        }
    }
}

struct MasterView<'r, 's>(Option<&'r RefCell<Router<'s>>>);
impl muz_graph::CaptureSink for MasterView<'_, '_> {
    fn append(&mut self, output: &GraphOutput, left: &[f32], right: &[f32]) -> bool {
        debug_assert_eq!(*output, GraphOutput::Master);
        self.0
            .is_none_or(|router| router.borrow_mut().send(Capture::Master, left, right))
    }
}

/// The router as the executor's stem sink.
struct StemView<'r, 's>(&'r RefCell<Router<'s>>);

impl muz_graph::CaptureSink for StemView<'_, '_> {
    fn append(&mut self, output: &GraphOutput, left: &[f32], right: &[f32]) -> bool {
        let mut router = self.0.borrow_mut();
        match output {
            GraphOutput::Stem(track) if router.tracks.contains(track) => {
                router.send(Capture::Stem(track.clone()), left, right)
            }
            _ => true,
        }
    }
}

/// The router as the executor's node capture sink.
struct NodeView<'r, 's>(&'r RefCell<Router<'s>>);

impl muz_graph::CaptureSink for NodeView<'_, '_> {
    fn nodes(&self) -> Vec<NodeId> {
        self.0.borrow().nodes()
    }
    fn append(&mut self, output: &GraphOutput, left: &[f32], right: &[f32]) -> bool {
        let GraphOutput::Node(node) = output else {
            return true;
        };
        let mut router = self.0.borrow_mut();
        let buses: Vec<String> = router
            .buses
            .iter()
            .filter(|(_, n)| n == node)
            .map(|(id, _)| id.clone())
            .collect();
        for bus in buses {
            if !router.send(Capture::Bus(bus), left, right) {
                return false;
            }
        }
        !router.requested.contains(node) || router.send(Capture::Node(*node), left, right)
    }
}

/// The unanswered `keys` that were struck after a keyswitch selecting no
/// articulation, with those keyswitches.
fn keyswitch_miss(switched: &SwitchedKeys, keys: &[u8]) -> Option<KeyswitchMiss> {
    let mapped: Vec<u8> = keys
        .iter()
        .copied()
        .filter(|key| switched.keys.contains_key(key))
        .collect();
    let switches: BTreeSet<u8> = mapped
        .iter()
        .flat_map(|key| switched.keys[key].iter().copied())
        .collect();
    (!mapped.is_empty()).then(|| KeyswitchMiss {
        switches: switches.into_iter().collect(),
        keys: mapped,
        articulations: switched.articulations.clone(),
    })
}

fn open_store(dir: PathBuf, warnings: &mut Vec<RenderWarning>) -> Option<CheckpointStore> {
    match CheckpointStore::open(&dir, CheckpointStore::DEFAULT_MAX_BYTES) {
        Ok(store) => Some(store),
        Err(error) => {
            warnings.push(RenderWarning::CheckpointStoreUnavailable {
                dir,
                kind: error.kind(),
            });
            None
        }
    }
}

#[cfg(test)]
mod miss_budget_tests {
    use super::*;
    #[test]
    fn cache_fill_budget_counts_both_channels_and_keeps_opaque_misses_first() {
        let miss = |id, frames, kind| {
            (
                NodeId(id),
                StemKey {
                    plugin_bundle_id: String::new(),
                    input_digest: 0,
                    sample_rate: 48000,
                    frames,
                },
                kind,
            )
        };
        let mut pending = vec![
            miss(1, 24, StemCacheKind::Native),
            miss(2, usize::MAX, StemCacheKind::Opaque),
            miss(3, 20, StemCacheKind::Opaque),
            miss(4, 4, StemCacheKind::Native),
        ];
        admit_misses(&mut pending, 192);
        let buffers = miss_buffers(&pending);
        assert_eq!(
            buffers.keys().copied().collect::<Vec<_>>(),
            [NodeId(3), NodeId(4)]
        );
        assert_eq!(
            buffers
                .values()
                .map(|(l, r)| (l.capacity() + r.capacity()) * 4)
                .sum::<usize>(),
            192
        );
        admit_misses(&mut pending, 31);
        assert!(pending.is_empty());
    }
}
