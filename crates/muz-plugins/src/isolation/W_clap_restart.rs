//! A plugin hosted out of process that changes its latency is restarted by
//! the child between blocks, and the parent kernel reports the new latency so
//! the graph can recompensate.
//!
//! The child is this test binary re-run on [`child_host`].

use super::*;
use crate::editor::{EditorError, ParentWindowHandle, PluginEditorSession};
use crate::host::{
    Activation, Attachment, HostError, PluginBlock, PluginController, PluginProcessor,
};
use muz_types::{DeviceCategory, ScoreTick, VoiceMode};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const CHILD_ENV: &str = "MZ_W_CLAP_RESTART_CHILD";

/// Passes its input through and asks for a restart after its first block,
/// as a plugin does when its look-ahead setting changes.
struct Relatency {
    blocks: u32,
    restart: Arc<AtomicBool>,
    _attachment: Attachment,
}

impl PluginProcessor for Relatency {
    fn reset(&mut self) {}

    fn process(&mut self, block: PluginBlock<'_, '_>) {
        let range = block.offset..block.offset + block.frames;
        for (out, input) in block.audio.outputs.iter_mut().zip(block.audio.inputs) {
            out[range.clone()].copy_from_slice(&input[range.clone()]);
        }
        self.blocks += 1;
        if self.blocks == 1 {
            self.restart.store(true, Ordering::Release);
        }
    }
}

struct RelatencyController {
    spec: DeviceSpec,
    activations: u32,
    fail_second: bool,
    restart: Arc<AtomicBool>,
    attached: Arc<AtomicBool>,
    latency: AtomicU32,
}

impl PluginController for RelatencyController {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }
    fn param_slots(&self) -> Arc<[ParamSlot]> {
        Arc::from([])
    }
    fn activate(&mut self, _: ActivationConfig) -> Result<Activation, HostError> {
        self.activations += 1;
        if self.activations > 1 && self.fail_second {
            return Err(HostError::ActivateFailed);
        }
        let latency = 16 * self.activations;
        self.latency.store(latency, Ordering::Relaxed);
        self.restart.store(false, Ordering::Release);
        let (attachment, attached) = Attachment::new();
        self.attached = attached;
        Ok(Activation {
            processor: Box::new(Relatency {
                // Only the first processor asks for a restart.
                blocks: if self.activations == 1 { 0 } else { 1 },
                restart: self.restart.clone(),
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

fn device() -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(5),
        path: "fx/relatency".into(),
        spec: DeviceSpec {
            type_id: "clap:relatency".into(),
            category: DeviceCategory::ExternalPlugin,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![],
            supports_exact_checkpoint: false,
        },
        param_values: Vec::new(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: Some("/nonexistent/Relatency.clap".into()),
        plugin_bundle_id: None,
        extra: None,
    }
}

/// The child process. Does nothing unless spawned by [`spawn`].
#[test]
fn child_host() {
    let Some(mode) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let fail_second = mode == "fail";
    let served = serve_plugin_host_stdio(|host, device| {
        Ok(host.attach(Box::new(RelatencyController {
            spec: device.spec.clone(),
            activations: 0,
            fail_second,
            restart: Arc::new(AtomicBool::new(false)),
            attached: Arc::new(AtomicBool::new(false)),
            latency: AtomicU32::new(0),
        }))?)
    });
    std::process::exit(i32::from(served.is_err()));
}

fn spawn(mode: &str) -> IsolatedPluginKernel {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "isolation::W_clap_restart::child_host",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, mode);
    IsolatedPluginKernel::spawn_command(
        command,
        &device(),
        ActivationConfig::default(),
        NodeId(5),
        0,
    )
    .unwrap()
}

fn block(kernel: &mut IsolatedPluginKernel) -> Vec<f32> {
    let frames = 32;
    let input = vec![0.5_f32; frames];
    let (mut left, mut right) = (vec![9.0; frames], vec![9.0; frames]);
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[&input, &input],
        sidechain: &[],
        outputs: &mut outputs,
        frames,
        sample_rate: 48_000,
    };
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(frames as i64 * 40),
        start_frame: 0,
        frames: frames as u32,
    };
    kernel.process(transport, &[], &mut audio);
    left
}

#[test]
fn an_isolated_plugin_restarts_between_blocks_and_reports_its_new_latency() {
    let mut kernel = spawn("ok");
    assert_eq!(kernel.latency_frames(), 16);
    // The first block asks for a restart; the child serves it after the
    // block and the reply carries the new latency.
    assert_eq!(block(&mut kernel), vec![0.5; 32]);
    assert_eq!(kernel.latency_frames(), 32);
    assert_eq!(block(&mut kernel), vec![0.5; 32]);
    assert_eq!(kernel.latency_frames(), 32);
    assert!(kernel.health().check().is_ok());
}

#[test]
fn a_failed_restart_in_the_child_fails_the_kernel() {
    let mut kernel = spawn("fail");
    // The block that asked for the restart still carries its audio.
    assert_eq!(block(&mut kernel), vec![0.5; 32]);
    let failure = kernel.health().failure().unwrap();
    let IsolationError::Restart { detail } = &*failure else {
        panic!("{failure:?}");
    };
    assert!(detail.contains("ActivateFailed"), "{detail}");
    assert_eq!(block(&mut kernel), vec![0.0; 32]);
}
