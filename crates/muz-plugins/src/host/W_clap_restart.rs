//! A hosted plugin that changes its latency is reactivated in place, inside
//! the graph that owns its kernel, and the graph recompensates for it.

use super::*;
use crate::editor::{EditorError, ParentWindowHandle, PluginEditorSession};
use muz_graph::{GraphExecutor, LatencyChange};
use muz_types::{
    AudioEdge, BusBinding, CANONICAL_PPQ, DeviceCategory, DeviceInstanceSpec, Meter, RenderHorizon,
    ScoreTick, SectionSpine, SessionTopology, TempoCurve, TickSpan, TrackBinding, VoiceMode,
};
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;

const RATE: u32 = 48_000;

/// A look-ahead effect: delays its input by the latency it reports.
struct Delay {
    ring: Vec<[f32; 2]>,
    cursor: usize,
    _attachment: Attachment,
}

impl PluginProcessor for Delay {
    fn reset(&mut self) {
        self.ring.fill([0.0; 2]);
        self.cursor = 0;
    }

    fn process(&mut self, block: PluginBlock<'_, '_>) {
        let audio = block.audio;
        for i in block.offset..block.offset + block.frames {
            let mut pair = [audio.inputs[0][i], audio.inputs[1][i]];
            if !self.ring.is_empty() {
                std::mem::swap(&mut pair, &mut self.ring[self.cursor]);
                self.cursor = (self.cursor + 1) % self.ring.len();
            }
            audio.outputs[0][i] = pair[0];
            audio.outputs[1][i] = pair[1];
        }
    }
}

struct DelayController {
    spec: DeviceSpec,
    /// What the next activation reports, as a plugin whose look-ahead
    /// setting changed.
    latency: Arc<AtomicU32>,
    restart: Arc<AtomicBool>,
    attached: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<String>>>,
    fail_activation: Arc<AtomicBool>,
}

impl PluginController for DelayController {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }
    fn param_slots(&self) -> Arc<[ParamSlot]> {
        Arc::from([])
    }
    fn activate(&mut self, config: ActivationConfig) -> Result<Activation, HostError> {
        if self.fail_activation.load(Ordering::Acquire) {
            return Err(HostError::ActivateFailed);
        }
        let attached = self.attached.load(Ordering::Acquire);
        self.log
            .lock()
            .unwrap()
            .push(format!("activate attached={attached}"));
        let latency = self.latency.load(Ordering::Acquire);
        let (attachment, attached) = Attachment::new();
        self.attached = attached;
        self.restart.store(false, Ordering::Release);
        assert_eq!(config.sample_rate, RATE);
        Ok(Activation {
            processor: Box::new(Delay {
                ring: vec![[0.0; 2]; latency as usize],
                cursor: 0,
                _attachment: attachment,
            }),
            latency_frames: latency,
            bend_by_expression: false,
        })
    }
    fn processor_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }
    fn deactivate(&mut self) -> Result<(), HostError> {
        if self.processor_attached() {
            return Err(HostError::KernelAttached);
        }
        self.log.lock().unwrap().push("deactivate".into());
        Ok(())
    }
    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        Err(HostError::StateUnsupported)
    }
    fn load_state(&mut self, _: &[u8]) -> Result<(), HostError> {
        Err(HostError::StateUnsupported)
    }
    fn open_editor(&mut self, _: ParentWindowHandle) -> Result<PluginEditorSession, HostError> {
        Err(EditorError::NoGui.into())
    }
    fn restart_signal(&self) -> Option<Arc<AtomicBool>> {
        Some(self.restart.clone())
    }
}

/// An instrument that emits one click of `amp` on each listed frame.
struct Clicks {
    id: NodeId,
    frames: Vec<u64>,
    amp: f32,
}

impl SnapshotBlob for Clicks {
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

impl AudioKernel for Clicks {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        t: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            let value = if self.frames.contains(&(t.start_frame + i as u64)) {
                self.amp
            } else {
                0.0
            };
            audio.outputs[0][i] = value;
            audio.outputs[1][i] = value;
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

fn device(id: NodeId, category: DeviceCategory) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: id,
        path: format!("n{}", id.0),
        spec: DeviceSpec {
            type_id: "test".into(),
            category,
            params: vec![],
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            supports_exact_checkpoint: false,
        },
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

fn edge(from: NodeId, to: NodeId) -> AudioEdge {
    AudioEdge {
        from,
        to,
        gain_db: 0.0,
        is_sidechain: false,
    }
}

fn track(id: &str, instrument: NodeId, inserts: Vec<NodeId>) -> TrackBinding {
    TrackBinding {
        track_id: id.into(),
        part_id: None,
        instrument_node: Some(instrument),
        insert_nodes: inserts,
        output_bus: "master".into(),
        send_gain_db: 0.0,
        pan: 0.0,
        mute: false,
        solo: false,
        extra_sends: vec![],
    }
}

/// Track `ta`: clicks through the hosted plugin (node 2); track `tb`: the
/// same clicks dry at half level; both into the master bus (node 4).
fn topology() -> SessionTopology {
    let mut topo = SessionTopology::default();
    topo.spine.sections.push(SectionSpine {
        id: "a".into(),
        span: TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(CANONICAL_PPQ * 4 * 16),
        },
        meter: Meter { beats: 4, unit: 4 },
        tempo: TempoCurve::ConstantBpm(120.0),
        harmony: vec![],
        meter_changes: vec![],
    });
    topo.devices = vec![
        device(NodeId(1), DeviceCategory::Instrument),
        device(NodeId(2), DeviceCategory::ExternalPlugin),
        device(NodeId(3), DeviceCategory::Instrument),
        device(NodeId(4), DeviceCategory::BusFx),
    ];
    topo.edges = vec![
        edge(NodeId(1), NodeId(2)),
        edge(NodeId(2), NodeId(4)),
        edge(NodeId(3), NodeId(4)),
    ];
    topo.tracks = vec![
        track("ta", NodeId(1), vec![NodeId(2)]),
        track("tb", NodeId(3), vec![]),
    ];
    topo.buses = vec![BusBinding {
        bus_id: "master".into(),
        node_id: NodeId(4),
        insert_nodes: vec![],
        output_bus: None,
        gain_db: 0.0,
        pan: 0.0,
    }];
    topo
}

/// A unity pass-through kernel for the master bus.
struct Pass(NodeId);

impl SnapshotBlob for Pass {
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

impl AudioKernel for Pass {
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
    ) -> muz_rt::ProcessStatus {
        for c in 0..2 {
            audio.outputs[c][..audio.frames].copy_from_slice(&audio.inputs[c][..audio.frames]);
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

struct Rig {
    host: MainThreadHost,
    handle: PluginHandle,
    latency: Arc<AtomicU32>,
    restart: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<String>>>,
    fail_activation: Arc<AtomicBool>,
}

fn rig(latency: u32) -> (Rig, HostedPluginKernel) {
    let mut host = MainThreadHost::new();
    let latency = Arc::new(AtomicU32::new(latency));
    let restart = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    let fail_activation = Arc::new(AtomicBool::new(false));
    let handle = host
        .attach(Box::new(DelayController {
            spec: device(NodeId(2), DeviceCategory::ExternalPlugin).spec,
            latency: latency.clone(),
            restart: restart.clone(),
            attached: Arc::new(AtomicBool::new(false)),
            log: log.clone(),
            fail_activation: fail_activation.clone(),
        }))
        .unwrap();
    let config = ActivationConfig {
        sample_rate: RATE,
        max_block_frames: 256,
        offline: true,
    };
    let kernel = host.activate(handle, config, NodeId(2), 0).unwrap();
    log.lock().unwrap().clear();
    let rig = Rig {
        host,
        handle,
        latency,
        restart,
        log,
        fail_activation,
    };
    (rig, kernel)
}

fn executor(plugin: HostedPluginKernel, clicks: &[u64]) -> (SessionTopology, GraphExecutor) {
    let topo = topology();
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    kernels.insert(
        NodeId(1),
        Box::new(Clicks {
            id: NodeId(1),
            frames: clicks.to_vec(),
            amp: 1.0,
        }),
    );
    kernels.insert(NodeId(2), Box::new(plugin));
    kernels.insert(
        NodeId(3),
        Box::new(Clicks {
            id: NodeId(3),
            frames: clicks.to_vec(),
            amp: 0.5,
        }),
    );
    kernels.insert(NodeId(4), Box::new(Pass(NodeId(4))));
    let exec = GraphExecutor::new(&topo, kernels).unwrap();
    (topo, exec)
}

fn non_zero(channel: &[f32]) -> Vec<(usize, f32)> {
    channel
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, v)| v != 0.0)
        .collect()
}

fn render(topo: &SessionTopology, exec: &mut GraphExecutor, frames: usize) -> Vec<f32> {
    let (left, right) = exec
        .try_render_with_events(&topo.spine, RATE, 0, frames, |_, _, _| {}, None)
        .unwrap();
    assert_eq!(left, right);
    left
}

#[test]
fn a_latency_change_is_restarted_in_place_and_recompensated_by_the_graph() {
    let (mut rig, kernel) = rig(0);
    let (topo, mut exec) = executor(kernel, &[0, 300]);
    assert_eq!(exec.total_latency_frames(), 0);
    assert_eq!(
        non_zero(&render(&topo, &mut exec, 1000)),
        [(0, 1.5), (300, 1.5)]
    );

    // The plugin switches on a 100-frame look-ahead and asks for a restart.
    rig.latency.store(100, Ordering::Release);
    rig.restart.store(true, Ordering::Release);
    assert_eq!(rig.host.pending_restarts().unwrap(), [rig.handle]);
    let restarts = rig.host.restart_pending_in_place().unwrap();
    assert_eq!(
        restarts,
        [PluginRestart {
            handle: rig.handle,
            node_id: NodeId(2),
            from_frames: 0,
            to_frames: 100,
        }]
    );
    // The old processor was gone before the plugin was reconfigured.
    assert_eq!(
        *rig.log.lock().unwrap(),
        ["deactivate", "activate attached=false"]
    );
    assert!(rig.host.pending_restarts().unwrap().is_empty());
    assert!(rig.host.restart_pending_in_place().unwrap().is_empty());

    // The same kernel, still inside the graph, now reports the new latency.
    assert_eq!(
        exec.refresh_latency(),
        Some(LatencyChange {
            node: NodeId(2),
            from_frames: 0,
            to_frames: 100,
        })
    );
    assert_eq!(exec.total_latency_frames(), 100);
    exec.reset_all(RATE);
    // Delayed by the plugin and aligned again by the graph: both tracks'
    // clicks still coincide on the timeline.
    assert_eq!(
        non_zero(&render(&topo, &mut exec, 1000)),
        [(0, 1.5), (300, 1.5)]
    );
}

#[test]
fn a_restart_without_a_live_kernel_is_left_to_reactivate() {
    let (mut rig, kernel) = rig(10);
    drop(kernel);
    rig.restart.store(true, Ordering::Release);
    assert_eq!(rig.host.pending_restarts().unwrap(), [rig.handle]);
    assert!(rig.host.restart_pending_in_place().unwrap().is_empty());
    assert_eq!(
        rig.host.restart_in_place(rig.handle),
        Err(HostError::NotActive)
    );
    rig.latency.store(20, Ordering::Release);
    let kernel = rig.host.reactivate(rig.handle).unwrap();
    assert_eq!(kernel.latency_frames(), 20);
}

#[test]
fn a_failed_reactivation_is_an_error_and_the_kernel_renders_silence() {
    let (mut rig, mut kernel) = rig(0);
    rig.restart.store(true, Ordering::Release);
    rig.fail_activation.store(true, Ordering::Release);
    assert_eq!(
        rig.host.restart_pending_in_place(),
        Err(HostError::ActivateFailed)
    );
    let input = [0.5_f32; 64];
    let (mut left, mut right) = ([9.0_f32; 64], [9.0_f32; 64]);
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[&input, &input],
        sidechain: &[],
        outputs: &mut outputs,
        frames: 64,
    };
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(64 * 40),
        start_frame: 0,
        frames: 64,
    };
    let _ = kernel.process(transport, &[], &mut audio);
    assert_eq!(left, [0.0; 64]);
    // The plugin is inactive, so neither restart path applies.
    assert_eq!(
        rig.host.restart_in_place(rig.handle),
        Err(HostError::NotActive)
    );
}

#[test]
fn processing_a_block_never_allocates_after_a_restart() {
    let (mut rig, mut kernel) = rig(4);
    rig.latency.store(8, Ordering::Release);
    rig.restart.store(true, Ordering::Release);
    rig.host.restart_in_place(rig.handle).unwrap();
    assert_eq!(kernel.latency_frames(), 8);
    let input = [0.5_f32; 64];
    let (mut left, mut right) = ([0.0_f32; 64], [0.0_f32; 64]);
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(64 * 40),
        start_frame: 0,
        frames: 64,
    };
    let ops = crate::test_alloc::heap_ops_during(|| {
        let mut outputs = [&mut left[..], &mut right[..]];
        let mut audio = AudioBlock {
            inputs: &[&input, &input],
            sidechain: &[],
            outputs: &mut outputs,
            frames: 64,
        };
        let _ = kernel.process(transport, &[], &mut audio);
    });
    assert_eq!(ops, 0);
    // Delayed by the new processor's eight frames.
    assert_eq!(left[..8], [0.0; 8]);
    assert_eq!(left[8..], [0.5; 56]);
}

/// Two plugins ask to restart in the same poll and the first cannot be
/// activated again: the second still restarts and reports its latency, the
/// failure is returned, and the failed plugin is not retried.
#[test]
fn one_failed_restart_does_not_hold_back_the_others() {
    let mut host = MainThreadHost::new();
    let config = ActivationConfig {
        sample_rate: RATE,
        max_block_frames: 256,
        offline: true,
    };
    let mut plugins = Vec::new();
    for node in [NodeId(2), NodeId(5)] {
        let latency = Arc::new(AtomicU32::new(0));
        let restart = Arc::new(AtomicBool::new(false));
        let fail_activation = Arc::new(AtomicBool::new(false));
        let handle = host
            .attach(Box::new(DelayController {
                spec: device(node, DeviceCategory::ExternalPlugin).spec,
                latency: latency.clone(),
                restart: restart.clone(),
                attached: Arc::new(AtomicBool::new(false)),
                log: Arc::new(Mutex::new(Vec::new())),
                fail_activation: fail_activation.clone(),
            }))
            .unwrap();
        let kernel = host.activate(handle, config, node, 0).unwrap();
        plugins.push((handle, latency, restart, fail_activation, kernel));
    }
    plugins.sort_by_key(|p| p.0);
    let [failing, healthy] = &plugins[..] else {
        unreachable!()
    };
    failing.3.store(true, Ordering::Release);
    for (_, latency, restart, ..) in [failing, healthy] {
        latency.store(32, Ordering::Release);
        restart.store(true, Ordering::Release);
    }

    assert_eq!(
        host.restart_pending_in_place(),
        Err(HostError::ActivateFailed)
    );
    assert_eq!(healthy.4.latency_frames(), 32);
    assert_eq!(failing.4.latency_frames(), 0);
    // The failed plugin is inactive now; nothing is pending any more.
    assert!(host.pending_restarts().unwrap().is_empty());
    assert_eq!(host.restart_pending_in_place(), Ok(Vec::new()));
}
