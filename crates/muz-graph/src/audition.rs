//! Session-local, pre-fader PCM for repeat auditions of opaque processors.
use super::*;
use muz_perform::GestureSchedule;
use muz_rt::{AudioBlock, ProcessStatus, SnapshotBlob};
use muz_types::{GestureEvent, TransportSlice};
use std::collections::BTreeSet;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

/// Cached PCM is recorded in blocks of up to this many frames on a grid of
/// this size. An executor with a different block size still renders
/// correctly through the cache; it just records less.
const BLOCK: usize = 256;
const BUDGET: usize = 512 << 20;

#[derive(Default)]
pub struct AuditionCache {
    // A mix change affects descendants, but the strip's own PCM is pre-fader.
    active: Arc<AtomicBool>,
    dependencies: Vec<Entry>,
}
struct Entry {
    id: NodeId,
    upstream: BTreeSet<NodeId>,
    generation: Arc<AtomicU64>,
    hits: Arc<AtomicU64>,
}

impl AuditionCache {
    /// Wraps every opaque processor in `kernels` (built and last reset at
    /// `sample_rate`) with a PCM cache covering up to `frames` frames.
    pub fn attach(
        topo: &SessionTopology,
        kernels: &mut BTreeMap<NodeId, Box<dyn AudioKernel>>,
        schedule: &GestureSchedule,
        frames: usize,
        sample_rate: u32,
    ) -> Self {
        let mut cache = Self::default();
        cache.set_transport_active(true);
        let ids: Vec<_> = kernels
            .iter()
            .filter_map(|(&id, k)| {
                matches!(k.horizon(), RenderHorizon::OpaqueCachedStem { .. }).then_some(id)
            })
            .collect();
        let max_blocks = BUDGET / (BLOCK * 8 + 8) / ids.len().max(1);
        let capacity = frames.min(max_blocks * BLOCK);
        if capacity < BLOCK {
            return cache;
        }
        for id in ids {
            let generation = Arc::new(AtomicU64::new(0));
            let hits = Arc::new(AtomicU64::new(0));
            let mut stamps = Vec::new();
            let Some(worker) = Worker::new() else {
                continue;
            };
            let mut pcm = (Vec::new(), Vec::new());
            if stamps.try_reserve_exact(capacity.div_ceil(BLOCK)).is_err()
                || pcm.0.try_reserve_exact(capacity).is_err()
                || pcm.1.try_reserve_exact(capacity).is_err()
            {
                continue;
            }
            let kernel = kernels.remove(&id).unwrap();
            let latency = kernel.latency_frames();
            let horizon = kernel.horizon();
            let packet = Box::new(Packet {
                kernel,
                main: [[0.; BLOCK]; 2],
                side: [[0.; BLOCK]; 2],
                side_count: 0,
                events: Vec::with_capacity(schedule.block_capacity(id, BLOCK as u32)),
                rate: sample_rate,
                panicked: false,
                slice: TransportSlice {
                    start_tick: Default::default(),
                    end_tick: Default::default(),
                    start_frame: 0,
                    frames: 0,
                },
            });
            let mut upstream = BTreeSet::new();
            let mut pending = vec![id];
            while let Some(node) = pending.pop() {
                for e in topo.edges.iter().filter(|e| e.to == node) {
                    if upstream.insert(e.from) {
                        pending.push(e.from);
                    }
                }
            }
            kernels.insert(
                id,
                Box::new(CachedProcessor {
                    id,
                    latency,
                    horizon,
                    worker,
                    packet: Some(packet),
                    active: cache.active.clone(),
                    generation: generation.clone(),
                    observed: 0,
                    stamps,
                    hits: hits.clone(),
                    pcm,
                    capacity,
                    origin: None,
                    next: None,
                    usable: true,
                    latency_moved: false,
                }),
            );
            cache.dependencies.push(Entry {
                id,
                upstream,
                generation,
                hits,
            });
        }
        cache
    }

    pub fn set_transport_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }
    pub fn is_empty(&self) -> bool {
        self.dependencies.is_empty()
    }

    pub fn hits(&self) -> impl Iterator<Item = (NodeId, u64)> + '_ {
        self.dependencies
            .iter()
            .map(|entry| (entry.id, entry.hits.load(Ordering::Relaxed)))
    }

    pub fn invalidate(&self, node: NodeId, pre_fader: bool) {
        for entry in &self.dependencies {
            if (pre_fader && node == entry.id) || entry.upstream.contains(&node) {
                entry.generation.fetch_add(1, Ordering::Release);
            }
        }
    }
}

struct Packet {
    kernel: Box<dyn AudioKernel>,
    main: [[f32; BLOCK]; 2],
    side: [[f32; BLOCK]; 2],
    side_count: usize,
    events: Vec<GestureEvent>,
    rate: u32,
    slice: TransportSlice,
    /// The kernel panicked on the audition worker; its state is unusable.
    panicked: bool,
}
struct Worker {
    send: mpsc::SyncSender<Box<Packet>>,
    done: mpsc::Receiver<Box<Packet>>,
}

impl Worker {
    fn new() -> Option<Self> {
        let (send, recv) = mpsc::sync_channel::<Box<Packet>>(1);
        let (result, done) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("mz-audition".into())
            .spawn(move || {
                crate::executor::enable_denormal_flush_for_thread();
                while let Ok(mut packet) = recv.recv() {
                    // Always hand the packet back: the owning processor is
                    // blocked on it, and reports the panic on its own thread.
                    let run = std::panic::AssertUnwindSafe(|| {
                        let n = packet.slice.frames as usize;
                        let side = [&packet.side[0][..n], &packet.side[1][..n]];
                        let mut left = [0.; BLOCK];
                        let mut right = [0.; BLOCK];
                        let _ = packet.kernel.process(
                            packet.slice,
                            &packet.events,
                            &mut AudioBlock {
                                inputs: &[&packet.main[0][..n], &packet.main[1][..n]],
                                outputs: &mut [&mut left[..n], &mut right[..n]],
                                sidechain: &side[..packet.side_count],
                                frames: n,
                            },
                        );
                    });
                    let failed = std::panic::catch_unwind(run).is_err();
                    packet.panicked |= failed;
                    if result.send(packet).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { send, done })
    }
}

struct CachedProcessor {
    id: NodeId,
    latency: u32,
    horizon: RenderHorizon,
    worker: Worker,
    packet: Option<Box<Packet>>,
    active: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    observed: u64,
    pcm: StereoBuffer,
    stamps: Vec<u64>,
    hits: Arc<AtomicU64>,
    capacity: usize,
    origin: Option<u64>,
    next: Option<u64>,
    usable: bool,
    /// The wrapped kernel's latency changed since the last block reported.
    latency_moved: bool,
}
impl CachedProcessor {
    /// Waits for the block in flight, if any. The packet stays absent only
    /// when the audition worker is gone.
    fn retrieve(&mut self) {
        if self.packet.is_none() {
            self.packet = self.worker.done.recv().ok();
        }
        if let Some(packet) = &self.packet
            && !packet.panicked
        {
            let latency = packet.kernel.latency_frames();
            self.latency_moved |= latency != self.latency;
            self.latency = latency;
        }
    }
    /// The wrapped kernel, unless it panicked on the audition worker or was
    /// lost with it. `AudioKernel::process` cannot return an error, so the
    /// failure is re-raised here for the graph executor to catch and report
    /// as a kernel panic of this node.
    fn take_packet(&mut self) -> Box<Packet> {
        self.retrieve();
        match self.packet.take() {
            Some(packet) if !packet.panicked => packet,
            packet => {
                self.packet = packet;
                panic!("audition processor {:?} failed on its worker", self.id)
            }
        }
    }
}
impl Drop for CachedProcessor {
    fn drop(&mut self) {
        self.retrieve();
    }
}
// Only opaque hosted processors are wrapped. Their DSP history cannot be serialized.
impl SnapshotBlob for CachedProcessor {
    fn snapshot_byte_len(&self) -> usize {
        0
    }
    fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }
}
impl AudioKernel for CachedProcessor {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn horizon(&self) -> RenderHorizon {
        self.horizon
    }
    fn reset(&mut self, rate: u32) {
        self.retrieve();
        // A failed kernel is left alone here and reported by the next `process`.
        let rate_changed = match self.packet.as_mut() {
            Some(packet) if !packet.panicked => {
                packet.kernel.reset(rate);
                self.latency = packet.kernel.latency_frames();
                let changed = packet.rate != rate;
                packet.rate = rate;
                changed
            }
            _ => false,
        };
        if rate_changed || self.generation.load(Ordering::Acquire) != self.observed {
            self.pcm.0.clear();
            self.pcm.1.clear();
            self.stamps.clear();
        }
        self.observed = self.generation.load(Ordering::Acquire);
        self.next = None;
        self.usable = true;
    }
    fn process(
        &mut self,
        t: TransportSlice,
        ev: &[GestureEvent],
        a: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let mut packet = self.take_packet();
        let generation = self.generation.load(Ordering::Acquire);
        if self.observed != generation {
            self.observed = generation;
            self.pcm.0.clear();
            self.pcm.1.clear();
            self.stamps.clear();
            self.usable = self.next.is_none();
        }
        // A new seek origin has a different note chase and effect history.
        if self.next.is_none()
            && self.origin != Some(t.start_frame)
            && self.active.load(Ordering::Relaxed)
        {
            self.origin = Some(t.start_frame);
            self.pcm.0.clear();
            self.pcm.1.clear();
            self.stamps.clear();
        }
        let origin = self.origin.unwrap_or(t.start_frame);
        self.usable &=
            self.active.load(Ordering::Relaxed) && self.next.unwrap_or(origin) == t.start_frame;
        self.next = Some(t.start_frame.saturating_add(t.frames as u64));
        let n = a.frames;
        let offset = usize::try_from(t.start_frame.saturating_sub(origin)).unwrap_or(usize::MAX);
        let eligible = self.usable
            && n <= BLOCK
            && t.frames as usize == n
            && a.inputs.len() == 2
            && a.outputs.len() == 2
            && a.sidechain.len() <= 2;
        let end = offset.saturating_add(n);
        let stamp = (eligible && offset % BLOCK == 0 && end <= self.capacity).then(|| {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut hash = DefaultHasher::new();
            (
                t.start_tick,
                t.end_tick,
                t.frames,
                packet.rate,
                a.sidechain.len(),
                ev.len(),
            )
                .hash(&mut hash);
            for e in ev {
                use muz_types::GestureKind::*;
                e.sample_offset.hash(&mut hash);
                std::mem::discriminant(&e.kind).hash(&mut hash);
                match e.kind {
                    NoteOn {
                        voice_slot,
                        voicing_id,
                        tone_id,
                        pitch_midi,
                        velocity,
                    } => (
                        voice_slot,
                        voicing_id,
                        tone_id,
                        pitch_midi.to_bits(),
                        velocity.to_bits(),
                    )
                        .hash(&mut hash),
                    NoteGlide {
                        voice_slot,
                        voicing_id,
                        tone_id,
                        predecessor_tone_id,
                        target_pitch_midi,
                        glide_frames,
                        velocity,
                    } => (
                        voice_slot,
                        voicing_id,
                        tone_id,
                        target_pitch_midi.to_bits(),
                        predecessor_tone_id,
                        glide_frames,
                        velocity.to_bits(),
                    )
                        .hash(&mut hash),
                    NoteOff {
                        voice_slot,
                        tone_id,
                        release_velocity,
                    } => (voice_slot, tone_id, release_velocity.to_bits()).hash(&mut hash),
                    VoiceExpression {
                        voice_slot,
                        param,
                        value,
                    } => (voice_slot, param, value.to_bits()).hash(&mut hash),
                    VoiceExpressionRamp {
                        voice_slot,
                        param,
                        target,
                        duration_frames,
                    } => (voice_slot, param, target.to_bits(), duration_frames).hash(&mut hash),
                    StringTechniqueSet { tone_id, technique } => {
                        (tone_id, technique).hash(&mut hash)
                    }
                    StringLaneRamp {
                        target,
                        param,
                        value,
                        duration_frames,
                    } => (target, param, value.to_bits(), duration_frames).hash(&mut hash),
                    StringBowTurn { tone_id, direction } => (tone_id, direction).hash(&mut hash),
                    ParamSet { param, value } => (param, value.to_bits()).hash(&mut hash),
                    ParamLinearRamp {
                        param,
                        target,
                        duration_frames,
                    } => (param, target.to_bits(), duration_frames).hash(&mut hash),
                    ControlChange { cc, value } => (cc, value.to_bits()).hash(&mut hash),
                    PitchBend { semitones } => semitones.to_bits().hash(&mut hash),
                    Keyswitch { key } => key.hash(&mut hash),
                }
            }
            for channel in a.inputs.iter().chain(a.sidechain) {
                for &sample in &channel[..n] {
                    hash.write_u32(sample.to_bits());
                }
            }
            hash.finish()
        });
        let recorded = self.stamps.get(offset / BLOCK).copied();
        if eligible && recorded.is_some() && stamp != recorded {
            self.usable = false;
        }
        if eligible
            && self.usable
            && stamp.is_some()
            && stamp == recorded
            && end <= self.pcm.0.len()
            && ev.len() <= packet.events.capacity()
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            for (src, dest) in a.inputs.iter().zip(&mut packet.main) {
                dest[..n].copy_from_slice(&src[..n]);
            }
            for (src, dest) in a.sidechain.iter().zip(&mut packet.side) {
                dest[..n].copy_from_slice(&src[..n]);
            }
            packet.events.clear();
            packet.events.extend_from_slice(ev);
            packet.side_count = a.sidechain.len();
            packet.slice = t;
            // Keep one real block in flight so live edits retain tails, voices and
            // host feedback. An opaque instance is never entered twice concurrently.
            if let Err(mpsc::SendError(mut packet)) = self.worker.send.send(packet) {
                // The audition worker is gone; `take_packet` reports it on
                // the next block.
                packet.panicked = true;
                self.packet = Some(packet);
            }
            a.outputs[0][..n].copy_from_slice(&self.pcm.0[offset..end]);
            a.outputs[1][..n].copy_from_slice(&self.pcm.1[offset..end]);
        } else {
            let status = packet.kernel.process(t, ev, a);
            self.latency_moved |= status.latency_changed;
            if let Some(stamp) = stamp
                && self.usable
                && offset == self.pcm.0.len()
            {
                self.stamps.push(stamp);
                self.pcm.0.extend_from_slice(&a.outputs[0][..n]);
                self.pcm.1.extend_from_slice(&a.outputs[1][..n]);
            }
            self.packet = Some(packet);
        }
        // Cached blocks never report silence: skipping one would desync the cache.
        ProcessStatus::SOUNDING.with_latency_change(std::mem::take(&mut self.latency_moved))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{AudioEdge, ScoreTick};

    struct Accumulator(f32);
    impl SnapshotBlob for Accumulator {
        fn snapshot_byte_len(&self) -> usize {
            0
        }
        fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
            Err(SnapshotError::UnsupportedByKernel)
        }
        fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
            Err(SnapshotError::UnsupportedByKernel)
        }
    }
    impl AudioKernel for Accumulator {
        fn node_id(&self) -> NodeId {
            NodeId(1)
        }
        fn horizon(&self) -> RenderHorizon {
            RenderHorizon::OpaqueCachedStem { input_digest: 0 }
        }
        fn reset(&mut self, _: u32) {
            self.0 = 0.;
        }
        fn process(
            &mut self,
            _: TransportSlice,
            _: &[GestureEvent],
            a: &mut AudioBlock<'_>,
        ) -> muz_rt::ProcessStatus {
            for i in 0..a.frames {
                self.0 += a.inputs[0][i] + a.sidechain[0][i];
                for out in &mut *a.outputs {
                    out[i] = self.0;
                }
            }
            muz_rt::ProcessStatus::SOUNDING
        }
    }
    #[test]
    fn cached_prefix_preserves_tail_on_input_or_routing_change() {
        let mut topo = SessionTopology::default();
        topo.edges.push(AudioEdge {
            from: NodeId(2),
            to: NodeId(1),
            gain_db: 0.,
            is_sidechain: true,
        });
        let mut kernels =
            BTreeMap::from([(NodeId(1), Box::new(Accumulator(0.)) as Box<dyn AudioKernel>)]);
        let cache = AuditionCache::attach(
            &topo,
            &mut kernels,
            &GestureSchedule::default(),
            1024,
            48_000,
        );
        let kernel = kernels.get_mut(&NodeId(1)).unwrap();
        let render = |kernel: &mut Box<dyn AudioKernel>, start: u64, side: f32| {
            let input = [1.; BLOCK];
            let side = [side; BLOCK];
            let mut l = [0.; BLOCK];
            let mut r = l;
            let _ = kernel.process(
                TransportSlice {
                    start_tick: ScoreTick(start as i64),
                    end_tick: ScoreTick(start as i64 + 256),
                    start_frame: start,
                    frames: 256,
                },
                &[],
                &mut AudioBlock {
                    inputs: &[&input, &input],
                    sidechain: &[&side],
                    outputs: &mut [&mut l, &mut r],
                    frames: 256,
                },
            );
            l[255]
        };
        assert_eq!(render(kernel, 0, 1.), 512.);
        assert_eq!(render(kernel, 256, 1.), 1024.);
        kernel.reset(48_000);
        assert_eq!(render(kernel, 0, 1.), 512.);
        // New sidechain audio must consume the real processor's previous block.
        assert_eq!(render(kernel, 256, 2.), 1280.);
        assert_eq!(cache.hits().next().unwrap().1, 1);
        kernel.reset(48_000);
        cache.invalidate(NodeId(1), false); // own fader is downstream of the PCM
        assert_eq!(render(kernel, 0, 1.), 512.);
        cache.invalidate(NodeId(2), false);
        assert_eq!(render(kernel, 256, 1.), 1024.);
        assert_eq!(cache.hits().next().unwrap().1, 2);
    }
}
