use super::*;
use muz_perform::{TempoMap, TransportClock};
use muz_rt::AudioBlock;
use muz_types::{GestureEvent, TransportSlice};
use std::{
    sync::{Arc, mpsc},
    thread,
    time::Instant,
};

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
    frozen: BTreeMap<NodeId, (Option<Arc<StereoBuffer>>, bool)>,
    delays: Vec<Delay>,
    edges: Vec<AudioEdge>,
    nodes: BTreeMap<NodeId, GraphNode>,
}
struct NodeBlock {
    kernel: Box<dyn AudioKernel>,
    main: Block,
    side: Block,
    output: Block,
    has_side: bool,
    events: Vec<GestureEvent>,
    mix: Option<LiveMixOverride>,
    frozen: Option<Arc<StereoBuffer>>,
    needs_reset: bool,
    micros: u32,
}

impl NodeBlock {
    fn process(&mut self, t: TransportSlice, rate: u32) {
        let time = Instant::now();
        let n = t.frames as usize;
        let [l, r] = &mut self.output;
        l[..n].fill(0.);
        r[..n].fill(0.);
        if self.needs_reset && self.frozen.is_none() {
            self.kernel.reset(rate);
            self.needs_reset = false;
        }
        if let Some(stem) = &self.frozen {
            self.needs_reset = true;
            for (out, source) in [(l.as_mut_slice(), &stem.0), (r.as_mut_slice(), &stem.1)] {
                if let Ok(start) = usize::try_from(t.start_frame)
                    && let Some(input) = source.get(start..)
                {
                    let len = input.len().min(n);
                    out[..len].copy_from_slice(&input[..len]);
                }
            }
        } else {
            let side = [&self.side[0][..n], &self.side[1][..n]];
            self.kernel.process(
                t,
                &self.events,
                &mut AudioBlock {
                    inputs: &[&self.main[0][..n], &self.main[1][..n]],
                    sidechain: if self.has_side { &side } else { &[] },
                    outputs: &mut [&mut l[..n], &mut r[..n]],
                    frames: n,
                    sample_rate: rate,
                },
            );
        }
        if let Some(mix) = self.mix {
            if mix.audible {
                let pan = mix.pan.clamp(-1., 1.);
                let left = mix.gain_scale * (1. - pan.max(0.));
                let right = mix.gain_scale * (1. + pan.min(0.));
                for i in 0..n {
                    l[i] *= left;
                    r[i] *= right;
                }
            } else {
                l[..n].fill(0.);
                r[..n].fill(0.);
            }
        }
        self.micros = time.elapsed().as_micros().min(u32::MAX.into()) as u32;
    }
}

// A worker owns its node exclusively until it returns it at the wave boundary.
type Job = (Box<NodeBlock>, TransportSlice, u32);
struct Worker {
    send: mpsc::SyncSender<Job>,
    done: mpsc::Receiver<Box<NodeBlock>>,
}
impl Worker {
    fn new(capacity: usize) -> Option<Self> {
        let (send, recv) = mpsc::sync_channel::<Job>(capacity);
        let (result, done) = mpsc::sync_channel(capacity);
        thread::Builder::new()
            .name("mz-dsp".into())
            .spawn(move || {
                while let Ok((mut node, t, rate)) = recv.recv() {
                    node.process(t, rate);
                    if result.send(node).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { send, done })
    }
}

struct Input {
    slot: usize,
    delay: usize,
    gain: f32,
    side: bool,
}
struct Slot {
    node: Option<Box<NodeBlock>>,
    inputs: Vec<Input>,
    needed: bool,
    tap: bool,
    worker: Option<usize>,
}
pub struct GraphExecutor {
    graph: CompiledGraph,
    slots: Vec<Slot>,
    indices: BTreeMap<NodeId, usize>,
    wave_ends: Vec<usize>,
    workers: Vec<Worker>,
    delays: Vec<Delay>,
    master: Option<usize>,
    tracks: BTreeMap<String, usize>,
    node_micros: Vec<(NodeId, u32)>,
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
        let ids: Vec<_> = graph.waves.iter().flatten().copied().collect();
        let indices: BTreeMap<_, _> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        let pinned: std::collections::BTreeSet<_> = topology
            .devices
            .iter()
            .filter(|d| {
                d.spec.category == DeviceCategory::ExternalPlugin
                    || d.plugin_bundle_id.as_deref().is_some_and(|s| !s.is_empty())
                    || d.spec.type_id == "plugin"
                    || d.spec.type_id.starts_with("plugin.")
            })
            .map(|d| d.node_id)
            .collect();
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
        let width = graph.waves.iter().map(Vec::len).max().unwrap_or(0);
        let cores = thread::available_parallelism().map_or(1, usize::from);
        let workers: Vec<_> = (1..width.min(cores).min(16))
            .filter_map(|_| Worker::new(width))
            .collect();
        let mut kernels = kernels;
        let mut slots = Vec::new();
        let mut wave_ends = Vec::new();
        for wave in &graph.waves {
            for (i, &id) in wave.iter().enumerate() {
                let inputs: Vec<_> = graph.incoming[&id]
                    .iter()
                    .map(|&ei| {
                        let edge = &graph.edges[ei];
                        Input {
                            slot: indices[&edge.from],
                            delay: ei,
                            gain: 10f32.powf(edge.gain_db / 20.),
                            side: edge.is_sidechain,
                        }
                    })
                    .collect();
                let lane = i % (workers.len() + 1);
                let worker = (wave.len() > 1 && lane < workers.len() && !pinned.contains(&id))
                    .then_some(lane);
                slots.push(Slot {
                    node: Some(Box::new(NodeBlock {
                        kernel: kernels.remove(&id).unwrap(),
                        main: [[0.; BLOCK]; 2],
                        side: [[0.; BLOCK]; 2],
                        output: [[0.; BLOCK]; 2],
                        has_side: inputs.iter().any(|e| e.side),
                        events: Vec::new(),
                        mix: None,
                        frozen: None,
                        needs_reset: false,
                        micros: 0,
                    })),
                    inputs,
                    worker,
                    needed: true,
                    tap: taps.contains(&id) || !consumers.contains(&id),
                });
            }
            wave_ends.push(slots.len());
        }
        Ok(Self {
            master: master.map(|id| indices[&id]),
            tracks: tracks
                .into_iter()
                .map(|(name, id)| (name, indices[&id]))
                .collect(),
            graph,
            delays,
            slots,
            indices,
            wave_ends,
            workers,
            node_micros: ids.into_iter().map(|id| (id, 0)).collect(),
        })
    }

    pub fn node_micros(&self) -> &[(NodeId, u32)] {
        &self.node_micros
    }
    pub fn reserve_gestures(&mut self, schedule: &muz_perform::GestureSchedule) {
        for slot in &mut self.slots {
            let node = slot.node.as_mut().unwrap();
            node.events
                .reserve(schedule.block_capacity(node.kernel.node_id(), BLOCK as u32));
        }
    }
    fn update_frozen_routes(&mut self) {
        for slot in &mut self.slots {
            slot.needed = slot.tap;
        }
        for i in (0..self.slots.len()).rev() {
            let (prior, rest) = self.slots.split_at_mut(i);
            let slot = &mut rest[0];
            if !slot.needed {
                let node = slot.node.as_mut().unwrap();
                node.output = [[0.; BLOCK]; 2];
                node.needs_reset = true;
            }
            if slot.needed && slot.node.as_ref().unwrap().frozen.is_none() {
                for edge in &slot.inputs {
                    prior[edge.slot].needed = true;
                }
            }
        }
    }
    /// Replace the node output before live mix overrides. PCM frame zero is transport frame zero.
    pub fn set_frozen_stem(&mut self, id: NodeId, stem: Arc<StereoBuffer>) {
        if let Some(&i) = self.indices.get(&id) {
            self.slots[i].node.as_mut().unwrap().frozen = Some(stem);
            self.update_frozen_routes();
        }
    }
    pub fn clear_frozen_stem(&mut self, id: NodeId) {
        if let Some(&i) = self.indices.get(&id) {
            self.slots[i].node.as_mut().unwrap().frozen = None;
            self.update_frozen_routes();
        }
    }

    fn process_block(
        &mut self,
        t: TransportSlice,
        rate: u32,
        events: &mut impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
    ) {
        let n = t.frames as usize;
        let mut start = 0;
        for &end in &self.wave_ends {
            let (ready, rest) = self.slots.split_at_mut(start);
            let wave = &mut rest[..end - start];
            for slot in wave.iter_mut().filter(|s| s.needed) {
                let node = slot.node.as_mut().unwrap();
                node.main[0][..n].fill(0.);
                node.main[1][..n].fill(0.);
                if node.has_side {
                    node.side[0][..n].fill(0.);
                    node.side[1][..n].fill(0.);
                }
                for input in &slot.inputs {
                    let src = &ready[input.slot].node.as_ref().unwrap().output;
                    let dest = if input.side {
                        &mut node.side
                    } else {
                        &mut node.main
                    };
                    let delay = &mut self.delays[input.delay];
                    if delay.ring.is_empty() {
                        for ch in 0..2 {
                            for i in 0..n {
                                dest[ch][i] += input.gain * src[ch][i];
                            }
                        }
                    } else {
                        for i in 0..n {
                            let pair = delay.push([src[0][i], src[1][i]]);
                            for ch in 0..2 {
                                dest[ch][i] += input.gain * pair[ch];
                            }
                        }
                    }
                }
                node.events.clear();
                events(node.kernel.node_id(), t, &mut node.events);
                if let Some(w) = slot.worker {
                    self.workers[w]
                        .send
                        .send((slot.node.take().unwrap(), t, rate))
                        .unwrap();
                }
            }
            for slot in wave.iter_mut().filter(|s| s.needed && s.worker.is_none()) {
                slot.node.as_mut().unwrap().process(t, rate);
            }
            for (slot, timing) in wave.iter_mut().zip(&mut self.node_micros[start..end]) {
                if !slot.needed {
                    timing.1 = 0;
                    continue;
                }
                if let Some(w) = slot.worker {
                    slot.node = Some(self.workers[w].done.recv().unwrap());
                }
                timing.1 = slot.node.as_ref().unwrap().micros;
            }
            start = end;
        }
    }
    pub fn save_checkpoints(&self, sample_rate: u32) -> Result<GraphCheckpoint, GraphError> {
        let mut states = BTreeMap::new();
        let mut frozen = BTreeMap::new();
        for slot in &self.slots {
            let node = slot.node.as_ref().unwrap();
            let k = &node.kernel;
            if node.frozen.is_some() || node.needs_reset {
                frozen.insert(k.node_id(), (node.frozen.clone(), node.needs_reset));
            }
            let id = k.node_id();
            let mut buf = vec![0; k.snapshot_byte_len()];
            let n = k.write_snapshot(sample_rate, &mut buf)?;
            buf.truncate(n);
            states.insert(id, buf);
        }
        Ok(GraphCheckpoint {
            input_digests: self.graph.input_digests.clone(),
            rate: sample_rate,
            states,
            frozen,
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
            || checkpoint.states.keys().ne(self.indices.keys())
        {
            return Err(SnapshotError::CorruptPayload.into());
        }
        let backup = self.save_checkpoints(sample_rate)?;
        for i in 0..self.slots.len() {
            let k = &mut self.slots[i].node.as_mut().unwrap().kernel;
            if let Err(err) = k.read_snapshot(sample_rate, &checkpoint.states[&k.node_id()]) {
                for slot in &mut self.slots[..=i] {
                    let k = &mut slot.node.as_mut().unwrap().kernel;
                    k.read_snapshot(sample_rate, &backup.states[&k.node_id()])?;
                }
                return Err(err.into());
            }
        }
        for slot in &mut self.slots {
            let node = slot.node.as_mut().unwrap();
            (node.frozen, node.needs_reset) = checkpoint
                .frozen
                .get(&node.kernel.node_id())
                .cloned()
                .unwrap_or_default();
        }
        self.update_frozen_routes();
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
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    ) -> StereoBuffer {
        self.render_with_events(
            &TempoMap::new(spine),
            sample_rate,
            start_frame,
            frames,
            |id, t, out| out.extend(events(id, t)),
            stems,
        )
    }
    pub fn render_with_events(
        &mut self,
        spine: &impl TransportClock,
        sample_rate: u32,
        start_frame: u64,
        frames: usize,
        mut events: impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>),
        stems: Option<&mut BTreeMap<String, StereoBuffer>>,
    ) -> StereoBuffer {
        for slot in &mut self.slots {
            slot.node.as_mut().unwrap().mix = None;
        }
        let mut taps = Vec::new();
        if let Some(stems) = stems.filter(|_| frames > 0) {
            for name in self.tracks.keys() {
                stems.entry(name.clone()).or_default();
            }
            for (name, buf) in stems {
                if let Some(&slot) = self.tracks.get(name) {
                    buf.0.reserve(frames);
                    buf.1.reserve(frames);
                    taps.push((slot, buf));
                }
            }
        }
        let mut master = (Vec::with_capacity(frames), Vec::with_capacity(frames));
        for offset in (0..frames).step_by(BLOCK) {
            let n = (frames - offset).min(BLOCK);
            let transport = spine.block(
                sample_rate,
                start_frame.saturating_add(offset as u64),
                n as u32,
            );
            self.process_block(transport, sample_rate, &mut events);
            for (slot, buf) in &mut taps {
                append(buf, &self.slots[*slot].node.as_ref().unwrap().output, n);
            }
            if let Some(id) = self.master {
                append(
                    &mut master,
                    &self.slots[id].node.as_ref().unwrap().output,
                    n,
                );
            } else {
                master.0.resize(offset + n, 0.);
                master.1.resize(offset + n, 0.);
            }
        }
        master
    }

    /// Reset all kernels and delay compensation lines to a clean initial state.
    pub fn reset_all(&mut self, sample_rate: u32) {
        for slot in &mut self.slots {
            slot.node.as_mut().unwrap().kernel.reset(sample_rate);
        }
        for delay in &mut self.delays {
            delay.ring.fill([0.0; 2]);
            delay.cursor = 0;
        }
    }

    /// Render a single live block (up to 256 frames per chunk) directly into pre-allocated
    /// stereo output slices, applying real-time mute/solo/gain/pan overrides and computing
    /// per-strip and master peak levels with zero output `Vec` allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn render_block_live(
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
        for slot in &mut self.slots {
            slot.node.as_mut().unwrap().mix = None;
        }
        for (id, mix) in mix_overrides {
            if let Some(&i) = self.indices.get(id) {
                self.slots[i].node.as_mut().unwrap().mix = Some(*mix);
            }
        }
        for offset in (0..total).step_by(BLOCK) {
            let n = (total - offset).min(BLOCK);
            let transport = spine.block(
                sample_rate,
                start_frame.saturating_add(offset as u64),
                n as u32,
            );
            self.process_block(transport, sample_rate, &mut events);
            let meter_count = strip_nodes
                .len()
                .min(strip_peaks_l.len())
                .min(strip_peaks_r.len());
            for si in 0..meter_count {
                if let Some(&slot) = self.indices.get(&strip_nodes[si]) {
                    let [bl, br] = &self.slots[slot].node.as_ref().unwrap().output;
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

            if let Some(id) = self.master {
                let [ml, mr] = &self.slots[id].node.as_ref().unwrap().output;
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

        // A frozen strip uses absolute frames and keeps downstream meters and pan live.
        let pcm = Arc::new((vec![0.25; 300], vec![0.75; 300]));
        exec.set_frozen_stem(NodeId(1), pcm);
        let frozen_mix =
            BTreeMap::from([(NodeId(1), LiveMixOverride::from_db_delta(0., 1., true))]);
        exec.render_block_live(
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
        );
        assert_eq!(&out_l[..4], &[0.; 4]);
        assert_eq!(&out_r[..4], &[0.75, 0.75, 0., 0.]);
        assert_eq!(peaks_r[0], 0.75);
        exec.clear_frozen_stem(NodeId(1));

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
