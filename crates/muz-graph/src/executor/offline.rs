//! Bounded offline pipeline. Each chain advances in transport order. A successor
//! can consume an earlier batch while its predecessor computes the next one.
use super::*;
use muz_perform::GestureSchedule;

const BATCH: usize = 32;
type AudioBatch = Arc<Vec<Block>>;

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

impl GraphExecutor {
    pub fn render_scheduled(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        start: u64,
        frames: usize,
    ) -> StereoBuffer {
        if let Some(audio) = self.pipeline(schedule, rate, start, frames) {
            return audio;
        }
        self.render_with_events(
            &schedule.tempo,
            rate,
            start,
            frames,
            schedule.render_events(),
            None,
        )
    }

    fn pipeline(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        start: u64,
        frames: usize,
    ) -> Option<StereoBuffer> {
        let master = self.master?;
        if frames < BLOCK * BATCH * 4
            || self.chains.len() < 2
            || self.workers.is_empty()
            || self.slots.iter().any(|s| !s.needed)
        {
            return None;
        }
        // Offline batches amortize dispatch, so an expensive source and its
        // inserts can overlap across consecutive batches on different cores.
        let cores = thread::available_parallelism().map_or(1, usize::from);
        if self.chains.len() > cores.saturating_mul(2) {
            return None;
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
            .saturating_mul(BATCH * std::mem::size_of::<Block>());
        let depth = ((192 << 20) / bytes_per_round).clamp(2, 64);
        let mut delays: Vec<_> = self.delays.iter_mut().map(Some).collect();
        for (dst, slots) in ranges.iter().enumerate() {
            for input in &self.slots[slots.start].inputs {
                let (send, receive) = mpsc::sync_channel(depth);
                ports[owner[input.slot]].sends.push(send);
                ports[dst].inputs.push(Inlet {
                    receive,
                    gain: input.gain,
                    side: input.side,
                    delay: delays[input.delay].take().unwrap(),
                });
            }
        }
        let rendered = thread::scope(|scope| {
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
                        receive.recv().ok()?;
                        run_chain(nodes, ports, schedule, rate, start, frames, master_slot)
                    })
                    .ok()?;
                starts.push(send);
                threads.push(worker);
            }
            for signal in starts {
                signal.send(()).unwrap();
            }
            let mut result = None;
            for worker in threads {
                if let Some(audio) = worker.join().unwrap() {
                    result = Some(audio);
                }
            }
            result
        });
        if rendered.is_some() {
            for (slot, timing) in self.slots.iter().zip(&mut self.node_micros) {
                timing.1 = slot.node.as_ref().unwrap().micros;
            }
        }
        rendered
    }
}

fn run_chain(
    slots: &mut [Slot],
    mut ports: Ports<'_>,
    schedule: &GestureSchedule,
    rate: u32,
    start: u64,
    frames: usize,
    master_slot: Option<usize>,
) -> Option<StereoBuffer> {
    let mut master = master_slot.map(|_| (Vec::with_capacity(frames), Vec::with_capacity(frames)));
    let start_time = Instant::now();
    let mut wait = std::time::Duration::ZERO;
    let mut incoming = Vec::with_capacity(ports.inputs.len());
    let mut emit = schedule.render_events();
    for slot in slots.iter_mut() {
        slot.node.as_mut().unwrap().mix = None;
    }
    for base in (0..frames).step_by(BLOCK * BATCH) {
        let receive_start = Instant::now();
        incoming.clear();
        for inlet in &ports.inputs {
            incoming.push(inlet.receive.recv().unwrap());
        }
        wait += receive_start.elapsed();
        let length = (frames - base).min(BLOCK * BATCH);
        let mut output = Vec::with_capacity(if ports.sends.is_empty() {
            0
        } else {
            length.div_ceil(BLOCK)
        });
        for (b, offset) in (0..length).step_by(BLOCK).enumerate() {
            let n = (length - offset).min(BLOCK);
            let t =
                schedule
                    .tempo
                    .block(rate, start.saturating_add((base + offset) as u64), n as u32);
            for i in 0..slots.len() {
                let (prior, rest) = slots.split_at_mut(i);
                let node = rest[0].node.as_mut().unwrap();
                if let Some(source) = prior.last() {
                    node.route_previous(&source.node.as_ref().unwrap().output, n);
                } else {
                    node.clear_inputs(n);
                    for (inlet, buffers) in ports.inputs.iter_mut().zip(&incoming) {
                        let dest = if inlet.side {
                            &mut node.side
                        } else {
                            &mut node.main
                        };
                        inlet.delay.mix(&buffers[b], dest, n, inlet.gain);
                    }
                }
                node.events.clear();
                emit(node.kernel.node_id(), t, &mut node.events);
                node.process(t, rate);
                if master_slot == Some(i) {
                    append(master.as_mut().unwrap(), &node.output, n);
                }
            }
            if !ports.sends.is_empty() {
                output.push(slots.last().unwrap().node.as_ref().unwrap().output);
            }
        }
        if !ports.sends.is_empty() {
            let send_start = Instant::now();
            let batch = Arc::new(output);
            for send in &ports.sends {
                send.send(batch.clone()).unwrap();
            }
            wait += send_start.elapsed();
        }
    }
    slots[0].offline_elapsed += start_time.elapsed();
    slots[0].offline_wait += wait;
    master
}
