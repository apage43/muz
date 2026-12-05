//! Bounded offline pipeline. Each chain advances in transport order. A successor
//! can consume an earlier batch while its predecessor computes the next one.
use super::*;
use muz_perform::GestureSchedule;
use std::cell::Cell;

const BATCH: usize = 32;
/// Up to `BATCH` consecutive blocks of one stage's output, concatenated.
type AudioBatch = Arc<Block>;

struct Inlet<'a> {
    receive: mpsc::Receiver<AudioBatch>,
    delay: &'a mut Delay,
    gain: f32,
    side: bool,
}

#[derive(Default)]
struct Ports<'a> {
    inputs: Vec<Inlet<'a>>,
    sends: Vec<mpsc::SyncSender<AudioBatch>>,
}

/// What every stage of one pipeline run shares.
#[derive(Clone, Copy)]
struct Run<'a> {
    schedule: &'a GestureSchedule,
    rate: u32,
    /// First timeline frame of the aligned output.
    start: u64,
    /// Total latency: processing runs this far ahead of the output.
    lead: u64,
    frames: usize,
    origin: u64,
    fresh: bool,
    /// The executor's block size.
    block: usize,
}

/// Why a stage stopped before the end.
enum StageError {
    Graph(GraphError),
    /// A neighbouring stage hung up first; that stage reports the cause.
    Disconnected,
}

/// Events of a scheduled render. On a new stream, a node's automation is
/// chased at the moment its timeline reaches the stream origin; a continuing
/// stream needs no chase.
pub(super) fn scheduled_events(
    schedule: &GestureSchedule,
    origin: u64,
    fresh: bool,
) -> impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>) + '_ {
    move |id, slice, out| {
        if fresh && origin != 0 && slice.start_frame == origin {
            schedule.append_initial_state(id, origin, out);
        }
        schedule.events_for_block(id, slice.start_frame, slice.frames, out);
    }
}

impl GraphExecutor {
    /// Panics if rendering fails; [`Self::try_render_scheduled`] returns the error.
    pub fn render_scheduled(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        start: u64,
        frames: usize,
    ) -> StereoBuffer {
        expect_rendered(self.try_render_scheduled(schedule, rate, start, frames))
    }

    /// Offline master render of timeline frames `start..start + frames`
    /// driven directly by a schedule, using the parallel pipeline when the
    /// graph and length suit it. Alignment, continuation and errors are those
    /// of [`Self::try_render_with_events_and_nodes`]; both paths produce the
    /// same samples.
    pub fn try_render_scheduled(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        start: u64,
        frames: usize,
    ) -> Result<StereoBuffer, GraphError> {
        self.clear_live_overrides();
        if frames == 0 {
            return Ok(Default::default());
        }
        let fresh = self.open_stream(start)?;
        let mut events = scheduled_events(schedule, self.origin, fresh);
        if fresh {
            self.prime(&schedule.tempo, rate, start, &mut events)?;
        }
        if let Some(audio) = self.pipeline(schedule, rate, start, frames, fresh)? {
            return Ok(audio);
        }
        self.render_aligned(
            &schedule.tempo,
            rate,
            start,
            frames,
            &mut events,
            None,
            None,
        )
    }

    /// `Ok(None)` means the pipeline does not apply or could not start, with
    /// no kernel or delay advanced.
    fn pipeline(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        start: u64,
        frames: usize,
        fresh: bool,
    ) -> Result<Option<StereoBuffer>, GraphError> {
        let Some(master) = self.master else {
            return Ok(None);
        };
        let block = self.block_frames;
        if frames < block * BATCH * 4
            || self.chains.len() < 2
            || self.workers.is_empty()
            || self.slots.iter().any(|s| !s.needed || s.node.is_none())
        {
            return Ok(None);
        }
        // Offline batches amortize dispatch, so an expensive source and its
        // inserts can overlap across consecutive batches on different cores.
        let cores = thread::available_parallelism().map_or(1, usize::from);
        if self.chains.len() > cores.saturating_mul(2) {
            return Ok(None);
        }
        let mut extra = cores.saturating_sub(self.chains.len());
        let mut ranges = Vec::with_capacity(self.chains.len() + extra);
        for chain in &self.chains {
            let mut from = chain.slots.start;
            for i in chain.slots.clone() {
                let dev = &self.graph.nodes[&self.node_micros[i].0];
                if extra > 0
                    && i + 1 < chain.slots.end
                    && (matches!(
                        dev.spec.category,
                        DeviceCategory::Instrument | DeviceCategory::ExternalPlugin
                    ) || dev.spec.type_id == "fx.rack")
                {
                    ranges.push(from..i + 1);
                    from = i + 1;
                    extra -= 1;
                }
            }
            ranges.push(from..chain.slots.end);
        }
        let mut owner = vec![0; self.slots.len()];
        let mut ports: Vec<_> = (0..ranges.len()).map(|_| Ports::default()).collect();
        for (id, slots) in ranges.iter().enumerate() {
            owner[slots.clone()].fill(id);
        }
        // Allow independent tracks to run ahead across alternating dense passages.
        // Bound queued PCM across the graph even when a producer feeds many sends.
        let bytes_per_round = self
            .graph
            .edges
            .len()
            .max(1)
            .saturating_mul(BATCH * block * 2 * std::mem::size_of::<f32>());
        let depth = ((192 << 20) / bytes_per_round).clamp(2, 64);
        let mut delays: Vec<_> = self.delays.iter_mut().map(Some).collect();
        for (dst, slots) in ranges.iter().enumerate() {
            for input in &self.slots[slots.start].inputs {
                let Some(delay) = delays[input.delay].take() else {
                    return Ok(None);
                };
                let (send, receive) = mpsc::sync_channel(depth);
                ports[owner[input.slot]].sends.push(send);
                ports[dst].inputs.push(Inlet {
                    receive,
                    gain: input.gain,
                    side: input.side,
                    delay,
                });
            }
        }
        let run = Run {
            schedule,
            rate,
            start,
            lead: self.total_latency,
            frames,
            origin: self.origin,
            fresh,
            block,
        };
        let results = thread::scope(|scope| {
            let mut slots = self.slots.as_mut_slice();
            let mut threads = Vec::with_capacity(ports.len());
            let mut starts = Vec::with_capacity(ports.len());
            for (range, ports) in ranges.into_iter().zip(ports) {
                let (nodes, tail) = slots.split_at_mut(range.len());
                slots = tail;
                let master_slot = range.contains(&master).then(|| master - range.start);
                // Start only after all threads exist so a spawn failure can fall back
                // without advancing any kernel or delay.
                let (send, receive) = mpsc::sync_channel(1);
                let worker = thread::Builder::new()
                    .name("mz-offline".into())
                    .spawn_scoped(scope, move || {
                        if receive.recv().is_err() {
                            return Ok(None);
                        }
                        denormal::enable_for_thread();
                        // A panic drops this stage's ports, which wakes every
                        // neighbour blocked on it; the slots stay in place.
                        let at = Cell::new(None);
                        catch_unwind(AssertUnwindSafe(|| {
                            run_chain(nodes, ports, run, master_slot, &at)
                        }))
                        .unwrap_or_else(|_| {
                            Err(StageError::Graph(match at.get() {
                                Some(node) => GraphError::KernelPanicked { node },
                                None => GraphError::WorkerLost,
                            }))
                        })
                    })
                    .ok()?;
                starts.push(send);
                threads.push(worker);
            }
            for signal in starts {
                // A stage that is gone reports itself when joined.
                let _ = signal.send(());
            }
            Some(
                threads
                    .into_iter()
                    .map(|worker| {
                        worker
                            .join()
                            .unwrap_or(Err(StageError::Graph(GraphError::WorkerLost)))
                    })
                    .collect::<Vec<_>>(),
            )
        });
        let Some(results) = results else {
            return Ok(None);
        };
        self.aligned_next = None;
        let mut audio = None;
        let mut error: Option<GraphError> = None;
        let mut disconnected = false;
        // Report the cause, not the stages that merely noticed it.
        let rank = |error: &GraphError| match error {
            GraphError::KernelPanicked { .. } => 0,
            GraphError::NonFiniteOutput { .. } => 1,
            GraphError::LatencyChanged(_) => 2,
            _ => 3,
        };
        for result in results {
            match result {
                Ok(Some(pcm)) => audio = Some(pcm),
                Ok(None) => {}
                Err(StageError::Disconnected) => disconnected = true,
                Err(StageError::Graph(found)) => {
                    if error.as_ref().is_none_or(|held| rank(&found) < rank(held)) {
                        error = Some(found);
                    }
                }
            }
        }
        if error.is_none() && (disconnected || audio.is_none()) {
            error = Some(GraphError::WorkerLost);
        }
        match error {
            None => {}
            // The stages stopped at different batches, so kernels and edge
            // delays no longer describe one position on the timeline.
            Some(GraphError::NonFiniteOutput {
                output,
                frame,
                channel,
                ..
            }) => {
                self.desynced = true;
                return Err(self.non_finite(output, frame, channel, self.block_frames));
            }
            Some(GraphError::LatencyChanged(change)) => {
                self.desynced = true;
                self.refresh_latency();
                return Err(GraphError::LatencyChanged(change));
            }
            Some(error) => {
                self.failed = Some(error.clone());
                return Err(error);
            }
        }
        for (slot, timing) in self.slots.iter().zip(&mut self.node_micros) {
            if let Some(node) = slot.node.as_ref() {
                timing.1 = node.micros;
            }
        }
        self.aligned_next = Some(start.saturating_add(frames as u64));
        self.live_next = None;
        Ok(audio)
    }
}

fn run_chain(
    slots: &mut [Slot],
    mut ports: Ports<'_>,
    run: Run<'_>,
    master_slot: Option<usize>,
    at: &Cell<Option<NodeId>>,
) -> Result<Option<StereoBuffer>, StageError> {
    let Run {
        schedule,
        rate,
        start,
        lead,
        frames,
        origin,
        fresh,
        block,
    } = run;
    let lost = || StageError::Graph(GraphError::WorkerLost);
    let mut master = master_slot.map(|_| (Vec::with_capacity(frames), Vec::with_capacity(frames)));
    let start_time = Instant::now();
    let mut wait = std::time::Duration::ZERO;
    let mut incoming = Vec::with_capacity(ports.inputs.len());
    let mut emit = scheduled_events(schedule, origin, fresh);
    for base in (0..frames).step_by(block * BATCH) {
        let receive_start = Instant::now();
        incoming.clear();
        for inlet in &ports.inputs {
            incoming.push(inlet.receive.recv().map_err(|_| StageError::Disconnected)?);
        }
        wait += receive_start.elapsed();
        let length = (frames - base).min(block * BATCH);
        let capacity = if ports.sends.is_empty() { 0 } else { length };
        let mut output: Block = [Vec::with_capacity(capacity), Vec::with_capacity(capacity)];
        for offset in (0..length).step_by(block) {
            let n = (length - offset).min(block);
            let frame = start.saturating_add((base + offset) as u64);
            let mut plan =
                BlockPlan::new(&schedule.tempo, rate, frame.saturating_add(lead), n, origin);
            for i in 0..slots.len() {
                let (prior, rest) = slots.split_at_mut(i);
                let slot = &mut rest[0];
                let node = slot.node.as_mut().ok_or_else(lost)?;
                if let Some(source) = prior.last() {
                    let source = source.node.as_ref().ok_or_else(lost)?;
                    node.route_previous(&source.output, n, rate);
                } else {
                    node.clear_inputs(n);
                    for (inlet, buffers) in ports.inputs.iter_mut().zip(&incoming) {
                        let dest = if inlet.side {
                            &mut node.side
                        } else {
                            &mut node.main
                        };
                        let batch = [
                            &buffers[0][offset..offset + n],
                            &buffers[1][offset..offset + n],
                        ];
                        inlet.delay.mix(batch, dest, n, inlet.gain);
                    }
                }
                node.events.clear();
                plan.apply(node, slot.arrival, slot.finish);
                if node.lead < n {
                    emit(node.id, node.slice, &mut node.events);
                    if !node.fader_params.is_empty() {
                        dezipper::glide_fader_steps(
                            &mut node.events,
                            &node.fader_params,
                            dezipper::ramp_frames(rate),
                            node.slice.start_frame,
                            origin,
                        );
                    }
                }
                at.set(Some(node.id));
                node.process(n, rate);
                at.set(None);
                if std::mem::take(&mut node.latency_changed) {
                    let latency = node.kernel.latency_frames();
                    if latency != node.latency {
                        return Err(StageError::Graph(GraphError::LatencyChanged(
                            LatencyChange {
                                node: node.id,
                                from_frames: node.latency,
                                to_frames: latency,
                            },
                        )));
                    }
                }
                slot.advance_tap(n);
                if master_slot == Some(i) {
                    let (Some(block), Some(master)) = (slot.aligned(), master.as_mut()) else {
                        return Err(lost());
                    };
                    if let Some((sample, channel)) = append(master, block, n) {
                        return Err(StageError::Graph(GraphError::NonFiniteOutput {
                            output: GraphOutput::Master,
                            frame: frame + sample as u64,
                            channel,
                            source: None,
                        }));
                    }
                }
            }
            if !ports.sends.is_empty() {
                let last = slots.last().and_then(|slot| slot.node.as_ref());
                let last = last.ok_or_else(lost)?;
                for (batch, channel) in output.iter_mut().zip(&last.output) {
                    batch.extend_from_slice(&channel[..n]);
                }
            }
        }
        if !ports.sends.is_empty() {
            let send_start = Instant::now();
            let batch = Arc::new(output);
            for send in &ports.sends {
                send.send(batch.clone())
                    .map_err(|_| StageError::Disconnected)?;
            }
            wait += send_start.elapsed();
        }
    }
    if let Some(first) = slots.first_mut() {
        first.offline_elapsed += start_time.elapsed();
        first.offline_wait += wait;
    }
    Ok(master)
}
