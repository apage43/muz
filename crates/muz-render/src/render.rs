//! Render requests: the full piece, an exact section, or a section preview.

use crate::coverage::SwitchedKeys;
use crate::error::render_failure;
use crate::{
    KeyswitchMiss, PreparedRender, RenderError, RenderWarning, bus_output_node, piece_tail_policy,
    resolve_section, song_end_frame, total_piece_frames,
};
use muz_graph::{
    CheckpointStore, GraphError, RangeRender, RangeRequest, RangeStart, StereoBuffer, TailPolicy,
};
use muz_plugins::stem_cache::DEFAULT_STEM_CACHE_BYTES;
use muz_plugins::{StemCache, StemKey};
use muz_types::NodeId;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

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
    pub scope: RenderScope,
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
            scope: RenderScope::Full,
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
    /// The resolved section id, for a section render.
    pub section: Option<String>,
    pub master: StereoBuffer,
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
    /// Renders `request`. The executor is reset first, so one prepared
    /// render can serve several requests.
    pub fn render(&mut self, request: &RenderRequest) -> Result<RenderOutput, RenderError> {
        self.render_monitored(request, &|_| true)
    }

    /// [`Self::render`], reporting progress to `monitor` as it goes; a
    /// `false` from `monitor` stops the render with
    /// [`RenderError::Cancelled`].
    pub fn render_monitored(
        &mut self,
        request: &RenderRequest,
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
                let plan = self
                    .executor
                    .graph()
                    .plan_section_render(&self.topology.spine, &id, rate, true)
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

        // External plugins render once into the stem cache; later renders
        // play the cached stem.
        let full_frames = total_piece_frames(&self.topology, rate);
        let (stem_cache, mut missed) =
            self.freeze_cached_stems(&request.stem_cache, request.fresh_stem_cache, full_frames);
        if !missed.is_empty() && partial {
            let mut captured: BTreeMap<NodeId, StereoBuffer> = missed
                .iter()
                .map(|(id, _)| (*id, Default::default()))
                .collect();
            self.run(
                0..full_frames,
                TailPolicy::None,
                SectionMode::Exact,
                None,
                None,
                Some(&mut captured),
                &|frame| {
                    monitor(RenderProgress {
                        frame: 0,
                        last_frame: last_frame.max(frame),
                    })
                },
            )?;
            for (node, key) in std::mem::take(&mut missed) {
                if let Some((mut l, mut r)) = captured.remove(&node) {
                    l.resize(key.frames, 0.0);
                    r.resize(key.frames, 0.0);
                    if let Some(cache) = &stem_cache {
                        let _ = cache.put(&key, &(l.clone(), r.clone()));
                    }
                    self.executor.set_frozen_stem(node, Arc::new((l, r)));
                }
            }
        }

        let mut uses: BTreeMap<NodeId, usize> = BTreeMap::new();
        for node in bus_nodes
            .iter()
            .map(|(_, n)| *n)
            .chain(missed.iter().map(|(n, _)| *n))
            .chain(request.nodes.iter().copied())
        {
            *uses.entry(node).or_default() += 1;
        }
        let mut captures: BTreeMap<NodeId, StereoBuffer> =
            uses.keys().map(|&n| (n, Default::default())).collect();
        let mut stems = BTreeMap::new();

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
        let rendered = self.run(
            range.clone(),
            tail,
            mode,
            store.as_ref(),
            (!tracks.is_empty()).then_some(&mut stems),
            (!captures.is_empty()).then_some(&mut captures),
            &|frame| monitor(RenderProgress { frame, last_frame }),
        )?;

        for (node, key) in &missed {
            if let (Some(cache), Some((l, r))) = (&stem_cache, captures.get(node)) {
                let mut l = l.clone();
                let mut r = r.clone();
                l.resize(key.frames, 0.0);
                r.resize(key.frames, 0.0);
                let _ = cache.put(key, &(l, r));
            }
        }
        let mut take = |node: NodeId, captures: &mut BTreeMap<NodeId, StereoBuffer>| {
            let left = uses.get_mut(&node).map(|n| {
                *n -= 1;
                *n
            });
            match left {
                Some(0) => captures.remove(&node),
                _ => captures.get(&node).cloned(),
            }
        };
        for (node, _) in &missed {
            take(*node, &mut captures);
        }
        let mut buses = BTreeMap::new();
        for (id, node) in &bus_nodes {
            if let Some(buffer) = take(*node, &mut captures) {
                buses.insert(id.clone(), buffer);
            }
        }
        let mut nodes = BTreeMap::new();
        for &node in &request.nodes {
            if let Some(buffer) = take(node, &mut captures) {
                nodes.insert(node, buffer);
            }
        }
        stems.retain(|id, _| tracks.contains(id));

        warnings.extend(
            rendered
                .issues
                .iter()
                .cloned()
                .map(RenderWarning::Checkpoint),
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
        Ok(RenderOutput {
            section,
            master: rendered.master,
            stems,
            buses,
            nodes,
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
        })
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

    /// Freezes every external plugin node whose stem is cached; returns the
    /// cache and the nodes still to render with their keys.
    fn freeze_cached_stems(
        &mut self,
        caching: &StemCaching,
        fresh: bool,
        full_frames: u64,
    ) -> (Option<StemCache>, Vec<(NodeId, StemKey)>) {
        let opaque = self.executor.graph().opaque_stem_nodes();
        if opaque.is_empty() {
            return (None, Vec::new());
        }
        let cache = match caching {
            StemCaching::Default => StemCache::open_default(DEFAULT_STEM_CACHE_BYTES).ok(),
            StemCaching::Dir(dir) => StemCache::new(dir.clone(), DEFAULT_STEM_CACHE_BYTES).ok(),
            StemCaching::Off => return (None, Vec::new()),
        };
        let mut missed = Vec::new();
        for (node, input_digest) in opaque {
            let key = StemKey {
                plugin_bundle_id: self
                    .plugin_labels
                    .get(&node)
                    .cloned()
                    .unwrap_or_else(|| format!("node-{}", node.0)),
                input_digest,
                sample_rate: self.sample_rate,
                frames: full_frames as usize,
            };
            if !fresh
                && let Some(cache) = &cache
                && let Ok(Some(stem)) = cache.get(&key)
            {
                self.executor.set_frozen_stem(node, Arc::new(stem));
            } else {
                missed.push((node, key));
            }
        }
        // A node shielded behind a downstream frozen stem is not processed,
        // so its (silent) output must not be cached.
        missed.retain(|(id, _)| self.executor.is_slot_needed(*id));
        (cache, missed)
    }

    /// Renders `range` and its tail, restarting the render when a device's
    /// latency changes or a hosted plugin asks to be restarted mid-render.
    /// Restart requests are polled wherever the executor reports progress;
    /// a requested restart abandons the attempt there, reactivates the
    /// plugin, recompensates the graph and renders again.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        range: Range<u64>,
        tail: TailPolicy,
        mode: SectionMode,
        store: Option<&CheckpointStore>,
        mut stems: Option<&mut BTreeMap<String, StereoBuffer>>,
        mut nodes: Option<&mut BTreeMap<NodeId, StereoBuffer>>,
        monitor: &dyn Fn(u64) -> bool,
    ) -> Result<RangeRender, RenderError> {
        let rate = self.sample_rate;
        let pre_roll = (PREVIEW_PRE_ROLL_SECONDS * f64::from(rate)).round() as u64;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let signals = &self.restart_signals;
            let health = &self.plugin_health;
            // A plugin whose isolated host failed stops the render at once.
            let progress = |frame: u64| {
                monitor(frame)
                    && !signals.values().any(|flag| flag.load(Ordering::Acquire))
                    && !health.iter().any(|(_, h)| h.failure().is_some())
            };
            let mut request = RangeRequest::new(range.clone())
                .tail(tail)
                .progress(&progress);
            if let Some(stems) = stems.as_deref_mut() {
                stems.clear();
                request = request.stems(stems);
            }
            if let Some(nodes) = nodes.as_deref_mut() {
                nodes.values_mut().for_each(|b| *b = Default::default());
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
