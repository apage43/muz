//! Synthetic kernels and a small session builder shared by the `E_graph_*`
//! integration tests.
#![allow(dead_code)]

use muz_graph::GraphExecutor;
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::*;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

pub const RATE: u32 = 48_000;

macro_rules! stateless {
    ($($kernel:ty),*) => {$(
        impl SnapshotBlob for $kernel {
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
    )*};
}
stateless!(
    Clicks,
    Ramp,
    Lookahead,
    Shifting,
    Gain,
    Pass,
    Bomb,
    Poison,
    Tiny,
    Slow,
    RateLatency
);

fn horizon() -> RenderHorizon {
    RenderHorizon::ExactFiniteHistory { frames: 0 }
}

/// Instrument that emits `amp` on the listed timeline frames. With a non-zero
/// `latency` it reports that latency and emits each click that much late, as
/// an oversampled instrument does.
pub struct Clicks {
    pub id: NodeId,
    pub frames: Vec<u64>,
    pub amp: f32,
    pub latency: u32,
}
impl AudioKernel for Clicks {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        t: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            let at = (t.start_frame + i as u64).checked_sub(u64::from(self.latency));
            let value = if at.is_some_and(|at| self.frames.contains(&at)) {
                self.amp
            } else {
                0.
            };
            audio.outputs[0][i] = value;
            audio.outputs[1][i] = value;
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

/// Instrument whose sample value names its timeline frame.
pub struct Ramp(pub NodeId);
pub fn ramp_value(frame: u64) -> f32 {
    (frame + 1) as f32 / 65_536.
}
impl AudioKernel for Ramp {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        t: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            let value = ramp_value(t.start_frame + i as u64);
            audio.outputs[0][i] = value;
            audio.outputs[1][i] = value;
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

/// A pure delay that reports its length as latency, like a look-ahead limiter
/// at unity gain. The length is shared so a test can change it while
/// rendering; the kernel notices on its next block and reports the change,
/// as a hosted plugin does.
pub struct Lookahead {
    pub id: NodeId,
    pub latency: Arc<AtomicU32>,
    seen: u32,
    ring: Vec<[f32; 2]>,
    cursor: usize,
}
impl Lookahead {
    pub fn new(id: NodeId, frames: u32) -> Self {
        Self::shared(id, Arc::new(AtomicU32::new(frames)))
    }
    pub fn shared(id: NodeId, latency: Arc<AtomicU32>) -> Self {
        Self {
            id,
            seen: latency.load(Ordering::Relaxed),
            latency,
            ring: Vec::new(),
            cursor: 0,
        }
    }
}
impl AudioKernel for Lookahead {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.latency.load(Ordering::Relaxed)
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {
        self.ring.clear();
    }
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        let latency = self.latency_frames();
        let moved = std::mem::replace(&mut self.seen, latency) != latency;
        let frames = latency as usize;
        if self.ring.len() != frames {
            self.ring = vec![[0.; 2]; frames];
            self.cursor = 0;
        }
        for i in 0..audio.frames {
            let mut pair = [audio.inputs[0][i], audio.inputs[1][i]];
            if frames > 0 {
                std::mem::swap(&mut pair, &mut self.ring[self.cursor]);
                self.cursor = (self.cursor + 1) % frames;
            }
            audio.outputs[0][i] = pair[0];
            audio.outputs[1][i] = pair[1];
        }
        muz_rt::ProcessStatus::SOUNDING.with_latency_change(moved)
    }
}

/// A [`Lookahead`] that switches to `to` frames of latency after processing
/// `after` blocks, the way a plugin changes latency on its own mid-render.
pub struct Shifting {
    pub inner: Lookahead,
    pub after: usize,
    pub to: u32,
}
impl AudioKernel for Shifting {
    fn node_id(&self) -> NodeId {
        self.inner.id
    }
    fn latency_frames(&self) -> u32 {
        self.inner.latency_frames()
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, rate: u32) {
        self.inner.reset(rate);
    }
    fn process(
        &mut self,
        t: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        let status = self.inner.process(t, events, audio);
        self.after = self.after.saturating_sub(1);
        let shift = self.after == 0 && self.inner.latency.load(Ordering::Relaxed) != self.to;
        if shift {
            self.inner.latency.store(self.to, Ordering::Relaxed);
        }
        status.with_latency_change(shift)
    }
}

/// Gain following `ParamSet` events sample-accurately.
pub struct Gain {
    pub id: NodeId,
    pub gain: f32,
}
impl AudioKernel for Gain {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            for event in events.iter().filter(|e| e.sample_offset as usize == i) {
                if let GestureKind::ParamSet { value, .. } = event.kind {
                    self.gain = value;
                }
            }
            audio.outputs[0][i] = self.gain * audio.inputs[0][i];
            audio.outputs[1][i] = self.gain * audio.inputs[1][i];
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

pub struct Pass(pub NodeId);
impl AudioKernel for Pass {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            audio.outputs[0][i] = audio.inputs[0][i];
            audio.outputs[1][i] = audio.inputs[1][i];
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

/// Passes audio until its `after`-th block, then panics.
pub struct Bomb {
    pub id: NodeId,
    pub after: usize,
}
impl AudioKernel for Bomb {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        assert!(self.after > 0, "synthetic kernel failure");
        self.after -= 1;
        for i in 0..audio.frames {
            audio.outputs[0][i] = audio.inputs[0][i];
            audio.outputs[1][i] = audio.inputs[1][i];
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

/// Instrument that emits `value` on the right channel of one timeline frame.
pub struct Poison {
    pub id: NodeId,
    pub frame: u64,
    pub value: f32,
}
impl AudioKernel for Poison {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        t: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            audio.outputs[0][i] = 0.25;
            audio.outputs[1][i] = if t.start_frame + i as u64 == self.frame {
                self.value
            } else {
                0.25
            };
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

/// Instrument that emits half the smallest normal float, computed at run time.
pub struct Tiny(pub NodeId);
impl AudioKernel for Tiny {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            let value = subnormal_product();
            audio.outputs[0][i] = value;
            audio.outputs[1][i] = value;
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}
pub fn subnormal_product() -> f32 {
    std::hint::black_box(f32::MIN_POSITIVE) * std::hint::black_box(0.5_f32)
}

/// Instrument that takes a measurable time per block.
pub struct Slow(pub NodeId);
impl AudioKernel for Slow {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        _: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        std::thread::sleep(std::time::Duration::from_millis(2));
        muz_rt::ProcessStatus::SOUNDING
    }
}

/// Effect whose latency follows the sample rate it was last reset to.
pub struct RateLatency {
    pub id: NodeId,
    pub rate: u32,
}
impl AudioKernel for RateLatency {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.rate / 1000
    }
    fn horizon(&self) -> RenderHorizon {
        horizon()
    }
    fn reset(&mut self, rate: u32) {
        self.rate = rate;
    }
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            audio.outputs[0][i] = audio.inputs[0][i];
            audio.outputs[1][i] = audio.inputs[1][i];
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

/// A session under construction: devices, routing and the kernels behind them.
#[derive(Default)]
pub struct Session {
    pub topo: SessionTopology,
    pub kernels: BTreeMap<NodeId, Box<dyn AudioKernel>>,
}
impl Session {
    /// 64 bars of 4/4 at 120 bpm: one beat is 24,000 frames at 48 kHz.
    pub fn new() -> Self {
        let mut session = Self::default();
        session.topo.spine.sections.push(SectionSpine {
            id: "a".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(CANONICAL_PPQ * 4 * 64),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.),
            harmony: vec![],
            meter_changes: vec![],
        });
        session
    }
    pub fn add(&mut self, kernel: impl AudioKernel + 'static, category: DeviceCategory) -> NodeId {
        let id = kernel.node_id();
        self.topo.devices.push(DeviceInstanceSpec {
            node_id: id,
            path: format!("n{}", id.0),
            spec: DeviceSpec {
                type_id: "test".into(),
                category,
                params: vec![],
                audio_in_channels: 2,
                audio_out_channels: 2,
                sidechain_in_channels: 0,
                supports_exact_checkpoint: true,
            },
            param_values: vec![],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
        self.kernels.insert(id, Box::new(kernel));
        id
    }
    pub fn instrument(&mut self, kernel: impl AudioKernel + 'static) -> NodeId {
        self.add(kernel, DeviceCategory::Instrument)
    }
    pub fn effect(&mut self, kernel: impl AudioKernel + 'static) -> NodeId {
        self.add(kernel, DeviceCategory::BusFx)
    }
    pub fn connect(&mut self, from: NodeId, to: NodeId) {
        self.topo.edges.push(AudioEdge {
            from,
            to,
            gain_db: 0.,
            is_sidechain: false,
        });
    }
    /// A track `instrument -> inserts.. -> output`. `output: None` leaves the
    /// track's last node unconnected.
    pub fn track(
        &mut self,
        name: &str,
        instrument: NodeId,
        inserts: &[NodeId],
        output: Option<NodeId>,
    ) {
        let mut last = instrument;
        for &insert in inserts {
            self.connect(last, insert);
            last = insert;
        }
        if let Some(output) = output {
            self.connect(last, output);
        }
        self.topo.tracks.push(TrackBinding {
            track_id: name.into(),
            part_id: None,
            instrument_node: Some(instrument),
            insert_nodes: inserts.to_vec(),
            output_bus: "master".into(),
            send_gain_db: 0.,
            pan: 0.,
            mute: false,
            solo: false,
            extra_sends: vec![],
        });
    }
    /// The master bus `node -> inserts..`; its last insert is the master output.
    pub fn master(&mut self, node: NodeId, inserts: &[NodeId]) {
        let mut last = node;
        for &insert in inserts {
            self.connect(last, insert);
            last = insert;
        }
        self.topo.buses.push(BusBinding {
            bus_id: "master".into(),
            node_id: node,
            insert_nodes: inserts.to_vec(),
            output_bus: None,
            gain_db: 0.,
            pan: 0.,
        });
    }
    pub fn build(self) -> (SessionTopology, GraphExecutor) {
        let executor = GraphExecutor::new(&self.topo, self.kernels).expect("graph compiles");
        (self.topo, executor)
    }
}

/// Indices and values of the non-zero samples of one channel.
pub fn non_zero(channel: &[f32]) -> Vec<(usize, f32)> {
    channel
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, value)| value != 0.)
        .collect()
}

pub fn no_events(_: NodeId, _: TransportSlice, _: &mut Vec<GestureEvent>) {}

/// With more than one core, a long scheduled render of parallel chains must
/// have gone through the staged pipeline rather than the block loop.
pub fn assert_pipeline_ran(executor: &GraphExecutor) {
    if std::thread::available_parallelism().map_or(1, usize::from) > 1 {
        assert!(
            executor.offline_stage_times().next().is_some(),
            "the offline pipeline was expected to run"
        );
    }
}
