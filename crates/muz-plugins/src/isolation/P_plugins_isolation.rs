//! A plugin hosted out of process renders like an in-process one, and a
//! plugin that crashes, hangs or fails to load takes down only its child.
//!
//! The child is this test binary re-run on [`child_host`] with
//! [`CHILD_MODE_ENV`] naming how its stub plugin behaves.

use super::*;
use crate::editor::{EditorError, ParentWindowHandle, PluginEditorSession};
use crate::host::{
    Activation, Attachment, HostError, PluginBlock, PluginController, PluginEvent, PluginProcessor,
};
use muz_types::{DeviceCategory, ParamScale, ParamSpec, ScoreTick, VoiceMode};
use std::sync::atomic::{AtomicBool, Ordering};

const CHILD_MODE_ENV: &str = "MZ_P_PLUGINS_ISOLATION_CHILD";
const LATENCY: u32 = 33;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ok,
    Crash,
    Hang,
    /// Loses three events a block and hears neither expression nor pressure.
    Lossy,
    /// Dies while the child loads and activates it.
    CrashOnLoad,
}

/// Multiplies its input by a gain parameter (initially 2).
struct Stub {
    mode: Mode,
    gain: f32,
    _attachment: Attachment,
}

impl PluginProcessor for Stub {
    fn reset(&mut self) {}

    fn process(&mut self, block: PluginBlock<'_, '_>) {
        match self.mode {
            Mode::Ok | Mode::CrashOnLoad => {}
            Mode::Lossy => {
                block.dropped.fetch_add(3, Ordering::Relaxed);
            }
            // SAFETY: deliberately kills the child process, past the handler
            // `std` installs for stack overflows.
            Mode::Crash => unsafe {
                libc::signal(libc::SIGSEGV, libc::SIG_DFL);
                libc::raise(libc::SIGSEGV);
            },
            Mode::Hang => thread::sleep(Duration::from_secs(30)),
        }
        for timed in block.events {
            if let PluginEvent::Param { value, .. } = timed.event {
                self.gain = value as f32;
            }
        }
        let range = block.offset..block.offset + block.frames;
        for (out, input) in block.audio.outputs.iter_mut().zip(block.audio.inputs) {
            for (o, i) in out[range.clone()].iter_mut().zip(&input[range.clone()]) {
                *o = i * self.gain;
            }
        }
    }
}

struct StubController {
    mode: Mode,
    spec: DeviceSpec,
    attached: Arc<AtomicBool>,
}

impl PluginController for StubController {
    fn render_mode(&self) -> Option<RenderMode> {
        Some(RenderMode::RealtimeRequired)
    }
    fn unheard_lanes(&self) -> Vec<u16> {
        match self.mode {
            Mode::Lossy => vec![2, 7],
            _ => Vec::new(),
        }
    }
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }
    fn param_slots(&self) -> Arc<[ParamSlot]> {
        Arc::from([ParamSlot {
            native_id: 7,
            cookie: 0,
            min: 0.0,
            max: 10.0,
            mapping: ParamMapping::Plain,
            writable: true,
            per_voice: false,
        }])
    }
    fn activate(&mut self, _: ActivationConfig) -> Result<Activation, HostError> {
        if self.mode == Mode::CrashOnLoad {
            // SAFETY: deliberately kills the child process.
            unsafe { libc::abort() };
        }
        // Plugins print; the protocol must survive it.
        let noise = b"plugin chatter on stdout\n";
        // SAFETY: writes a static buffer to file descriptor 1.
        unsafe { libc::write(libc::STDOUT_FILENO, noise.as_ptr().cast(), noise.len()) };
        let (attachment, attached) = Attachment::new();
        self.attached = attached;
        Ok(Activation {
            processor: Box::new(Stub {
                mode: self.mode,
                gain: 2.0,
                _attachment: attachment,
            }),
            latency_frames: LATENCY,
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
}

fn spec() -> DeviceSpec {
    DeviceSpec {
        type_id: "clap:stub".into(),
        category: DeviceCategory::ExternalPlugin,
        audio_in_channels: 2,
        audio_out_channels: 2,
        sidechain_in_channels: 0,
        params: vec![ParamSpec {
            domain: Default::default(),
            index: ParamIdx(0),
            id: "7".into(),
            label: "gain".into(),
            scale: ParamScale::Linear {
                min: 0.0,
                max: 10.0,
            },
            default_value: 2.0,
            automatable: true,
            per_voice: false,
        }],
        supports_exact_checkpoint: false,
    }
}

fn device() -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(3),
        path: "fx/stub".into(),
        spec: spec(),
        param_values: Vec::new(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: Some("/nonexistent/Stub.clap".into()),
        plugin_bundle_id: None,
        extra: None,
    }
}

/// The child process. Does nothing unless spawned by [`spawn`].
#[test]
fn child_host() {
    let Some(mode) = std::env::var_os(CHILD_MODE_ENV) else {
        return;
    };
    let mode = match mode.to_str() {
        Some("ok") => Some(Mode::Ok),
        Some("crash") => Some(Mode::Crash),
        Some("hang") => Some(Mode::Hang),
        Some("lossy") => Some(Mode::Lossy),
        Some("crash_on_load") => Some(Mode::CrashOnLoad),
        _ => None,
    };
    let served = serve_plugin_host_stdio(|host, device| match mode {
        Some(mode) => Ok(host.attach(Box::new(StubController {
            mode,
            spec: device.spec.clone(),
            attached: Arc::new(AtomicBool::new(false)),
        }))?),
        None => Err(PluginError::MissingPluginReference),
    });
    std::process::exit(i32::from(served.is_err()));
}

fn spawn(mode: &str) -> Result<IsolatedPluginKernel, IsolationError> {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "isolation::P_plugins_isolation::child_host",
            "--test-threads=1",
        ])
        .env(CHILD_MODE_ENV, mode);
    IsolatedPluginKernel::spawn_command(
        command,
        &device(),
        ActivationConfig::default(),
        NodeId(3),
        11,
    )
}

/// Left output channel of one block of constant input.
fn block(kernel: &mut IsolatedPluginKernel, value: f32, frames: usize) -> Vec<f32> {
    let input = vec![value; frames];
    let (mut left, mut right) = (vec![9.0; frames], vec![9.0; frames]);
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[&input, &input],
        sidechain: &[],
        outputs: &mut outputs,
        frames,
    };
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(i64::try_from(frames).unwrap() * 40),
        start_frame: 0,
        frames: frames as u32,
    };
    let _ = kernel.process(transport, &[], &mut audio);
    assert_eq!(left, right);
    left
}

#[test]
fn an_isolated_plugin_renders_like_a_hosted_one() {
    let mut kernel = spawn("ok").unwrap();
    assert_eq!(kernel.latency_frames(), LATENCY);
    assert_eq!(kernel.node_id(), NodeId(3));
    assert_eq!(kernel.render_mode(), Some(RenderMode::RealtimeRequired));
    assert_eq!(
        kernel.horizon(),
        RenderHorizon::OpaqueCachedStem { input_digest: 11 }
    );
    assert_eq!(kernel.spec(), &spec());
    assert_eq!(kernel.resolve_param("gain"), Ok(ParamIdx(0)));
    assert_eq!(kernel.resolve_param("p7"), Ok(ParamIdx(0)));
    assert!(matches!(
        kernel.resolve_param("cutoff"),
        Err(PluginError::UnknownParam { .. })
    ));

    assert_eq!(block(&mut kernel, 0.25, 64), vec![0.5; 64]);
    kernel.set_initial_params(&[(ParamIdx(0), 3.0)]);
    kernel.reset(48_000);
    assert_eq!(block(&mut kernel, 0.25, 64), vec![0.75; 64]);
    assert!(kernel.health().check().is_ok());
}

#[test]
fn a_crashing_plugin_leaves_the_render_alive_and_reports_the_crash() {
    let mut kernel = spawn("crash").unwrap();
    let health = kernel.health();
    assert!(health.check().is_ok());
    assert_eq!(block(&mut kernel, 0.25, 64), vec![0.0; 64]);
    let failure = health.check().unwrap_err();
    let IsolationError::Crashed {
        status: Some(status),
        ..
    } = &*failure
    else {
        panic!("{failure:?}");
    };
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGSEGV), "{status:?}");
    // Later blocks stay silent without touching the dead child.
    assert_eq!(block(&mut kernel, 0.25, 64), vec![0.0; 64]);
    kernel.set_initial_params(&[(ParamIdx(0), 3.0)]);
    assert!(Arc::ptr_eq(&health.failure().unwrap(), &failure));
}

#[test]
fn a_hanging_plugin_is_killed_after_the_block_timeout() {
    let mut kernel = spawn("hang").unwrap();
    kernel.set_block_timeout(Duration::from_millis(300));
    let started = Instant::now();
    assert_eq!(block(&mut kernel, 0.25, 64), vec![0.0; 64]);
    assert!(started.elapsed() < Duration::from_secs(10));
    let failure = kernel.health().failure().unwrap();
    assert!(
        matches!(&*failure, IsolationError::Timeout { waited, .. } if *waited == Duration::from_millis(300)),
        "{failure:?}"
    );
}

#[test]
fn a_plugin_that_fails_to_load_is_a_typed_error() {
    let Err(IsolationError::Load { detail }) = spawn("fail_load") else {
        panic!("expected a load failure");
    };
    assert!(detail.contains("MissingPluginReference"), "{detail}");
}

#[test]
fn a_missing_host_executable_is_a_typed_error() {
    let error = IsolatedPluginKernel::spawn_command(
        Command::new("/nonexistent/mz-plugin-host"),
        &device(),
        ActivationConfig::default(),
        NodeId(3),
        0,
    )
    .err()
    .unwrap();
    assert!(
        matches!(&error, IsolationError::Spawn { program, .. } if program == std::path::Path::new("/nonexistent/mz-plugin-host")),
        "{error:?}"
    );
}

#[test]
fn a_plugin_that_crashes_while_loading_is_a_typed_error() {
    let started = Instant::now();
    let error = spawn("crash_on_load").err().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert!(
        matches!(
            &error,
            IsolationError::Crashed { status: Some(status), .. }
                if status.signal() == Some(libc::SIGABRT)
        ),
        "{error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(30));
}

/// What the child knows of the plugin's shortcomings reaches this side.
#[test]
fn lost_events_and_unheard_lanes_come_back_from_the_child() {
    let mut kernel = spawn("ok").unwrap();
    assert!(kernel.unheard_lanes().is_empty());
    block(&mut kernel, 0.25, 64);
    assert_eq!(kernel.dropped_event_count().load(Ordering::Relaxed), 0);

    let mut kernel = spawn("lossy").unwrap();
    assert_eq!(kernel.unheard_lanes(), [2, 7]);
    let lost = kernel.dropped_event_count();
    block(&mut kernel, 0.25, 64);
    assert_eq!(lost.load(Ordering::Relaxed), 3);
    block(&mut kernel, 0.25, 64);
    assert_eq!(lost.load(Ordering::Relaxed), 6);
}
