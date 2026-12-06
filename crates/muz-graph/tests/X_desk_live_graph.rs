//! Executor support for a live host: a live stream resumed from a checkpoint
//! continues exactly (events for latent nodes included), and host setup code
//! runs on the DSP worker threads.
#![allow(non_snake_case)]

mod E_graph_support;
use E_graph_support::*;
use muz_graph::{GraphExecutor, LiveMixOverride, SnapshotBuffers, WorkerSetup};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Constant 0.5 on both channels.
struct Dc(NodeId);
impl SnapshotBlob for Dc {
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
impl AudioKernel for Dc {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        for i in 0..audio.frames {
            audio.outputs[0][i] = 0.5;
            audio.outputs[1][i] = 0.5;
        }
        ProcessStatus::SOUNDING
    }
}

/// A delay reporting its length as latency, with its line in the snapshot.
struct SnapDelay {
    id: NodeId,
    ring: Vec<f32>,
    cursor: usize,
}
impl SnapshotBlob for SnapDelay {
    fn snapshot_byte_len(&self) -> usize {
        8 + self.ring.len() * 4
    }
    fn write_snapshot(&self, _: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        dst[..8].copy_from_slice(&(self.cursor as u64).to_le_bytes());
        for (i, v) in self.ring.iter().enumerate() {
            dst[8 + i * 4..12 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        Ok(self.snapshot_byte_len())
    }
    fn read_snapshot(&mut self, _: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.cursor = u64::from_le_bytes(src[..8].try_into().unwrap()) as usize;
        for (i, v) in self.ring.iter_mut().enumerate() {
            *v = f32::from_le_bytes(src[8 + i * 4..12 + i * 4].try_into().unwrap());
        }
        Ok(())
    }
}
impl AudioKernel for SnapDelay {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {
        self.ring.fill(0.);
        self.cursor = 0;
    }
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        for i in 0..audio.frames {
            let out = std::mem::replace(&mut self.ring[self.cursor], audio.inputs[0][i]);
            self.cursor = (self.cursor + 1) % self.ring.len();
            audio.outputs[0][i] = out;
            audio.outputs[1][i] = out;
        }
        ProcessStatus::SOUNDING
    }
}

/// Multiplies its input by a level that `ParamSet` events change.
struct Level {
    id: NodeId,
    level: f32,
}
impl SnapshotBlob for Level {
    fn snapshot_byte_len(&self) -> usize {
        4
    }
    fn write_snapshot(&self, _: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        dst[..4].copy_from_slice(&self.level.to_le_bytes());
        Ok(4)
    }
    fn read_snapshot(&mut self, _: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.level = f32::from_le_bytes(src[..4].try_into().unwrap());
        Ok(())
    }
}
impl AudioKernel for Level {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {
        self.level = 0.;
    }
    fn process(
        &mut self,
        _: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let mut next = events.iter().peekable();
        for i in 0..audio.frames {
            while let Some(event) = next.next_if(|e| e.sample_offset as usize <= i) {
                if let GestureKind::ParamSet { value, .. } = event.kind {
                    self.level = value;
                }
            }
            audio.outputs[0][i] = audio.inputs[0][i] * self.level;
            audio.outputs[1][i] = audio.inputs[1][i] * self.level;
        }
        ProcessStatus::SOUNDING
    }
}

const LATENCY: usize = 300;
const LEVEL: NodeId = NodeId(3);

fn latent_chain() -> GraphExecutor {
    let mut s = Session::new();
    let source = s.instrument(Dc(NodeId(1)));
    let delay = s.effect(SnapDelay {
        id: NodeId(2),
        ring: vec![0.; LATENCY],
        cursor: 0,
    });
    let level = s.effect(Level {
        id: LEVEL,
        level: 0.,
    });
    let bus = s.effect(Pass(NodeId(4)));
    s.track("t", source, &[delay, level], Some(bus));
    s.master(bus, &[]);
    let (_, mut exec) = s.build();
    exec.set_live_event_compensation(true);
    exec
}

/// The level node gets `ParamSet 1.0` at timeline frame `at`, wherever its
/// (latency-compensated) slice puts it.
fn level_up_at(at: u64) -> impl FnMut(NodeId, TransportSlice, &mut Vec<GestureEvent>) {
    move |id, slice, out| {
        if id == LEVEL && (slice.start_frame..slice.start_frame + slice.frames as u64).contains(&at)
        {
            out.push(GestureEvent {
                sample_offset: (at - slice.start_frame) as u32,
                kind: GestureKind::ParamSet {
                    param: ParamIdx(0),
                    value: 1.,
                },
            });
        }
    }
}

fn live(exec: &mut GraphExecutor, spine: &FormSpine, from: u64, to: u64, at: u64) -> Vec<f32> {
    let mixes = BTreeMap::<NodeId, LiveMixOverride>::new();
    let mut out = Vec::new();
    let mut step = from;
    while step < to {
        let n = 256.min((to - step) as usize);
        let (mut l, mut r) = ([0.; 256], [0.; 256]);
        exec.try_render_block_live(
            spine,
            RATE,
            step,
            n,
            level_up_at(at),
            &mixes,
            &[],
            &mut l,
            &mut r,
            &mut [],
            &mut [],
        )
        .expect("live block");
        out.extend_from_slice(&l[..n]);
        step += n as u64;
    }
    out
}

#[test]
fn X_desk_a_live_stream_resumed_from_a_checkpoint_keeps_its_latent_events() {
    let spine = Session::new().topo.spine;
    let checkpoint_at = 256 * 8;
    // Delivered to the level node after its audio has crossed the delay, so
    // in the blocks just after the checkpoint.
    let event_at = checkpoint_at - LATENCY as u64 / 2;
    let end = checkpoint_at + 256 * 4;

    let mut exec = latent_chain();
    assert_eq!(exec.total_latency_frames(), LATENCY as u64);
    live(&mut exec, &spine, 0, checkpoint_at, event_at);
    let checkpoint = exec
        .save_checkpoints(RATE, Default::default())
        .expect("snapshotable graph");
    assert!(checkpoint.byte_len() >= LATENCY * 4);
    let reference = live(&mut exec, &spine, checkpoint_at, end, event_at);
    let rise = reference
        .iter()
        .position(|&x| x > 0.25)
        .expect("level rises");
    assert_eq!(
        checkpoint_at as usize + rise,
        event_at as usize + LATENCY,
        "the level change follows its audio through the delay"
    );

    // Elsewhere, then back: the resumed stream is the same stream.
    live(&mut exec, &spine, 50_000, 52_048, event_at);
    exec.restore_checkpoints(RATE, &checkpoint)
        .expect("restore");
    let resumed = live(&mut exec, &spine, checkpoint_at, end, event_at);
    assert_eq!(resumed, reference);
}

/// Plays back a large table that it keeps rewriting as it hops through it, so its output
/// depends on all of its state at once.
struct Scramble {
    id: NodeId,
    table: Vec<f32>,
    cursor: usize,
}
impl SnapshotBlob for Scramble {
    fn snapshot_byte_len(&self) -> usize {
        8 + self.table.len() * 4
    }
    fn write_snapshot(&self, _: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        dst[..8].copy_from_slice(&(self.cursor as u64).to_le_bytes());
        for (chunk, v) in dst[8..].as_chunks_mut::<4>().0.iter_mut().zip(&self.table) {
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        Ok(self.snapshot_byte_len())
    }
    fn read_snapshot(&mut self, _: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.cursor = u64::from_le_bytes(src[..8].try_into().unwrap()) as usize;
        for (chunk, v) in src[8..].as_chunks::<4>().0.iter().zip(&mut self.table) {
            *v = f32::from_le_bytes(*chunk);
        }
        Ok(())
    }
}
impl AudioKernel for Scramble {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {
        for (i, v) in self.table.iter_mut().enumerate() {
            *v = (i as f32 * 0.37).sin();
        }
        self.cursor = 0;
    }
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        for i in 0..audio.frames {
            let out = self.table[self.cursor];
            self.table[self.cursor] = out * 0.9 + audio.inputs[0][i];
            self.cursor = (self.cursor + 9_973) % self.table.len();
            audio.outputs[0][i] = out;
            audio.outputs[1][i] = out;
        }
        ProcessStatus::SOUNDING
    }
}

/// Four tracks holding 1.6 MB of state each, more than one thread snapshots.
fn wide_state() -> GraphExecutor {
    let mut s = Session::new();
    let bus = s.effect(Pass(NodeId(40)));
    for i in 0..4 {
        let source = s.instrument(Dc(NodeId(i * 10 + 1)));
        let scramble = s.effect(Scramble {
            id: NodeId(i * 10 + 2),
            table: (0..400_000 + i).map(|j| (j as f32 * 0.37).sin()).collect(),
            cursor: 0,
        });
        s.track(&format!("t{i}"), source, &[scramble], Some(bus));
    }
    s.master(bus, &[]);
    s.build().1
}

#[test]
fn X_desk_checkpoints_into_lent_buffers_restore_the_same_stream() {
    let spine = Session::new().topo.spine;
    let (at, end) = (256 * 40, 256 * 48);
    let mut exec = wide_state();
    live(&mut exec, &spine, 0, at, u64::MAX);
    let fresh = exec
        .save_checkpoints(RATE, SnapshotBuffers::default())
        .expect("fresh");
    let warmed = SnapshotBuffers::prefaulted(&exec.snapshot_lens());
    assert!(warmed.byte_len() > 6_000_000);
    let prefaulted = exec.save_checkpoints(RATE, warmed).expect("prefaulted");
    assert_eq!(prefaulted.byte_len(), fresh.byte_len());
    let reference = live(&mut exec, &spine, at, end, u64::MAX);
    assert!(reference.iter().any(|&x| x != 0.), "the tables play");

    exec.restore_checkpoints(RATE, &prefaulted)
        .expect("restore");
    // The fresh checkpoint lends its buffers to one taken at the same point again.
    let recycled = exec
        .save_checkpoints(RATE, fresh.into_buffers())
        .expect("recycled");
    assert_eq!(live(&mut exec, &spine, at, end, u64::MAX), reference);
    live(&mut exec, &spine, 90_000, 92_048, u64::MAX);
    exec.restore_checkpoints(RATE, &recycled).expect("restore");
    assert_eq!(live(&mut exec, &spine, at, end, u64::MAX), reference);
}

#[test]
fn X_desk_host_setup_runs_once_on_every_dsp_worker() {
    // Four parallel tracks, so the executor starts workers when the machine
    // has more than one core.
    let mut s = Session::new();
    let bus = s.effect(Pass(NodeId(20)));
    for i in 0..4 {
        let id = s.instrument(Dc(NodeId(i + 1)));
        let fx = s.effect(Pass(NodeId(i + 10)));
        s.track(&format!("t{i}"), id, &[fx], Some(bus));
    }
    s.master(bus, &[]);
    let (_, mut exec) = s.build();
    let names = Arc::new(Mutex::new(Vec::new()));
    let (done, finished) = mpsc::channel();
    let recorded = names.clone();
    let setup: WorkerSetup = Arc::new(move || {
        let name = std::thread::current().name().map(str::to_owned);
        recorded.lock().unwrap().push(name);
        let _ = done.send(());
    });
    let queued = exec.setup_dsp_workers(setup);
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    if cores > 1 {
        assert!(queued > 1, "{queued} workers on {cores} cores");
    }
    for _ in 0..queued {
        finished
            .recv_timeout(Duration::from_secs(10))
            .expect("setup ran on a worker");
    }
    let names = names.lock().unwrap();
    assert_eq!(names.len(), queued);
    assert!(
        names.iter().all(|n| n.as_deref() == Some("mz-dsp")),
        "{names:?}"
    );

    // Workers still render after their setup.
    let spine = Session::new().topo.spine;
    let mixes = BTreeMap::<NodeId, LiveMixOverride>::new();
    let (mut l, mut r) = ([0.; 256], [0.; 256]);
    exec.try_render_block_live(
        &spine,
        RATE,
        0,
        256,
        no_events,
        &mixes,
        &[],
        &mut l,
        &mut r,
        &mut [],
        &mut [],
    )
    .expect("live block after setup");
    assert!((l[100] - 2.0).abs() < 1e-6, "{}", l[100]);
}

#[test]
fn X_desk_flush_to_zero_can_be_set_for_a_whole_thread() {
    std::thread::spawn(|| {
        muz_graph::enable_denormal_flush_for_thread();
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            assert!(muz_graph::denormal_flush_enabled());
        }
    })
    .join()
    .unwrap();
}
