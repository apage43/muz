mod denormal;
mod dezipper;
mod kernel_swap;
mod offline;
mod section;
use super::*;
pub use dezipper::FADER_RAMP_SECONDS;
use dezipper::Level;
use muz_perform::{TempoMap, TransportClock};
use muz_rt::{AudioBlock, Tail};
use muz_types::{GestureEvent, ParamIdx, TransportSlice};
pub use section::*;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, mpsc},
    thread,
    time::Instant,
};

/// Frames per processing block of a new executor; see
/// [`GraphExecutor::set_block_frames`].
pub const DEFAULT_BLOCK_FRAMES: usize = 256;
/// Largest block an executor processes at once.
pub const MAX_BLOCK_FRAMES: usize = 8192;
pub type StereoBuffer = (Vec<f32>, Vec<f32>);
/// One block of audio: two channels (stereo is the engine's channel layout,
/// a recorded decision) of the executor's block size.
type Block = [Vec<f32>; 2];
fn new_block(frames: usize) -> Block {
    [vec![0.; frames], vec![0.; frames]]
}
fn stereo(block: &Block) -> [&[f32]; 2] {
    [&block[0], &block[1]]
}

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
    fn new(frames: usize) -> Self {
        Self {
            ring: vec![[0.; 2]; frames],
            cursor: 0,
        }
    }
    fn clear(&mut self) {
        self.ring.fill([0.; 2]);
        self.cursor = 0;
    }
    fn mix(&mut self, src: [&[f32]; 2], dest: &mut Block, n: usize, gain: f32) {
        if self.ring.is_empty() {
            for ch in 0..2 {
                for i in 0..n {
                    dest[ch][i] += gain * src[ch][i];
                }
            }
        } else {
            for i in 0..n {
                let pair = self.push([src[0][i], src[1][i]]);
                for ch in 0..2 {
                    dest[ch][i] += gain * pair[ch];
                }
            }
        }
    }
    /// [`Self::mix`] with a gain that glides along `level`.
    fn mix_gliding(&mut self, src: [&[f32]; 2], dest: &mut Block, n: usize, level: &mut Level) {
        for i in 0..n {
            let pair = self.push([src[0][i], src[1][i]]);
            let gain = level.next();
            for ch in 0..2 {
                dest[ch][i] += gain * pair[ch];
            }
        }
    }
    fn push(&mut self, input: [f32; 2]) -> [f32; 2] {
        if self.ring.is_empty() {
            return input;
        }
        let output = std::mem::replace(&mut self.ring[self.cursor], input);
        self.cursor = (self.cursor + 1) % self.ring.len();
        output
    }
}

/// Delays one node's output up to the graph's total latency, so that every
/// offline tap (master, stem, node capture) is on the same timeline.
struct Tap {
    delay: Delay,
    aligned: Block,
}
impl Tap {
    fn advance(&mut self, source: &Block, n: usize) {
        let [left, right] = &mut self.aligned;
        let input = source[0][..n].iter().zip(&source[1][..n]);
        let output = left[..n].iter_mut().zip(&mut right[..n]);
        for ((&l, &r), (out_l, out_r)) in input.zip(output) {
            [*out_l, *out_r] = self.delay.push([l, r]);
        }
    }
}

/// Why a checkpoint could not be restored.
enum Restore {
    Graph(GraphError),
    /// It was taken from a differently shaped graph.
    Mismatch,
    Kernel(NodeId, SnapshotError),
}

#[derive(Clone)]
pub struct GraphCheckpoint {
    input_digests: BTreeMap<NodeId, u64>,
    rate: u32,
    states: BTreeMap<NodeId, Vec<u8>>,
    frozen: BTreeMap<NodeId, (Option<Arc<StereoBuffer>>, bool)>,
    delays: Vec<Delay>,
    taps: Vec<Option<Delay>>,
    aligned_next: Option<u64>,
    origin: u64,
    edges: Vec<AudioEdge>,
    nodes: BTreeMap<NodeId, GraphNode>,
}
struct NodeBlock {
    id: NodeId,
    kernel: Box<dyn AudioKernel>,
    main: Block,
    side: Block,
    output: Block,
    has_side: bool,
    events: Vec<GestureEvent>,
    mix: Option<LiveMixOverride>,
    /// Left and right gains `mix` was last applied with; they glide to each new override.
    mix_level: [Level; 2],
    /// Jump to the next override instead of gliding: the live stream (re)starts.
    snap_mix: bool,
    /// `gain_db` and `pan` parameters, whose steps the executor turns into glides.
    fader_params: Vec<ParamIdx>,
    frozen: Option<Arc<StereoBuffer>>,
    needs_reset: bool,
    profile: bool,
    micros: u32,
    total_us: u64,
    peak_us: u32,
    needed: bool,
    chain_gain: f32,
    /// The gain `route_previous` applies, gliding to `chain_gain`.
    chain_level: Level,
    /// Latency the graph's compensation currently assumes for this kernel.
    latency: u32,
    /// The kernel's last block reported [`Tail::Silent`]: while its inputs
    /// stay silent and no event arrives, the block is skipped.
    silent: bool,
    /// The kernel reported a latency change since the executor last looked.
    latency_changed: bool,
    // The rest is the plan for one block, written by `BlockPlan::apply` on
    // the dispatching thread before the chain runs.
    /// Leading frames of the block that precede the render origin on this
    /// node's timeline. They are processed without events.
    lead: usize,
    lead_slice: TransportSlice,
    slice: TransportSlice,
    /// Timeline frame of this block's first output frame.
    output_frame: i64,
}

impl NodeBlock {
    fn inputs_silent(&self, n: usize) -> bool {
        let silent = |block: &Block| block.iter().all(|ch| ch[..n].iter().all(|&x| x == 0.));
        silent(&self.main) && (!self.has_side || silent(&self.side))
    }
    fn clear_inputs(&mut self, n: usize) {
        self.main[0][..n].fill(0.);
        self.main[1][..n].fill(0.);
        if self.has_side {
            self.side[0][..n].fill(0.);
            self.side[1][..n].fill(0.);
        }
    }
    fn route_previous(&mut self, source: &Block, frames: usize, rate: u32) {
        self.chain_level
            .retarget(self.chain_gain, dezipper::ramp_frames(rate));
        if self.chain_level.steady() {
            for (dest, src) in self.main.iter_mut().zip(source) {
                for (d, s) in dest[..frames].iter_mut().zip(src) {
                    *d = 0. + self.chain_gain * s;
                }
            }
            return;
        }
        let [left, right] = &mut self.main;
        for i in 0..frames {
            let gain = self.chain_level.next();
            left[i] = 0. + gain * source[0][i];
            right[i] = 0. + gain * source[1][i];
        }
    }
    /// Applies the live mix override, gliding from the gains of the previous block.
    fn apply_mix(&mut self, n: usize, rate: u32) {
        let target = match self.mix {
            None => [1.; 2],
            Some(mix) if mix.audible => {
                let pan = mix.pan.clamp(-1., 1.);
                [
                    mix.gain_scale * (1. - pan.max(0.)),
                    mix.gain_scale * (1. + pan.min(0.)),
                ]
            }
            Some(_) => [0.; 2],
        };
        let frames = dezipper::ramp_frames(rate);
        for (level, target) in self.mix_level.iter_mut().zip(target) {
            if self.snap_mix {
                level.snap(target);
            } else {
                level.retarget(target, frames);
            }
        }
        self.snap_mix = false;
        let [l, r] = &mut self.output;
        let [left, right] = &mut self.mix_level;
        if left.steady() && right.steady() {
            if self.mix.is_none() && left.value == 1. && right.value == 1. {
                return;
            }
            let (left, right) = (left.value, right.value);
            for i in 0..n {
                l[i] *= left;
                r[i] *= right;
            }
            return;
        }
        for i in 0..n {
            l[i] *= left.next();
            r[i] *= right.next();
        }
    }
    fn process(&mut self, n: usize, rate: u32) {
        // Clocks are read only while profiling was requested.
        let time = self.profile.then(Instant::now);
        if self.needs_reset && self.frozen.is_none() {
            self.kernel.reset(rate);
            self.needs_reset = false;
            self.silent = false;
        }
        // The kernel promised silence and unchanged state until input or an
        // event arrives, so the block is skipped; its output stays zero.
        let skip = self.silent && self.events.is_empty() && self.inputs_silent(n);
        let [l, r] = &mut self.output;
        l[..n].fill(0.);
        r[..n].fill(0.);
        if let Some(stem) = &self.frozen {
            self.needs_reset = true;
            self.silent = false;
            // Frozen PCM is indexed by timeline frame; there is none before frame zero.
            let first = self.output_frame.max(0);
            let skip = usize::try_from(first - self.output_frame).unwrap_or(usize::MAX);
            if skip < n
                && let Ok(at) = usize::try_from(first)
            {
                for (out, source) in [(l.as_mut_slice(), &stem.0), (r.as_mut_slice(), &stem.1)] {
                    if let Some(input) = source.get(at..) {
                        let len = input.len().min(n - skip);
                        out[skip..skip + len].copy_from_slice(&input[..len]);
                    }
                }
            }
        } else if !skip {
            let lead = self.lead.min(n);
            let silent: &[GestureEvent] = &[];
            for (range, slice, events) in [
                (0..lead, self.lead_slice, silent),
                (lead..n, self.slice, self.events.as_slice()),
            ] {
                if range.is_empty() {
                    continue;
                }
                let side = [&self.side[0][range.clone()], &self.side[1][range.clone()]];
                let status = self.kernel.process(
                    slice,
                    events,
                    &mut AudioBlock {
                        inputs: &[&self.main[0][range.clone()], &self.main[1][range.clone()]],
                        sidechain: if self.has_side { &side } else { &[] },
                        outputs: &mut [&mut l[range.clone()], &mut r[range.clone()]],
                        frames: range.len(),
                    },
                );
                self.silent = status.tail == Tail::Silent;
                self.latency_changed |= status.latency_changed;
            }
        }
        self.apply_mix(n, rate);
        if let Some(time) = time {
            self.micros = time.elapsed().as_micros().min(u32::MAX.into()) as u32;
            self.total_us = self.total_us.saturating_add(u64::from(self.micros));
            self.peak_us = self.peak_us.max(self.micros);
        }
    }
}

/// Transport of one processing block as each node sees it.
///
/// The executor advances in processing steps. A node behind `arrival` frames
/// of upstream latency is handed, on step `p`, the audio of timeline frame
/// `p - arrival`, so it also gets that frame's transport and events. A
/// contiguous render starts at an origin; a node's frames before the origin
/// are its lead-in, processed without events while upstream latency fills.
struct BlockPlan<'a, C> {
    clock: &'a C,
    rate: u32,
    step: u64,
    frames: usize,
    origin: u64,
    shared: TransportSlice,
    // Nodes behind the same latency share a transport.
    last: Option<(u64, usize, TransportSlice, TransportSlice)>,
}
impl<'a, C: TransportClock> BlockPlan<'a, C> {
    fn new(clock: &'a C, rate: u32, step: u64, frames: usize, origin: u64) -> Self {
        Self {
            clock,
            rate,
            step,
            frames,
            origin,
            shared: clock.block(rate, step, frames as u32),
            last: None,
        }
    }
    fn apply(&mut self, node: &mut NodeBlock, arrival: u64, finish: u64) {
        node.output_frame = i64::try_from(self.step)
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(finish).unwrap_or(i64::MAX));
        if arrival == 0 {
            node.lead = 0;
            node.slice = self.shared;
            return;
        }
        let (_, lead, lead_slice, slice) = match self.last {
            Some(plan) if plan.0 == arrival => plan,
            _ => {
                let start = i128::from(self.step) - i128::from(arrival);
                let lead = (i128::from(self.origin) - start).clamp(0, self.frames as i128) as usize;
                let lead_slice = if lead > 0 {
                    self.clock
                        .block(self.rate, self.step.saturating_sub(arrival), lead as u32)
                } else {
                    self.shared
                };
                let slice = if lead < self.frames {
                    self.clock.block(
                        self.rate,
                        (start + lead as i128) as u64,
                        (self.frames - lead) as u32,
                    )
                } else {
                    self.shared
                };
                *self.last.insert((arrival, lead, lead_slice, slice))
            }
        };
        node.lead = lead;
        node.lead_slice = lead_slice;
        node.slice = slice;
    }
}

fn process_chain(nodes: &mut [Box<NodeBlock>], frames: usize, rate: u32, at: &mut usize) {
    for i in 0..nodes.len() {
        *at = i;
        let (prior, rest) = nodes.split_at_mut(i);
        let node = &mut rest[0];
        if !node.needed {
            node.micros = 0;
            continue;
        }
        if let Some(source) = prior.last() {
            node.route_previous(&source.output, frames, rate);
        }
        node.process(frames, rate);
    }
}

/// Runs a chain and reports the node whose kernel panicked, if one did. The
/// chain's nodes stay with the caller either way.
fn guarded_chain(nodes: &mut [Box<NodeBlock>], frames: usize, rate: u32) -> Option<NodeId> {
    let mut at = 0;
    catch_unwind(AssertUnwindSafe(|| {
        process_chain(nodes, frames, rate, &mut at)
    }))
    .err()
    .and_then(|_| nodes.get(at).map(|node| node.id))
}

// A dispatched chain owns its kernels until the worker publishes completion.
type Job = (usize, Vec<Box<NodeBlock>>, usize, u32);
type Completion = (usize, usize, Vec<Box<NodeBlock>>, Option<NodeId>);
struct Worker {
    send: mpsc::SyncSender<Job>,
}
impl Worker {
    fn new(id: usize, result: mpsc::SyncSender<Completion>) -> Option<Self> {
        let (send, recv) = mpsc::sync_channel::<Job>(1);
        thread::Builder::new()
            .name("mz-dsp".into())
            .spawn(move || {
                denormal::enable_for_thread();
                while let Ok((chain, mut nodes, frames, rate)) = recv.recv() {
                    // A panicking kernel must not take the chain with it:
                    // the executor is waiting for exactly this completion.
                    let panicked = guarded_chain(&mut nodes, frames, rate);
                    if result.send((id, chain, nodes, panicked)).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { send })
    }
}

struct Input {
    slot: usize,
    delay: usize,
    gain: f32,
    side: bool,
    audible: bool,
    /// The gain applied, gliding to `gain` or to silence when the edge is muted.
    level: Level,
}
struct Slot {
    id: NodeId,
    node: Option<Box<NodeBlock>>,
    inputs: Vec<Input>,
    needed: bool,
    tap: bool,
    /// Latency upstream of this node's input.
    arrival: u64,
    /// Latency of this node's output: `arrival` plus its own.
    finish: u64,
    /// Present when the output is ahead of the graph's total latency.
    align: Option<Box<Tap>>,
    offline_elapsed: std::time::Duration,
    offline_wait: std::time::Duration,
}
impl Slot {
    fn advance_tap(&mut self, n: usize) {
        if let (Some(tap), Some(node)) = (self.align.as_mut(), self.node.as_ref()) {
            tap.advance(&node.output, n);
        }
    }
    /// The block last passed through `advance_tap`, delayed to the total latency.
    fn aligned(&self) -> Option<&Block> {
        match &self.align {
            Some(tap) => Some(&tap.aligned),
            None => self.node.as_ref().map(|node| &node.output),
        }
    }
}
struct Chain {
    slots: std::ops::Range<usize>,
    wave: usize,
    inputs: usize,
    pending: usize,
    successors: Vec<usize>,
    preferred_worker: Option<usize>,
    cost: u64,
    critical: u64,
    nodes: Vec<Box<NodeBlock>>,
}

fn chain_waves(graph: &CompiledGraph) -> Vec<Vec<Vec<NodeId>>> {
    let mut consumers = BTreeMap::new();
    for edge in &graph.edges {
        *consumers.entry(edge.from).or_insert(0usize) += 1;
    }
    let mut positions = BTreeMap::<NodeId, (usize, usize)>::new();
    let mut waves = Vec::<Vec<Vec<NodeId>>>::new();
    for &id in graph.waves.iter().flatten() {
        let inputs = &graph.incoming[&id];
        // A node's only input never needs a compensation delay, so this
        // layout does not depend on any kernel's latency.
        let (wave, chain) = if let &[ei] = inputs.as_slice()
            && !graph.edges[ei].is_sidechain
            && consumers[&graph.edges[ei].from] == 1
        {
            positions[&graph.edges[ei].from]
        } else {
            let wave = inputs
                .iter()
                .map(|&ei| positions[&graph.edges[ei].from].0 + 1)
                .max()
                .unwrap_or(0);
            if wave == waves.len() {
                waves.push(Vec::new());
            }
            let chain = waves[wave].len();
            waves[wave].push(Vec::new());
            (wave, chain)
        };
        waves[wave][chain].push(id);
        positions.insert(id, (wave, chain));
    }
    waves
}
#[derive(Clone, Copy, Debug, Default)]
pub struct WaveTiming {
    pub elapsed: std::time::Duration,
    pub join: std::time::Duration,
}

enum Sink<'a> {
    Stem(&'a str),
    Node(NodeId),
}

pub struct GraphExecutor {
    graph: CompiledGraph,
    slots: Vec<Slot>,
    indices: BTreeMap<NodeId, usize>,
    chains: Vec<Chain>,
    ready: std::collections::VecDeque<usize>,
    idle: Vec<usize>,
    completed: mpsc::Receiver<Completion>,
    event_order: Vec<usize>,
    roots: Vec<usize>,
    wave_windows: Vec<(Option<Instant>, Option<Instant>)>,
    workers: Vec<Worker>,
    wave_times: Vec<WaveTiming>,
    delays: Vec<Delay>,
    master: Option<usize>,
    tracks: BTreeMap<String, usize>,
    node_micros: Vec<(NodeId, u32)>,
    total_latency: u64,
    /// First timeline frame of the contiguous render in progress.
    origin: u64,
    /// Timeline frame an offline call must start on to continue the last one.
    aligned_next: Option<u64>,
    /// Frame a live call must start on to continue the last one.
    live_next: Option<u64>,
    live_event_compensation: bool,
    /// Frames of a fader, pan or mute glide at the current sample rate.
    ramp_frames: u32,
    /// Frames per processing block.
    block_frames: usize,
    /// Set once a kernel panicked or a worker vanished.
    failed: Option<GraphError>,
    /// Set when a pipeline render stopped with chains at different positions;
    /// cleared by [`Self::reset_all`].
    desynced: bool,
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
        let delays = graph.edges.iter().map(|_| Delay::new(0)).collect();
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
        let consumers: std::collections::BTreeSet<_> = graph.edges.iter().map(|e| e.from).collect();
        let taps: std::collections::BTreeSet<_> = tracks
            .values()
            .copied()
            .chain(
                topology
                    .buses
                    .iter()
                    .map(|b| b.insert_nodes.last().copied().unwrap_or(b.node_id)),
            )
            .collect();
        let plan = chain_waves(&graph);
        let ids: Vec<_> = plan.iter().flatten().flatten().copied().collect();
        let indices: BTreeMap<_, _> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        let width = plan.iter().map(Vec::len).max().unwrap_or(0);
        let cores = thread::available_parallelism().map_or(1, usize::from);
        let (results, completed) = mpsc::sync_channel(width.max(1));
        let mut workers = Vec::new();
        if cores > 1 && width > 1 {
            for _ in 0..width.min(cores) {
                if let Some(worker) = Worker::new(workers.len(), results.clone()) {
                    workers.push(worker);
                }
            }
        }
        let idle_slice = TransportSlice {
            start_tick: Default::default(),
            end_tick: Default::default(),
            start_frame: 0,
            frames: 0,
        };
        let mut kernels = kernels;
        let mut slots = Vec::new();
        let mut chains = Vec::new();
        let mut owner = BTreeMap::new();
        for (wave, group) in plan.into_iter().enumerate() {
            for chain in group {
                let start = slots.len();
                chains.push(Chain {
                    slots: start..start + chain.len(),
                    wave,
                    inputs: 0,
                    pending: 0,
                    successors: Vec::new(),
                    preferred_worker: None,
                    cost: 0,
                    critical: 0,
                    nodes: Vec::with_capacity(chain.len()),
                });
                for &id in &chain {
                    owner.insert(id, chains.len() - 1);
                    let inputs: Vec<_> = graph.incoming[&id]
                        .iter()
                        .map(|&ei| {
                            let edge = &graph.edges[ei];
                            let gain = 10f32.powf(edge.gain_db / 20.);
                            Input {
                                slot: indices[&edge.from],
                                delay: ei,
                                gain,
                                side: edge.is_sidechain,
                                audible: true,
                                level: Level::new(gain),
                            }
                        })
                        .collect();
                    let kernel = kernels.remove(&id).ok_or(GraphError::UnknownNode(id))?;
                    slots.push(Slot {
                        id,
                        node: Some(Box::new(NodeBlock {
                            id,
                            kernel,
                            main: new_block(DEFAULT_BLOCK_FRAMES),
                            side: new_block(DEFAULT_BLOCK_FRAMES),
                            output: new_block(DEFAULT_BLOCK_FRAMES),
                            has_side: inputs.iter().any(|e| e.side),
                            events: Vec::new(),
                            mix: None,
                            mix_level: [Level::new(1.); 2],
                            snap_mix: false,
                            fader_params: dezipper::fader_params(&graph.nodes[&id].spec),
                            frozen: None,
                            needs_reset: false,
                            profile: false,
                            micros: 0,
                            total_us: 0,
                            peak_us: 0,
                            needed: true,
                            chain_gain: inputs.first().map_or(1., |e| e.gain),
                            chain_level: Level::new(inputs.first().map_or(1., |e| e.gain)),
                            latency: 0,
                            silent: false,
                            latency_changed: false,
                            lead: 0,
                            lead_slice: idle_slice,
                            slice: idle_slice,
                            output_frame: 0,
                        })),
                        inputs,
                        needed: true,
                        arrival: 0,
                        finish: 0,
                        align: None,
                        offline_elapsed: Default::default(),
                        offline_wait: Default::default(),
                        tap: taps.contains(&id) || !consumers.contains(&id),
                    });
                }
            }
        }
        for edge in &graph.edges {
            let src = owner[&edge.from];
            let dst = owner[&edge.to];
            if src != dst {
                chains[src].successors.push(dst);
                chains[dst].inputs += 1;
            }
        }
        let event_order = graph.waves.iter().flatten().map(|id| indices[id]).collect();
        let mut executor = Self {
            master: master.map(|id| indices[&id]),
            tracks: tracks
                .into_iter()
                .map(|(name, id)| (name, indices[&id]))
                .collect(),
            graph,
            delays,
            slots,
            indices,
            wave_times: Vec::new(),
            ready: std::collections::VecDeque::with_capacity(chains.len()),
            idle: (0..workers.len()).collect(),
            completed,
            roots: chains
                .iter()
                .enumerate()
                .filter_map(|(id, c)| (c.inputs == 0).then_some(id))
                .collect(),
            chains,
            event_order,
            wave_windows: Vec::new(),
            workers,
            node_micros: ids.into_iter().map(|id| (id, 0)).collect(),
            total_latency: 0,
            origin: 0,
            aligned_next: None,
            live_next: None,
            live_event_compensation: false,
            ramp_frames: dezipper::ramp_frames(48_000),
            block_frames: DEFAULT_BLOCK_FRAMES,
            failed: None,
            desynced: false,
        };
        executor.apply_compensation();
        Ok(executor)
    }

    fn nodes(&self) -> impl Iterator<Item = &NodeBlock> + '_ {
        self.slots.iter().filter_map(|slot| slot.node.as_deref())
    }
    fn nodes_mut(&mut self) -> impl Iterator<Item = &mut NodeBlock> + '_ {
        self.slots
            .iter_mut()
            .filter_map(|slot| slot.node.as_deref_mut())
    }
    fn check_usable(&self) -> Result<(), GraphError> {
        match &self.failed {
            Some(error) => Err(error.clone()),
            None if self.desynced => Err(GraphError::ResetRequired),
            None => Ok(()),
        }
    }

    /// Frames per processing block. The channel layout is always stereo.
    pub fn block_frames(&self) -> usize {
        self.block_frames
    }

    /// Sets the frames per processing block (1 to [`MAX_BLOCK_FRAMES`]) and
    /// reallocates the block buffers. Not for the audio thread. Exact range
    /// renders and their checkpoints are computed on this block grid, and
    /// checkpoints taken at one block size are never restored at another.
    /// The next render starts a fresh stream.
    pub fn set_block_frames(&mut self, frames: usize) -> Result<(), GraphError> {
        if !(1..=MAX_BLOCK_FRAMES).contains(&frames) {
            return Err(GraphError::InvalidBlockFrames { frames });
        }
        self.check_usable()?;
        if frames == self.block_frames {
            return Ok(());
        }
        self.block_frames = frames;
        for slot in &mut self.slots {
            if let Some(node) = slot.node.as_mut() {
                node.main = new_block(frames);
                node.side = new_block(frames);
                node.output = new_block(frames);
                node.events.reserve(frames);
            }
            if let Some(tap) = slot.align.as_mut() {
                tap.aligned = new_block(frames);
            }
        }
        self.aligned_next = None;
        self.live_next = None;
        Ok(())
    }

    /// Whether any kernel reported a latency change since the last call.
    fn take_latency_notices(&mut self) -> bool {
        let mut any = false;
        for node in self.nodes_mut() {
            any |= std::mem::take(&mut node.latency_changed);
        }
        any
    }

    /// Sizes the edge delays and output taps from the graph's compensation.
    fn apply_compensation(&mut self) {
        let block = self.block_frames;
        for (delay, &frames) in self
            .delays
            .iter_mut()
            .zip(&self.graph.edge_compensation_frames)
        {
            if delay.ring.len() as u64 != frames {
                *delay = Delay::new(frames as usize);
            }
        }
        self.total_latency = self.graph.total_latency_frames();
        for slot in &mut self.slots {
            let own = self
                .graph
                .nodes
                .get(&slot.id)
                .map_or(0, |node| node.latency_frames);
            slot.arrival = self.graph.node_arrival_frames(slot.id).unwrap_or(0);
            slot.finish = slot.arrival + u64::from(own);
            if let Some(node) = slot.node.as_mut() {
                node.latency = own;
            }
            let frames = self.total_latency.saturating_sub(slot.finish) as usize;
            slot.align = (frames > 0).then(|| {
                Box::new(Tap {
                    delay: Delay::new(frames),
                    aligned: new_block(block),
                })
            });
        }
    }

    /// Frames an offline render runs ahead of the timeline range it returns,
    /// and the delay of live output behind the transport position.
    pub fn total_latency_frames(&self) -> u64 {
        self.total_latency
    }

    /// Asks every kernel for its current latency and, if any differs from the
    /// value the graph was compensated for, recomputes edge compensation,
    /// output alignment and input digests. Returns the first change found.
    ///
    /// The graph owner calls this after it changed a kernel's latency from
    /// outside `process` (a plugin reactivated after a restart request, a
    /// swapped kernel). The executor runs it itself when a stream starts,
    /// after a reset, and after any block in which a kernel reported
    /// [`muz_rt::ProcessStatus::latency_changed`]: a live stream carries on
    /// with the new compensation, while an offline render in progress fails
    /// with [`GraphError::LatencyChanged`]. Either way the next offline
    /// render starts a fresh aligned stream.
    pub fn refresh_latency(&mut self) -> Option<LatencyChange> {
        let change = self.nodes().find_map(|node| {
            let now = node.kernel.latency_frames();
            (now != node.latency).then_some(LatencyChange {
                node: node.id,
                from_frames: node.latency,
                to_frames: now,
            })
        })?;
        let latencies: Vec<_> = self
            .nodes()
            .map(|node| (node.id, node.kernel.latency_frames()))
            .collect();
        self.graph.set_node_latencies(latencies);
        self.apply_compensation();
        self.aligned_next = None;
        self.live_next = None;
        Some(change)
    }

    /// Per-node clocks are off unless requested: timing every node of every
    /// block is measurable overhead that only profilers and meters want.
    /// While off, `node_micros` and `node_totals` report zero.
    pub fn set_node_profiling(&mut self, enabled: bool) {
        for node in self.nodes_mut() {
            node.profile = enabled;
            if !enabled {
                node.micros = 0;
            }
        }
    }

    /// When enabled, live blocks hand each node the transport and events of
    /// the timeline position its input audio belongs to, as offline renders
    /// always do. The event callback must then read `slice.start_frame` and
    /// `slice.frames` rather than assume every node shares one block window.
    /// Off by default, where every node sees the uncompensated block.
    pub fn set_live_event_compensation(&mut self, enabled: bool) {
        if self.live_event_compensation != enabled {
            self.live_event_compensation = enabled;
            self.live_next = None;
        }
    }

    pub fn node_totals(&self) -> impl Iterator<Item = (NodeId, u64, u32)> + '_ {
        self.nodes().map(|n| (n.id, n.total_us, n.peak_us))
    }
    pub fn offline_stage_times(
        &self,
    ) -> impl Iterator<Item = (NodeId, std::time::Duration, std::time::Duration)> + '_ {
        self.slots
            .iter()
            .filter(|slot| !slot.offline_elapsed.is_zero())
            .map(|slot| (slot.id, slot.offline_elapsed, slot.offline_wait))
    }

    /// Starts wave timing and turns per-node clocks on.
    pub fn start_wave_profile(&mut self) {
        let count = self.chains.last().map_or(0, |c| c.wave + 1);
        self.wave_times = vec![WaveTiming::default(); count];
        self.wave_windows = vec![(None, None); count];
        self.set_node_profiling(true);
    }
    pub fn wave_times(&self) -> &[WaveTiming] {
        &self.wave_times
    }
    pub fn node_micros(&self) -> &[(NodeId, u32)] {
        &self.node_micros
    }
    pub fn reserve_gestures(&mut self, schedule: &muz_perform::GestureSchedule) {
        let block = self.block_frames as u32;
        for node in self.nodes_mut() {
            node.events.reserve(schedule.block_capacity(node.id, block));
        }
    }
    fn update_frozen_routes(&mut self) {
        for slot in &mut self.slots {
            slot.needed = slot.tap;
        }
        for i in (0..self.slots.len()).rev() {
            let (prior, rest) = self.slots.split_at_mut(i);
            let slot = &mut rest[0];
            let Some(node) = slot.node.as_mut() else {
                continue;
            };
            if !slot.needed {
                for channel in &mut node.output {
                    channel.fill(0.);
                }
                node.needs_reset = true;
            }
            if slot.needed && node.frozen.is_none() {
                for edge in &slot.inputs {
                    prior[edge.slot].needed = true;
                }
            }
        }
    }
    /// Replace the node output before live mix overrides. The PCM is indexed
    /// by timeline frame, as offline stems and node captures are: frame zero
    /// is the node's output for transport frame zero with its latency removed.
    pub fn set_frozen_stem(&mut self, id: NodeId, stem: Arc<StereoBuffer>) {
        if let Some(&i) = self.indices.get(&id)
            && let Some(node) = self.slots[i].node.as_mut()
        {
            node.frozen = Some(stem);
            self.update_frozen_routes();
        }
    }
    pub fn clear_frozen_stem(&mut self, id: NodeId) {
        if let Some(&i) = self.indices.get(&id)
            && let Some(node) = self.slots[i].node.as_mut()
        {
            node.frozen = None;
            self.update_frozen_routes();
        }
    }

    /// Whether `id` is currently scheduled for execution (not pruned behind a downstream frozen stem).
    pub fn is_slot_needed(&self, id: NodeId) -> bool {
        self.indices
            .get(&id)
            .is_some_and(|&slot| self.slots[slot].needed)
    }

    /// Mute specific directed audio edges `(from, to)` during live mixing (e.g. suppressing
    /// dry-to-master bleed when soloing an aux/FX return bus). Zero allocations in audio processing.
    pub fn set_muted_edges(&mut self, muted: &std::collections::BTreeSet<(NodeId, NodeId)>) {
        for slot in &mut self.slots {
            for input in &mut slot.inputs {
                let edge = &self.graph.edges[input.delay];
                input.audible = !muted.contains(&(edge.from, edge.to));
            }
            if let Some(node) = slot.node.as_mut() {
                node.chain_gain = slot
                    .inputs
                    .first()
                    .map_or(1., |e| if e.audible { e.gain } else { 0. });
            }
        }
    }

    /// Processes one block of every needed node. `step` is the processing
    /// position: the timeline frame of nodes with no upstream latency. With
    /// `compensate_events`, each node's transport and events are moved back by
    /// its arrival latency.
    ///
    /// A kernel panic or a lost worker is returned as an error and poisons the
    /// executor; every chain that can be recovered is put back first.
    fn process_block<C: TransportClock>(
        &mut self,
        clock: &C,
        rate: u32,
        step: u64,
        frames: usize,
        compensate_events: bool,
        events: &mut impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
    ) -> Result<(), GraphError> {
        self.check_usable()?;
        self.ramp_frames = dezipper::ramp_frames(rate);
        // Chains that run on this thread get the same float mode as workers.
        let _flush = denormal::Guard::new();
        let mut plan = BlockPlan::new(clock, rate, step, frames, self.origin);
        // Preserve the public event reader's topological visitation order.
        for &i in &self.event_order {
            let slot = &mut self.slots[i];
            if !slot.needed {
                continue;
            }
            let Some(node) = slot.node.as_mut() else {
                return Err(GraphError::WorkerLost);
            };
            node.events.clear();
            let arrival = if compensate_events { slot.arrival } else { 0 };
            plan.apply(node, arrival, slot.finish);
            if node.lead < frames {
                events(node.id, node.slice, &mut node.events);
                if !node.fader_params.is_empty() {
                    dezipper::glide_fader_steps(
                        &mut node.events,
                        &node.fader_params,
                        self.ramp_frames,
                        node.slice.start_frame,
                        self.origin,
                    );
                }
            }
        }
        // Start the longest dependency paths first, by measured cost when
        // profiling and by chain length otherwise. Reusing a free worker
        // keeps a track's delay buffers and oscillator tables local.
        for i in (0..self.chains.len()).rev() {
            let downstream = self.chains[i]
                .successors
                .iter()
                .map(|&j| self.chains[j].critical)
                .max()
                .unwrap_or(0);
            let c = &mut self.chains[i];
            c.pending = c.inputs;
            c.critical = c.cost.max(c.slots.len() as u64) + downstream;
        }
        self.roots
            .sort_unstable_by_key(|&i| std::cmp::Reverse(self.chains[i].critical));
        self.ready.clear();
        self.ready.extend(&self.roots);
        self.wave_windows.fill((None, None));
        let mut remaining = self.chains.len();
        let mut running = 0usize;
        let mut error: Option<GraphError> = None;
        while remaining != 0 {
            while error.is_none()
                && (!self.idle.is_empty() || running == 0)
                && let Some(id) = self.ready.pop_front()
            {
                self.prepare_chain(id, frames);
                let chain = &mut self.chains[id];
                if let Some(window) = self.wave_windows.get_mut(chain.wave) {
                    window.0.get_or_insert_with(Instant::now);
                }
                let inline = running == 0 && (self.ready.is_empty() || self.workers.is_empty());
                let worker = if inline {
                    None
                } else {
                    chain
                        .preferred_worker
                        .and_then(|id| self.idle.iter().position(|&free| id == free))
                        .map(|i| self.idle.swap_remove(i))
                        .or_else(|| self.idle.pop())
                };
                let Some(worker) = worker else {
                    remaining -= 1;
                    match guarded_chain(&mut chain.nodes, frames, rate) {
                        None => self.finish_chain(id),
                        Some(node) => {
                            self.restore_chain(id);
                            error = Some(GraphError::KernelPanicked { node });
                        }
                    }
                    continue;
                };
                chain.preferred_worker = Some(worker);
                let job = (id, std::mem::take(&mut chain.nodes), frames, rate);
                match self.workers[worker].send.send(job) {
                    Ok(()) => running += 1,
                    Err(mpsc::SendError(job)) => {
                        // The worker thread is gone; take the chain back.
                        chain.nodes = job.1;
                        self.restore_chain(id);
                        remaining -= 1;
                        error = Some(GraphError::WorkerLost);
                    }
                }
            }
            if running != 0 {
                let wait = (!self.wave_times.is_empty()).then(Instant::now);
                let Ok((worker, id, nodes, panicked)) = self.completed.recv() else {
                    error = Some(GraphError::WorkerLost);
                    break;
                };
                self.idle.push(worker);
                self.chains[id].nodes = nodes;
                if let Some(wait) = wait {
                    self.wave_times[self.chains[id].wave].join += wait.elapsed();
                }
                remaining -= 1;
                running -= 1;
                match panicked {
                    Some(node) => {
                        self.restore_chain(id);
                        error = Some(GraphError::KernelPanicked { node });
                    }
                    None if error.is_none() => self.finish_chain(id),
                    None => {
                        self.restore_chain(id);
                    }
                }
            } else if error.is_some() {
                break;
            } else if remaining != 0 && self.ready.is_empty() {
                // Nothing running and nothing ready with chains left over.
                error = Some(GraphError::WorkerLost);
                break;
            }
        }
        if let Some(error) = error {
            self.ready.clear();
            self.aligned_next = None;
            self.live_next = None;
            self.failed = Some(error.clone());
            return Err(error);
        }
        for (time, window) in self.wave_times.iter_mut().zip(&self.wave_windows) {
            if let (Some(start), Some(finish)) = *window {
                time.elapsed += finish - start;
            }
        }
        Ok(())
    }

    fn prepare_chain(&mut self, id: usize, n: usize) {
        let chain = &mut self.chains[id];
        let (ready, rest) = self.slots.split_at_mut(chain.slots.start);
        for (i, slot) in rest[..chain.slots.len()].iter_mut().enumerate() {
            let Some(mut node) = slot.node.take() else {
                continue;
            };
            node.needed = slot.needed;
            if node.needed && i == 0 {
                node.clear_inputs(n);
                for input in &mut slot.inputs {
                    let target = if input.audible { input.gain } else { 0. };
                    input.level.retarget(target, self.ramp_frames);
                    let steady = input.level.steady();
                    if steady && !input.audible {
                        continue;
                    }
                    let Some(source) = ready[input.slot].node.as_ref() else {
                        continue;
                    };
                    let dest = if input.side {
                        &mut node.side
                    } else {
                        &mut node.main
                    };
                    let delay = &mut self.delays[input.delay];
                    if steady {
                        delay.mix(stereo(&source.output), dest, n, input.gain);
                    } else {
                        delay.mix_gliding(stereo(&source.output), dest, n, &mut input.level);
                    }
                }
            }
            chain.nodes.push(node);
        }
    }

    /// Hands a chain's nodes back to their slots; returns their measured cost.
    fn restore_chain(&mut self, id: usize) -> u64 {
        let chain = &mut self.chains[id];
        let mut cost = 0;
        for (slot, node) in chain.slots.clone().zip(chain.nodes.drain(..)) {
            cost += u64::from(node.micros);
            self.node_micros[slot].1 = node.micros;
            self.slots[slot].node = Some(node);
        }
        cost
    }

    fn finish_chain(&mut self, id: usize) {
        if let Some(window) = self.wave_windows.get_mut(self.chains[id].wave) {
            window.1 = Some(Instant::now());
        }
        let cost = self.restore_chain(id);
        let chain = &mut self.chains[id];
        chain.cost = (chain.cost + cost * 3) / 4;
        for i in 0..chain.successors.len() {
            let next = self.chains[id].successors[i];
            self.chains[next].pending -= 1;
            if self.chains[next].pending == 0 {
                self.ready.push_back(next);
            }
        }
    }
    /// Every kernel's snapshot, or the first node that could not write one.
    fn snapshot_states(
        &self,
        sample_rate: u32,
    ) -> Result<BTreeMap<NodeId, Vec<u8>>, (NodeId, SnapshotError)> {
        let mut states = BTreeMap::new();
        for node in self.nodes() {
            let k = &node.kernel;
            let mut buf = vec![0; k.snapshot_byte_len()];
            let n = k
                .write_snapshot(sample_rate, &mut buf)
                .map_err(|error| (node.id, error))?;
            buf.truncate(n);
            states.insert(node.id, buf);
        }
        Ok(states)
    }
    pub fn save_checkpoints(&self, sample_rate: u32) -> Result<GraphCheckpoint, GraphError> {
        self.check_usable()?;
        let states = self
            .snapshot_states(sample_rate)
            .map_err(|(_, error)| GraphError::KernelSnapshot(error))?;
        let mut frozen = BTreeMap::new();
        for node in self.nodes() {
            if node.frozen.is_some() || node.needs_reset {
                frozen.insert(node.id, (node.frozen.clone(), node.needs_reset));
            }
        }
        Ok(GraphCheckpoint {
            input_digests: self.graph.input_digests.clone(),
            rate: sample_rate,
            states,
            frozen,
            delays: self.delays.clone(),
            taps: self
                .slots
                .iter()
                .map(|slot| slot.align.as_ref().map(|tap| tap.delay.clone()))
                .collect(),
            aligned_next: self.aligned_next,
            origin: self.origin,
            edges: self.graph.edges.clone(),
            nodes: self.graph.nodes.clone(),
        })
    }
    pub fn restore_checkpoints(
        &mut self,
        sample_rate: u32,
        checkpoint: &GraphCheckpoint,
    ) -> Result<(), GraphError> {
        self.restore_checked(sample_rate, checkpoint)
            .map_err(|error| match error {
                Restore::Graph(error) => error,
                Restore::Mismatch => SnapshotError::CorruptPayload.into(),
                Restore::Kernel(_, error) => error.into(),
            })
    }
    fn restore_checked(
        &mut self,
        sample_rate: u32,
        checkpoint: &GraphCheckpoint,
    ) -> Result<(), Restore> {
        self.check_usable().map_err(Restore::Graph)?;
        if checkpoint.rate != sample_rate {
            return Err(Restore::Graph(
                SnapshotError::SampleRateMismatch {
                    expected: sample_rate,
                    found: checkpoint.rate,
                }
                .into(),
            ));
        }
        if checkpoint.input_digests != self.graph.input_digests
            || checkpoint.edges != self.graph.edges
            || checkpoint.nodes != self.graph.nodes
            || checkpoint.states.keys().ne(self.indices.keys())
            || checkpoint.delays.len() != self.delays.len()
            || checkpoint
                .delays
                .iter()
                .zip(&self.delays)
                .any(|(saved, live)| saved.ring.len() != live.ring.len())
            || checkpoint.taps.len() != self.slots.len()
            || checkpoint
                .taps
                .iter()
                .zip(&self.slots)
                .any(|(saved, slot)| {
                    saved.as_ref().map(|delay| delay.ring.len())
                        != slot.align.as_ref().map(|tap| tap.delay.ring.len())
                })
        {
            return Err(Restore::Mismatch);
        }
        let backup = self
            .snapshot_states(sample_rate)
            .map_err(|(node, error)| Restore::Kernel(node, error))?;
        for i in 0..self.slots.len() {
            let Some(node) = self.slots[i].node.as_mut() else {
                continue;
            };
            if let Err(err) = node
                .kernel
                .read_snapshot(sample_rate, &checkpoint.states[&node.id])
            {
                let failed = node.id;
                for node in self.slots[..=i].iter_mut().filter_map(|s| s.node.as_mut()) {
                    node.kernel
                        .read_snapshot(sample_rate, &backup[&node.id])
                        .map_err(|error| Restore::Kernel(node.id, error))?;
                }
                return Err(Restore::Kernel(failed, err));
            }
        }
        for (slot, saved) in self.slots.iter_mut().zip(&checkpoint.taps) {
            if let (Some(tap), Some(saved)) = (slot.align.as_mut(), saved) {
                tap.delay.clone_from(saved);
            }
            if let Some(node) = slot.node.as_mut() {
                (node.frozen, node.needs_reset) =
                    checkpoint.frozen.get(&node.id).cloned().unwrap_or_default();
                node.silent = false;
            }
        }
        self.update_frozen_routes();
        self.delays.clone_from(&checkpoint.delays);
        self.aligned_next = checkpoint.aligned_next;
        self.origin = checkpoint.origin;
        self.live_next = None;
        Ok(())
    }

    /// Offline render of timeline frames `start_frame..start_frame + frames`.
    ///
    /// Panics if rendering fails; [`Self::try_render`] returns the error.
    pub fn render(
        &mut self,
        spine: &FormSpine,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        events: impl FnMut(NodeId, TransportSlice) -> Vec<GestureEvent>,
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    ) -> StereoBuffer {
        expect_rendered(self.try_render(spine, sample_rate, start_frame, frames, events, stems))
    }
    /// See [`Self::try_render_with_events_and_nodes`].
    pub fn try_render(
        &mut self,
        spine: &FormSpine,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        mut events: impl FnMut(NodeId, TransportSlice) -> Vec<GestureEvent>,
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    ) -> Result<StereoBuffer, GraphError> {
        self.try_render_with_events(
            &TempoMap::new(spine),
            sample_rate,
            start_frame,
            frames,
            |id, t, out| out.extend(events(id, t)),
            stems,
        )
    }
    /// Panics if rendering fails; [`Self::try_render_with_events`] returns the error.
    pub fn render_with_events(
        &mut self,
        spine: &impl TransportClock,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        events: impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    ) -> StereoBuffer {
        expect_rendered(self.try_render_with_events(
            spine,
            sample_rate,
            start_frame,
            frames,
            events,
            stems,
        ))
    }
    /// See [`Self::try_render_with_events_and_nodes`].
    pub fn try_render_with_events(
        &mut self,
        spine: &impl TransportClock,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        events: impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    ) -> Result<StereoBuffer, GraphError> {
        self.try_render_with_events_and_nodes(
            spine,
            sample_rate,
            start_frame,
            frames,
            events,
            stems,
            None,
        )
    }

    /// Panics if rendering fails; [`Self::try_render_with_events_and_nodes`]
    /// returns the error.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_events_and_nodes(
        &mut self,
        spine: &impl TransportClock,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        events: impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
        node_captures: Option<&mut BTreeMap<NodeId, StereoBuffer>>,
    ) -> StereoBuffer {
        expect_rendered(self.try_render_with_events_and_nodes(
            spine,
            sample_rate,
            start_frame,
            frames,
            events,
            stems,
            node_captures,
        ))
    }

    /// Offline render of timeline frames `start_frame..start_frame + frames`.
    ///
    /// The returned master, every stem and every node capture are aligned to
    /// the timeline: frame `i` of each is timeline frame `start_frame + i`
    /// with all path latency removed, and the graph is processed far enough
    /// past the end that nothing is cut short. A call that starts where the
    /// previous offline call ended continues it seamlessly. Any other start
    /// begins a new stream at `start_frame`: kernels and edge delays keep
    /// whatever state they have (call [`Self::reset_all`] for a cold start),
    /// and nodes behind latency idle until the stream's first frame reaches
    /// them.
    ///
    /// `events` is asked, per node, for the events of a transport slice. A
    /// node behind latency is asked about the slice its input audio belongs
    /// to, so slices differ between nodes and the first slice of a stream may
    /// be shorter than a block. Returned sample offsets are relative to the
    /// slice it was given.
    ///
    /// Errors: a panicking kernel or lost worker, a non-finite sample on any
    /// returned output, or a kernel latency change in mid-stream.
    #[allow(clippy::too_many_arguments)]
    pub fn try_render_with_events_and_nodes(
        &mut self,
        spine: &impl TransportClock,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        mut events: impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
        node_captures: Option<&mut BTreeMap<NodeId, StereoBuffer>>,
    ) -> Result<StereoBuffer, GraphError> {
        self.clear_live_overrides();
        if frames == 0 {
            return Ok(Default::default());
        }
        if self.open_stream(start_frame)? {
            self.prime(spine, sample_rate, start_frame, &mut events)?;
        }
        self.render_aligned(
            spine,
            sample_rate,
            start_frame,
            frames,
            &mut events,
            stems,
            node_captures,
        )
    }

    fn clear_live_overrides(&mut self) {
        for slot in &mut self.slots {
            for input in &mut slot.inputs {
                input.audible = true;
            }
            if let Some(node) = slot.node.as_mut() {
                node.mix = None;
                node.chain_gain = slot.inputs.first().map_or(1., |e| e.gain);
            }
        }
        self.snap_levels();
    }

    /// Puts every gliding level at its target: a new stream has nothing to glide from.
    fn snap_levels(&mut self) {
        for slot in &mut self.slots {
            for input in &mut slot.inputs {
                input
                    .level
                    .snap(if input.audible { input.gain } else { 0. });
            }
            if let Some(node) = slot.node.as_mut() {
                node.chain_level.snap(node.chain_gain);
                node.snap_mix = true;
                if node.mix.is_none() {
                    node.mix_level = [Level::new(1.); 2];
                }
            }
        }
    }

    /// Prepares an offline call at timeline frame `start`. Returns whether it
    /// begins a new stream, which the caller must then prime.
    fn open_stream(&mut self, start: u64) -> Result<bool, GraphError> {
        self.check_usable()?;
        let continues = self.aligned_next == Some(start);
        if let Some(change) = self.refresh_latency()
            && continues
        {
            return Err(GraphError::LatencyChanged(change));
        }
        if self.aligned_next == Some(start) {
            return Ok(false);
        }
        self.origin = start;
        self.live_next = None;
        for slot in &mut self.slots {
            if let Some(tap) = slot.align.as_mut() {
                tap.delay.clear();
            }
        }
        Ok(true)
    }

    /// One offline block at processing position `step`.
    fn offline_block<C: TransportClock>(
        &mut self,
        clock: &C,
        rate: u32,
        step: u64,
        frames: usize,
        events: &mut impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
    ) -> Result<(), GraphError> {
        self.process_block(clock, rate, step, frames, true, events)?;
        for slot in &mut self.slots {
            slot.advance_tap(frames);
        }
        if self.take_latency_notices()
            && let Some(change) = self.refresh_latency()
        {
            return Err(GraphError::LatencyChanged(change));
        }
        Ok(())
    }

    /// Processes the graph's total latency from the stream origin and throws
    /// the output away. Afterwards every aligned tap is about to produce the
    /// origin frame.
    fn prime<C: TransportClock>(
        &mut self,
        clock: &C,
        rate: u32,
        start: u64,
        events: &mut impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
    ) -> Result<(), GraphError> {
        let total = self.total_latency;
        let block = self.block_frames as u64;
        let mut done = 0;
        while done < total {
            let n = (total - done).min(block) as usize;
            self.offline_block(clock, rate, start.saturating_add(done), n, events)?;
            done += n as u64;
        }
        Ok(())
    }

    /// Renders a primed or continuing stream.
    #[allow(clippy::too_many_arguments)]
    fn render_aligned<C: TransportClock>(
        &mut self,
        clock: &C,
        rate: u32,
        start: u64,
        frames: usize,
        events: &mut impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
        node_captures: Option<&mut BTreeMap<NodeId, StereoBuffer>>,
    ) -> Result<StereoBuffer, GraphError> {
        self.aligned_next = None;
        let mut sinks = Vec::new();
        if let Some(stems) = stems {
            for name in self.tracks.keys() {
                stems.entry(name.clone()).or_default();
            }
            for (name, buf) in stems {
                if let Some(&slot) = self.tracks.get(name) {
                    sinks.push((slot, Sink::Stem(name.as_str()), buf));
                }
            }
        }
        if let Some(captures) = node_captures {
            for (&id, buf) in captures {
                if let Some(&slot) = self.indices.get(&id) {
                    sinks.push((slot, Sink::Node(id), buf));
                }
            }
        }
        for (_, _, buf) in &mut sinks {
            buf.0.reserve(frames);
            buf.1.reserve(frames);
        }
        let mut master = (Vec::with_capacity(frames), Vec::with_capacity(frames));
        let lead = self.total_latency;
        let block = self.block_frames;
        for offset in (0..frames).step_by(block) {
            let n = (frames - offset).min(block);
            let frame = start.saturating_add(offset as u64);
            self.offline_block(clock, rate, frame.saturating_add(lead), n, events)?;
            match self.master.map(|slot| self.slots[slot].aligned()) {
                Some(Some(block)) => {
                    if let Some((at, channel)) = append(&mut master, block, n) {
                        return Err(self.non_finite(
                            GraphOutput::Master,
                            frame + at as u64,
                            channel,
                            n,
                        ));
                    }
                }
                Some(None) => return Err(GraphError::WorkerLost),
                None => {
                    master.0.resize(offset + n, 0.);
                    master.1.resize(offset + n, 0.);
                }
            }
            for (slot, sink, buf) in &mut sinks {
                let Some(block) = self.slots[*slot].aligned() else {
                    return Err(GraphError::WorkerLost);
                };
                if let Some((at, channel)) = append(buf, block, n) {
                    let output = match sink {
                        Sink::Stem(name) => GraphOutput::Stem((*name).to_owned()),
                        Sink::Node(id) => GraphOutput::Node(*id),
                    };
                    return Err(self.non_finite(output, frame + at as u64, channel, n));
                }
            }
        }
        self.aligned_next = Some(start.saturating_add(frames as u64));
        self.live_next = None;
        Ok(master)
    }

    /// Names the earliest node, in processing order, whose own output of the
    /// last block is not finite.
    fn non_finite(&self, output: GraphOutput, frame: u64, channel: u8, n: usize) -> GraphError {
        let source = self.event_order.iter().find_map(|&i| {
            let node = self.slots[i].node.as_ref()?;
            first_non_finite(&node.output, n).map(|_| node.id)
        });
        GraphError::NonFiniteOutput {
            output,
            frame,
            channel,
            source,
        }
    }

    /// Reset all kernels and delay compensation lines to a clean initial state.
    /// A kernel may report a different latency after a reset (for instance at
    /// a new sample rate), so compensation is refreshed as well.
    pub fn reset_all(&mut self, sample_rate: u32) {
        for node in self.nodes_mut() {
            node.kernel.reset(sample_rate);
            node.silent = false;
        }
        for delay in &mut self.delays {
            delay.clear();
        }
        for slot in &mut self.slots {
            if let Some(tap) = slot.align.as_mut() {
                tap.delay.clear();
            }
        }
        self.aligned_next = None;
        self.live_next = None;
        self.desynced = false;
        self.snap_levels();
        self.refresh_latency();
    }

    /// Reset a single kernel node by `NodeId` (e.g. when silencing a track's compiled score
    /// mid-playback while keeping its instrument & FX live for noodling).
    pub fn reset_node(&mut self, node_id: NodeId, sample_rate: u32) {
        if let Some(node) = self.nodes_mut().find(|node| node.id == node_id) {
            node.kernel.reset(sample_rate);
            node.silent = false;
        }
    }

    /// Panics if a kernel panics or a worker is lost;
    /// [`Self::try_render_block_live`] returns the error.
    #[allow(clippy::too_many_arguments)]
    pub fn render_block_live(
        &mut self,
        spine: &impl TransportClock,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        events: impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        mix_overrides: &BTreeMap<NodeId, LiveMixOverride>,
        strip_nodes: &[NodeId],
        out_l: &mut [f32],
        out_r: &mut [f32],
        strip_peaks_l: &mut [f32],
        strip_peaks_r: &mut [f32],
    ) -> (f32, f32) {
        expect_rendered(self.try_render_block_live(
            spine,
            sample_rate,
            start_frame,
            frames,
            events,
            mix_overrides,
            strip_nodes,
            out_l,
            out_r,
            strip_peaks_l,
            strip_peaks_r,
        ))
    }

    /// Render a single live block (in chunks of the block size) directly into pre-allocated
    /// stereo output slices, applying real-time mute/solo/gain/pan overrides and computing
    /// per-strip and master peak levels with zero output `Vec` allocations.
    ///
    /// Live output is not latency-trimmed: it trails the transport position by
    /// [`Self::total_latency_frames`]. A kernel latency change is absorbed by
    /// recompensating before the next block. Fails only when a kernel panics
    /// or a worker is lost; the output slices are silent from the failed block on.
    #[allow(clippy::too_many_arguments)]
    pub fn try_render_block_live(
        &mut self,
        spine: &impl TransportClock,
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
    ) -> Result<(f32, f32), GraphError> {
        let total = frames.min(out_l.len()).min(out_r.len());
        out_l[..total].fill(0.0);
        out_r[..total].fill(0.0);
        for p in strip_peaks_l.iter_mut() {
            *p = 0.0;
        }
        for p in strip_peaks_r.iter_mut() {
            *p = 0.0;
        }
        self.check_usable()?;
        let mut master_peak_l = 0.0_f32;
        let mut master_peak_r = 0.0_f32;
        for node in self.nodes_mut() {
            node.mix = None;
        }
        for (id, mix) in mix_overrides {
            if let Some(&i) = self.indices.get(id)
                && let Some(node) = self.slots[i].node.as_mut()
            {
                node.mix = Some(*mix);
            }
        }
        if self.live_next != Some(start_frame) {
            // A live stream (re)starts: pick up latency changes made since.
            self.refresh_latency();
            self.origin = start_frame;
            self.snap_levels();
        }
        self.aligned_next = None;
        self.live_next = None;
        let compensate_events = self.live_event_compensation;
        let block = self.block_frames;
        for offset in (0..total).step_by(block) {
            let n = (total - offset).min(block);
            self.process_block(
                spine,
                sample_rate,
                start_frame.saturating_add(offset as u64),
                n,
                compensate_events,
                &mut events,
            )?;
            if self.take_latency_notices() {
                self.refresh_latency();
            }
            let meter_count = strip_nodes
                .len()
                .min(strip_peaks_l.len())
                .min(strip_peaks_r.len());
            for si in 0..meter_count {
                if let Some(&slot) = self.indices.get(&strip_nodes[si])
                    && let Some(node) = self.slots[slot].node.as_ref()
                {
                    let [bl, br] = &node.output;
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
                && let Some(node) = self.slots[id].node.as_ref()
            {
                let [ml, mr] = &node.output;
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
        self.live_next = Some(start_frame.saturating_add(total as u64));
        Ok((master_peak_l, master_peak_r))
    }
}

/// For kernel-running threads owned by other modules of this crate.
pub(crate) fn enable_denormal_flush_for_thread() {
    denormal::enable_for_thread();
}

fn expect_rendered<T>(result: Result<T, GraphError>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("graph render failed: {error:?}"),
    }
}

/// Appends `n` frames and reports the first non-finite sample among them.
fn append(target: &mut StereoBuffer, source: &Block, n: usize) -> Option<(usize, u8)> {
    target.0.extend_from_slice(&source[0][..n]);
    target.1.extend_from_slice(&source[1][..n]);
    first_non_finite(source, n)
}

/// Frame and channel of the earliest NaN or infinite sample in a block.
fn first_non_finite(block: &Block, n: usize) -> Option<(usize, u8)> {
    let mut found: Option<(usize, u8)> = None;
    for (channel, samples) in block.iter().enumerate() {
        if let Some(at) = samples[..n].iter().position(|x| !x.is_finite())
            && found.is_none_or(|(first, _)| at < first)
        {
            found = Some((at, channel as u8));
        }
    }
    found
}

#[cfg(test)]
mod live_tests;
