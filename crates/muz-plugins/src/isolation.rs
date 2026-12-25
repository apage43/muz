//! Out-of-process plugin hosting for offline renders.
//!
//! [`IsolatedPluginKernel`] runs one external plugin in a child process (`mz
//! plugin-host`, which calls [`serve_plugin_host_stdio`]) and
//! exchanges one framed message per block with it over pipes. A plugin that
//! crashes, hangs or garbles the protocol takes only the child down: the kernel
//! renders silence from then on and records an [`IsolationError`] in its
//! [`PluginHealth`], which the render owner checks after rendering to fail the
//! render. Every block is a blocking round trip, so this is for offline
//! renders only, never a live audio callback.
//!
//! The child's original `stdout` carries the protocol; its file descriptor 1
//! is pointed at `stderr` before the plugin loads, so anything a plugin prints
//! cannot corrupt the stream. The parent skips everything before a fixed
//! preamble.

use crate::host::{
    ActivationConfig, MainThreadHost, ParamMapping, ParamSlot, PluginError, PluginHandle,
    RenderMode, resolve_param_key,
};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::{
    DeviceInstanceSpec, DeviceSpec, FormSpine, GestureEvent, NodeId, ParamIdx, RenderHorizon,
    TransportSlice,
};
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Longest wait for the child to load and activate the plugin.
pub const DEFAULT_LOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest wait for one block.
pub const DEFAULT_BLOCK_TIMEOUT: Duration = Duration::from_secs(60);

const PREAMBLE: &[u8; 8] = b"MZPLUGH1";
/// Bytes a child may print before the preamble.
const MAX_PREAMBLE_SKIP: usize = 1 << 20;
const MAX_JSON_BYTES: usize = 64 << 20;
const MAX_AUDIO_SAMPLES: usize = 64 << 20;
const STDERR_TAIL: usize = 4096;
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Why an out-of-process plugin could not start or stopped working.
#[derive(Debug)]
pub enum IsolationError {
    Spawn {
        program: PathBuf,
        source: io::Error,
    },
    /// The child could not load or activate the plugin. `detail` is its typed
    /// [`PluginError`], which does not cross the process boundary, in `Debug`
    /// form.
    Load {
        detail: String,
    },
    /// The child exited, or closed its pipes, while the plugin was in use.
    Crashed {
        status: Option<ExitStatus>,
        stderr: String,
    },
    /// The child did not answer within the timeout and was killed.
    Timeout {
        waited: Duration,
        stderr: String,
    },
    /// The child answered something other than the protocol expects.
    Protocol {
        detail: String,
    },
    /// The plugin asked to restart (for example because its latency
    /// changed) and could not be activated again. `detail` is the child's
    /// typed [`PluginError`] in `Debug` form.
    Restart {
        detail: String,
    },
}

impl std::fmt::Display for IsolationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { program, source } => write!(
                f,
                "could not start plugin host `{}`: {source}",
                program.display()
            ),
            Self::Load { detail } => write!(f, "could not load plugin: {detail}"),
            Self::Crashed { status, stderr } => {
                f.write_str("plugin host process exited unexpectedly")?;
                if let Some(status) = status {
                    write!(f, " ({status})")?;
                }
                let stderr = stderr.trim();
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            Self::Timeout { waited, stderr } => {
                write!(f, "plugin host timed out after {waited:?}")?;
                let stderr = stderr.trim();
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            Self::Protocol { detail } => write!(f, "plugin host protocol error: {detail}"),
            Self::Restart { detail } => write!(f, "plugin restart failed: {detail}"),
        }
    }
}

impl std::error::Error for IsolationError {}

/// Shared view of whether an [`IsolatedPluginKernel`] is still working, kept
/// by the render owner while the kernel itself is boxed inside the graph.
#[derive(Clone, Debug, Default)]
pub struct PluginHealth(Arc<Mutex<Option<Arc<IsolationError>>>>);

impl PluginHealth {
    /// The first failure, if any.
    pub fn failure(&self) -> Option<Arc<IsolationError>> {
        self.0.lock().map_or(None, |slot| slot.clone())
    }

    /// `Err` with the first failure, so a render that used the kernel fails.
    pub fn check(&self) -> Result<(), Arc<IsolationError>> {
        self.failure().map_or(Ok(()), Err)
    }

    fn record(&self, error: IsolationError) {
        if let Ok(mut slot) = self.0.lock()
            && slot.is_none()
        {
            *slot = Some(Arc::new(error));
        }
    }
}

// ----------------------------------------------------------------------------
// Wire format: [u32 json bytes][u32 audio samples][json][f32 LE samples]
// ----------------------------------------------------------------------------

#[derive(Clone, Copy, Serialize, Deserialize)]
struct WireConfig {
    sample_rate: u32,
    max_block_frames: u32,
    offline: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum WireMapping {
    Plain,
    Integer,
    NormalizedSteps(u32),
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct WireSlot {
    native_id: u32,
    min: f64,
    max: f64,
    mapping: WireMapping,
    writable: bool,
    per_voice: bool,
}

impl From<&ParamSlot> for WireSlot {
    fn from(slot: &ParamSlot) -> Self {
        Self {
            native_id: slot.native_id,
            min: slot.min,
            max: slot.max,
            mapping: match slot.mapping {
                ParamMapping::Plain => WireMapping::Plain,
                ParamMapping::Integer => WireMapping::Integer,
                ParamMapping::NormalizedSteps(n) => WireMapping::NormalizedSteps(n),
            },
            writable: slot.writable,
            per_voice: slot.per_voice,
        }
    }
}

impl From<WireSlot> for ParamSlot {
    fn from(slot: WireSlot) -> Self {
        Self {
            native_id: slot.native_id,
            // The cookie is a pointer in the child's address space.
            cookie: 0,
            min: slot.min,
            max: slot.max,
            mapping: match slot.mapping {
                WireMapping::Plain => ParamMapping::Plain,
                WireMapping::Integer => ParamMapping::Integer,
                WireMapping::NormalizedSteps(n) => ParamMapping::NormalizedSteps(n),
            },
            writable: slot.writable,
            per_voice: slot.per_voice,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Load {
        device: Box<DeviceInstanceSpec>,
        config: WireConfig,
        node_id: NodeId,
        input_digest: u64,
    },
    InitialParams {
        values: Vec<(ParamIdx, f32)>,
    },
    MeterMap {
        spine: Box<FormSpine>,
    },
    Reset {
        sample_rate: u32,
    },
    /// Audio: `inputs` then `sidechain` channels of `frames` samples each.
    Process {
        transport: TransportSlice,
        events: Vec<GestureEvent>,
        frames: u32,
        inputs: u16,
        sidechain: u16,
        outputs: u16,
    },
    Shutdown,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Loaded {
        render_mode: Option<RenderMode>,
        spec: Box<DeviceSpec>,
        slots: Vec<WireSlot>,
        latency_frames: u32,
        unheard_lanes: Vec<u16>,
    },
    Failed {
        detail: String,
    },
    Done,
    /// Audio: `channels` channels of the block's frames. `latency_frames` is
    /// the plugin's new latency when it restarted after the block.
    Output {
        channels: u16,
        #[serde(default)]
        latency_frames: Option<u32>,
        /// Events the block had no room for.
        dropped_events: u64,
    },
    /// The plugin asked to restart after the block and could not be
    /// activated again; the block's audio is still attached.
    RestartFailed {
        channels: u16,
        detail: String,
    },
}

fn write_frame(out: &mut impl Write, message: &impl Serialize, audio: &[f32]) -> io::Result<()> {
    let json = serde_json::to_vec(message).map_err(io::Error::other)?;
    let json_len = u32::try_from(json.len()).map_err(io::Error::other)?;
    let audio_len = u32::try_from(audio.len()).map_err(io::Error::other)?;
    out.write_all(&json_len.to_le_bytes())?;
    out.write_all(&audio_len.to_le_bytes())?;
    out.write_all(&json)?;
    let mut bytes = Vec::with_capacity(audio.len() * 4);
    for sample in audio {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    out.write_all(&bytes)?;
    out.flush()
}

/// `Ok(None)` at a clean end of stream.
fn read_frame(input: &mut impl Read) -> io::Result<Option<(Vec<u8>, Vec<f32>)>> {
    let mut header = [0_u8; 8];
    match input.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let json_len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let audio_len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if json_len > MAX_JSON_BYTES || audio_len > MAX_AUDIO_SAMPLES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut json = vec![0_u8; json_len];
    input.read_exact(&mut json)?;
    let mut bytes = vec![0_u8; audio_len * 4];
    input.read_exact(&mut bytes)?;
    let audio = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Ok(Some((json, audio)))
}

/// Consumes bytes up to and including the preamble.
fn skip_to_preamble(input: &mut impl Read) -> io::Result<()> {
    let mut window = [0_u8; 8];
    let mut seen = 0_usize;
    let mut byte = [0_u8; 1];
    loop {
        input.read_exact(&mut byte)?;
        window.rotate_left(1);
        window[7] = byte[0];
        seen += 1;
        if seen >= 8 && &window == PREAMBLE {
            return Ok(());
        }
        if seen > MAX_PREAMBLE_SKIP {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "no preamble"));
        }
    }
}

// ----------------------------------------------------------------------------
// Parent side
// ----------------------------------------------------------------------------

type Frame = io::Result<Option<(Vec<u8>, Vec<f32>)>>;

/// An external plugin hosted in a child process, driven as an `AudioKernel`.
pub struct IsolatedPluginKernel {
    node_id: NodeId,
    input_digest: u64,
    latency_frames: u32,
    render_mode: Option<RenderMode>,
    sample_rate: u32,
    spec: DeviceSpec,
    slots: Vec<ParamSlot>,
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    replies: Receiver<Frame>,
    stderr: Arc<Mutex<String>>,
    health: PluginHealth,
    unheard_lanes: Vec<u16>,
    dropped_events: Arc<AtomicU64>,
    block_timeout: Duration,
    failed: bool,
    scratch: Vec<f32>,
}

impl IsolatedPluginKernel {
    /// Hosts the plugin `device` names in a child started from `command` (a
    /// process that calls [`serve_plugin_host_stdio`], such as `mz
    /// plugin-host`), loaded with its state and parameters and activated with
    /// `config`. The command's `stdin`, `stdout` and `stderr` are replaced by
    /// pipes.
    pub fn spawn_command(
        mut command: Command,
        device: &DeviceInstanceSpec,
        config: ActivationConfig,
        node_id: NodeId,
        input_digest: u64,
    ) -> Result<Self, IsolationError> {
        let config = config.validate().map_err(|e| IsolationError::Load {
            detail: format!("{:?}", PluginError::Host(e)),
        })?;
        let program = PathBuf::from(command.get_program());
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| IsolationError::Spawn { program, source })?;
        let (stdin, stdout, stderr_pipe) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr_pipe)) = (stdin, stdout, stderr_pipe) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(IsolationError::Protocol {
                detail: "plugin host pipes unavailable".into(),
            });
        };
        let stderr = Arc::new(Mutex::new(String::new()));
        let tail = stderr.clone();
        thread::spawn(move || keep_tail(stderr_pipe, &tail));
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            if let Err(e) = skip_to_preamble(&mut stdout) {
                let _ = sender.send(Err(e));
                return;
            }
            loop {
                let frame = read_frame(&mut stdout);
                let end = !matches!(frame, Ok(Some(_)));
                if sender.send(frame).is_err() || end {
                    return;
                }
            }
        });
        let mut kernel = Self {
            node_id,
            input_digest,
            latency_frames: 0,
            render_mode: None,
            sample_rate: config.sample_rate,
            spec: DeviceSpec {
                type_id: String::new(),
                category: device.spec.category,
                audio_in_channels: 0,
                audio_out_channels: 0,
                sidechain_in_channels: 0,
                params: Vec::new(),
                supports_exact_checkpoint: false,
            },
            slots: Vec::new(),
            child: Some(child),
            stdin: Some(BufWriter::new(stdin)),
            replies,
            stderr,
            health: PluginHealth::default(),
            unheard_lanes: Vec::new(),
            dropped_events: Arc::default(),
            block_timeout: DEFAULT_BLOCK_TIMEOUT,
            failed: false,
            scratch: Vec::new(),
        };
        let request = Request::Load {
            device: Box::new(device.clone()),
            config: WireConfig {
                sample_rate: config.sample_rate,
                max_block_frames: config.max_block_frames,
                offline: config.offline,
            },
            node_id,
            input_digest,
        };
        match kernel.round_trip(&request, &[], DEFAULT_LOAD_TIMEOUT) {
            Ok((
                Reply::Loaded {
                    render_mode,
                    spec,
                    slots,
                    latency_frames,
                    unheard_lanes,
                },
                _,
            )) => {
                kernel.render_mode = render_mode;
                kernel.spec = *spec;
                kernel.slots = slots.into_iter().map(ParamSlot::from).collect();
                kernel.latency_frames = latency_frames;
                kernel.unheard_lanes = unheard_lanes;
                Ok(kernel)
            }
            Ok((Reply::Failed { detail }, _)) => Err(IsolationError::Load { detail }),
            Ok(_) => Err(kernel.protocol_failure("unexpected reply to load request")),
            Err(error) => Err(error),
        }
    }

    /// Mode the child actually negotiated during activation.
    pub fn render_mode(&self) -> Option<RenderMode> {
        self.render_mode
    }

    /// Sets the longest wait for one block (default [`DEFAULT_BLOCK_TIMEOUT`]).
    pub fn set_block_timeout(&mut self, timeout: Duration) {
        self.block_timeout = timeout;
    }

    /// Shared failure state; check it after rendering.
    pub fn health(&self) -> PluginHealth {
        self.health.clone()
    }

    /// Per-note expression lanes the plugin has no input for, ascending.
    pub fn unheard_lanes(&self) -> &[u16] {
        &self.unheard_lanes
    }

    /// Like `HostedPluginKernel::dropped_event_count`.
    pub fn dropped_event_count(&self) -> Arc<AtomicU64> {
        self.dropped_events.clone()
    }

    /// The plugin's device schema as the child loaded it.
    pub fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    /// Resolves an automation key like [`MainThreadHost::resolve_param`].
    pub fn resolve_param(&self, key: &str) -> Result<ParamIdx, PluginError> {
        resolve_param_key(&self.spec.params, &self.slots, key)
    }

    /// Like `HostedPluginKernel::set_initial_params`. Call before rendering.
    pub fn set_initial_params(&mut self, values: &[(ParamIdx, f32)]) {
        let request = Request::InitialParams {
            values: values.to_vec(),
        };
        self.control(&request);
    }

    /// Like `HostedPluginKernel::set_meter_map`. Call before rendering.
    pub fn set_meter_map(&mut self, spine: &FormSpine) {
        let request = Request::MeterMap {
            spine: Box::new(spine.clone()),
        };
        self.control(&request);
    }

    pub fn set_input_digest(&mut self, input_digest: u64) {
        self.input_digest = input_digest;
    }

    fn control(&mut self, request: &Request) {
        if self.failed {
            return;
        }
        match self.round_trip(request, &[], self.block_timeout) {
            Ok((Reply::Done, _)) => {}
            Ok((Reply::Failed { detail }, _)) => self.fail(IsolationError::Load { detail }),
            Ok(_) => {
                let error = self.protocol_failure("unexpected reply to control message");
                self.fail(error);
            }
            Err(error) => self.fail(error),
        }
    }

    fn stderr_tail(&self) -> String {
        self.stderr.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn protocol_failure(&mut self, detail: &str) -> IsolationError {
        self.stop_child();
        IsolationError::Protocol {
            detail: detail.into(),
        }
    }

    /// Kills the child if it still runs and returns how it ended.
    fn stop_child(&mut self) -> Option<ExitStatus> {
        self.stdin = None;
        let mut child = self.child.take()?;
        let deadline = Instant::now() + EXIT_GRACE;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                _ => break,
            }
        }
        let _ = child.kill();
        child.wait().ok()
    }

    fn crashed(&mut self) -> IsolationError {
        let status = self.stop_child();
        // Give the stderr reader a moment to collect the last words.
        thread::sleep(Duration::from_millis(20));
        IsolationError::Crashed {
            status,
            stderr: self.stderr_tail(),
        }
    }

    fn round_trip(
        &mut self,
        request: &Request,
        audio: &[f32],
        timeout: Duration,
    ) -> Result<(Reply, Vec<f32>), IsolationError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(self.crashed());
        };
        if write_frame(stdin, request, audio).is_err() {
            return Err(self.crashed());
        }
        match self.replies.recv_timeout(timeout) {
            Ok(Ok(Some((json, audio)))) => match serde_json::from_slice::<Reply>(&json) {
                Ok(reply) => Ok((reply, audio)),
                Err(e) => Err(self.protocol_failure(&e.to_string())),
            },
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => Err(self.crashed()),
            Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidData => {
                Err(self.protocol_failure(&e.to_string()))
            }
            Ok(Err(_)) => Err(self.crashed()),
            Err(RecvTimeoutError::Timeout) => {
                self.stop_child();
                Err(IsolationError::Timeout {
                    waited: timeout,
                    stderr: self.stderr_tail(),
                })
            }
        }
    }

    fn fail(&mut self, error: IsolationError) {
        self.failed = true;
        self.stop_child();
        self.health.record(error);
    }
}

impl Drop for IsolatedPluginKernel {
    fn drop(&mut self) {
        if let Some(stdin) = self.stdin.as_mut() {
            let _ = write_frame(stdin, &Request::Shutdown, &[]);
        }
        self.stop_child();
    }
}

fn keep_tail(mut source: impl Read, tail: &Mutex<String>) {
    let mut chunk = [0_u8; 1024];
    while let Ok(n @ 1..) = source.read(&mut chunk) {
        if let Ok(mut tail) = tail.lock() {
            tail.push_str(&String::from_utf8_lossy(&chunk[..n]));
            let excess = tail.len().saturating_sub(STDERR_TAIL);
            if excess > 0 {
                let cut = (excess..tail.len())
                    .find(|&i| tail.is_char_boundary(i))
                    .unwrap_or(tail.len());
                tail.drain(..cut);
            }
        }
    }
}

fn silence(audio: &mut AudioBlock<'_>) {
    for channel in audio.outputs.iter_mut() {
        let frames = audio.frames.min(channel.len());
        channel[..frames].fill(0.0);
    }
}

/// Copies `channels` rendered channels of `audio.frames` samples each into
/// the block, silencing any further outputs.
fn copy_output(audio: &mut AudioBlock<'_>, channels: u16, samples: &[f32]) {
    let frames = audio.frames;
    for (channel, rendered) in audio.outputs.iter_mut().zip(samples.chunks(frames.max(1))) {
        let n = frames.min(channel.len());
        channel[..n].copy_from_slice(&rendered[..n]);
    }
    for channel in audio.outputs.iter_mut().skip(usize::from(channels)) {
        let n = frames.min(channel.len());
        channel[..n].fill(0.0);
    }
}

impl SnapshotBlob for IsolatedPluginKernel {
    fn snapshot_byte_len(&self) -> usize {
        0
    }

    fn write_snapshot(&self, _rate: u32, _dst: &mut [u8]) -> Result<usize, SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }

    fn read_snapshot(&mut self, _rate: u32, _src: &[u8]) -> Result<(), SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }
}

impl AudioKernel for IsolatedPluginKernel {
    fn node_id(&self) -> NodeId {
        self.node_id
    }

    fn latency_frames(&self) -> u32 {
        self.latency_frames
    }

    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::OpaqueCachedStem {
            input_digest: self.input_digest,
        }
    }

    fn reset(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate;
        self.control(&Request::Reset { sample_rate });
    }

    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let before = self.latency_frames;
        self.render(transport, events, audio);
        ProcessStatus::SOUNDING.with_latency_change(self.latency_frames != before)
    }
}

impl IsolatedPluginKernel {
    fn render(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) {
        if self.failed {
            silence(audio);
            return;
        }
        let frames = audio.frames;
        let mut payload = std::mem::take(&mut self.scratch);
        payload.clear();
        for channel in audio.inputs.iter().chain(audio.sidechain) {
            let available = channel.len().min(frames);
            payload.extend_from_slice(&channel[..available]);
            payload.resize(payload.len() + frames - available, 0.0);
        }
        let request = Request::Process {
            transport,
            events: events.to_vec(),
            frames: frames as u32,
            inputs: audio.inputs.len() as u16,
            sidechain: audio.sidechain.len() as u16,
            outputs: audio.outputs.len() as u16,
        };
        let reply = self.round_trip(&request, &payload, self.block_timeout);
        self.scratch = payload;
        match reply {
            Ok((
                Reply::Output {
                    channels,
                    latency_frames,
                    dropped_events,
                },
                samples,
            )) if samples.len() == usize::from(channels) * frames => {
                copy_output(audio, channels, &samples);
                self.dropped_events
                    .fetch_add(dropped_events, Ordering::Relaxed);
                // Reported to the graph from `process`.
                if let Some(latency_frames) = latency_frames {
                    self.latency_frames = latency_frames;
                }
            }
            Ok((Reply::RestartFailed { channels, detail }, samples))
                if samples.len() == usize::from(channels) * frames =>
            {
                copy_output(audio, channels, &samples);
                self.fail(IsolationError::Restart { detail });
            }
            Ok(_) => {
                let error = self.protocol_failure("unexpected reply to audio block");
                self.fail(error);
                silence(audio);
            }
            Err(error) => {
                self.fail(error);
                silence(audio);
            }
        }
    }
}

// ----------------------------------------------------------------------------
// Child side
// ----------------------------------------------------------------------------

/// Serves one plugin over `input` / `output` until `Shutdown` or end of input.
/// `load` loads the plugin a device names into `host`; the executable passes
/// [`MainThreadHost::load_device`].
pub fn serve_plugin_host(
    mut input: impl Read,
    mut output: impl Write,
    load: impl FnOnce(&mut MainThreadHost, &DeviceInstanceSpec) -> Result<PluginHandle, PluginError>,
) -> io::Result<()> {
    output.write_all(PREAMBLE)?;
    output.flush()?;
    let reply = |output: &mut dyn Write, reply: &Reply, audio: &[f32]| {
        write_frame(&mut BufWriter::new(output), reply, audio)
    };
    let mut host = MainThreadHost::new();
    let Some((json, _)) = read_frame(&mut input)? else {
        return Ok(());
    };
    let Request::Load {
        device,
        config,
        node_id,
        input_digest,
    } = serde_json::from_slice(&json).map_err(io::Error::other)?
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected load request",
        ));
    };
    let config = ActivationConfig {
        sample_rate: config.sample_rate,
        max_block_frames: config.max_block_frames,
        offline: config.offline,
    };
    let loaded = load(&mut host, &device).and_then(|handle| {
        let kernel = host.activate(handle, config, node_id, input_digest)?;
        let spec = host.spec(handle)?;
        let slots = host.param_slots(handle)?;
        let mode = host.render_mode(handle)?;
        let unheard_lanes = host.unheard_lanes(handle)?;
        Ok((handle, kernel, spec, slots, mode, unheard_lanes))
    });
    let (handle, mut kernel, spec, slots, render_mode, unheard_lanes) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            let detail = format!("{error:?}");
            return reply(&mut output, &Reply::Failed { detail }, &[]);
        }
    };
    reply(
        &mut output,
        &Reply::Loaded {
            render_mode,
            spec: Box::new(spec),
            slots: slots.iter().map(WireSlot::from).collect(),
            latency_frames: kernel.latency_frames(),
            unheard_lanes,
        },
        &[],
    )?;
    let dropped = kernel.dropped_event_count();
    let mut rendered = Vec::new();
    while let Some((json, audio)) = read_frame(&mut input)? {
        match serde_json::from_slice(&json).map_err(io::Error::other)? {
            Request::Process {
                transport,
                events,
                frames,
                inputs,
                sidechain,
                outputs,
            } => {
                let frames = frames as usize;
                let (inputs, sidechain, outputs) = (
                    usize::from(inputs),
                    usize::from(sidechain),
                    usize::from(outputs),
                );
                if audio.len() != (inputs + sidechain) * frames {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "short block"));
                }
                let channels: Vec<&[f32]> = audio.chunks(frames.max(1)).collect();
                let (input_channels, side_channels) = channels.split_at(inputs.min(channels.len()));
                rendered.clear();
                rendered.resize(outputs * frames, 0.0);
                let mut output_channels: Vec<&mut [f32]> =
                    rendered.chunks_mut(frames.max(1)).take(outputs).collect();
                let _ = kernel.process(
                    transport,
                    &events,
                    &mut AudioBlock {
                        inputs: input_channels,
                        sidechain: side_channels,
                        outputs: &mut output_channels,
                        frames,
                    },
                );
                let channels = u16::try_from(outputs).unwrap_or(u16::MAX);
                // A restart the plugin asked for is served between blocks,
                // and its new latency travels with the block's audio.
                let message = match host.restart_pending_in_place() {
                    Ok(restarts) => Reply::Output {
                        channels,
                        latency_frames: restarts.last().map(|r| r.to_frames),
                        dropped_events: dropped.swap(0, Ordering::Relaxed),
                    },
                    Err(error) => Reply::RestartFailed {
                        channels,
                        detail: format!("{:?}", PluginError::Host(error)),
                    },
                };
                reply(&mut output, &message, &rendered)?;
            }
            Request::InitialParams { values } => {
                kernel.set_initial_params(&values);
                reply(&mut output, &Reply::Done, &[])?;
            }
            Request::MeterMap { spine } => {
                kernel.set_meter_map(&spine);
                reply(&mut output, &Reply::Done, &[])?;
            }
            Request::Reset { sample_rate } => {
                kernel.reset(sample_rate);
                reply(&mut output, &Reply::Done, &[])?;
            }
            Request::Shutdown => break,
            Request::Load { .. } => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "second load"));
            }
        }
    }
    drop(kernel);
    let _ = host.unload(handle);
    Ok(())
}

/// [`serve_plugin_host`] on the process's `stdin` and original `stdout`,
/// with file descriptor 1 redirected to `stderr` first so a plugin that
/// prints cannot corrupt the protocol.
pub fn serve_plugin_host_stdio(
    load: impl FnOnce(&mut MainThreadHost, &DeviceInstanceSpec) -> Result<PluginHandle, PluginError>,
) -> io::Result<()> {
    let protocol = reserve_stdout()?;
    serve_plugin_host(io::stdin().lock(), protocol, load)
}

/// Reserve the original stdout for a single-purpose process's structured output.
/// Leave fd 1 redirected through exit, including buffered C output and destructors.
pub fn reserve_stdout() -> io::Result<std::fs::File> {
    use std::os::fd::AsFd;
    let mut stdout = io::stdout().lock();
    stdout.flush()?;
    let output = stdout.as_fd().try_clone_to_owned()?;
    // SAFETY: dup2 replaces fd 1 atomically. Both standard streams stay open.
    if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(output.into())
}

#[cfg(test)]
#[allow(non_snake_case)]
mod P_plugins_isolation;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_clap_restart;
