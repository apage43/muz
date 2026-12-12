//! Desk keeps editable state and a handle to a control thread. Only the
//! worker process constructs a live audio graph, device and plugin host.
use super::remote_meter::{Heartbeat, Mirror};
use super::*;
use crate::daemon_link::DaemonLinkConfig;
use crate::midi_input::{MidiCommand, MidiStatus, MidiWorker};
use muz_proto::live::*;
use muz_workspace::live_process::LiveProcess;

mod bridge;
mod wire;
mod worker;
use wire::{Assets, Request, Response, local_mix, mix};
pub(super) use wire::{Effect, action};
pub(super) use worker::local_command;
pub use worker::serve_live_engine;

struct Install {
    seq: u64,
    ws: Box<CompiledWorkspace>,
    mode: SwapMode,
    mix: Option<LiveMixState>,
    frozen: BTreeMap<NodeId, FrozenInput>,
}
enum Message {
    Load(Install),
    Send(EngineCmd),
    Action(Action<Effect>),
    Recover {
        replacement: Option<Install>,
        discard: bool,
    },
}
#[derive(Default)]
struct Status {
    fault: Option<String>,
    repair: bool,
    dirty: BTreeSet<NodeId>,
    open: BTreeSet<NodeId>,
    captured: BTreeSet<NodeId>,
    midi: Vec<MidiStatus>,
}
struct Shared {
    meter: Mutex<Mirror>,
    telemetry: Arc<SharedTelemetry>,
    status: Mutex<Status>,
    stop: Arc<AtomicBool>,
    recovering: AtomicBool,
    latest: Arc<AtomicU64>,
    socket: Mutex<Option<std::os::unix::net::UnixStream>>,
}
impl Shared {
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap().take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}
pub(super) struct Proxy {
    shared: Arc<Shared>,
    sender: mpsc::Sender<Message>,
}
impl Proxy {
    pub(super) fn stop(&self) {
        self.shared.stop();
        self.send(EngineCmd::Shutdown);
    }
    pub(super) fn install(
        &self,
        seq: u64,
        ws: Box<CompiledWorkspace>,
        mode: SwapMode,
        mix: Option<LiveMixState>,
        frozen: BTreeMap<NodeId, FrozenInput>,
    ) {
        let _ = self.sender.send(Message::Load(Install {
            seq,
            ws,
            mode,
            mix,
            frozen,
        }));
    }
    pub(super) fn send(&self, cmd: EngineCmd) {
        // A cancellation must be visible while the control thread is
        // waiting for the loader's acknowledgement.
        if let EngineCmd::CancelLoad(seq) = cmd {
            if self.shared.telemetry.loaded_seq() < seq {
                self.shared
                    .telemetry
                    .cancelled_load_seq
                    .fetch_max(seq, Ordering::Release);
            }
            return;
        }
        let _ = self.sender.send(Message::Send(cmd));
    }
    pub(super) fn underrun_count(&self) -> u64 {
        self.shared.meter.lock().unwrap().underrun_count()
    }
    pub(super) fn output_queue_frames(&self) -> u64 {
        self.shared.meter.lock().unwrap().output_queue_frames()
    }
    fn recover(&self, replacement: Option<Install>, discard: bool) {
        if !self.shared.recovering.swap(true, Ordering::AcqRel) {
            let _ = self.sender.send(Message::Recover {
                replacement,
                discard,
            });
        }
    }
}

struct Options {
    daemon: Option<(std::path::PathBuf, DaemonLinkConfig)>,
    silent: bool,
    fast: bool,
    waker: Option<Waker>,
    program: std::path::PathBuf,
}

impl EngineHandle {
    /// Run a paced silent worker from an embedding process with its own executable.
    pub fn start_silent_worker(program: &std::path::Path, ws: CompiledWorkspace) -> Result<Self> {
        Self::supervised(
            ws,
            ScoreTick::ZERO,
            Options {
                daemon: None,
                silent: true,
                fast: false,
                waker: None,
                program: program.to_path_buf(),
            },
        )
    }

    pub(crate) fn start_session(
        ws: CompiledWorkspace,
        tick: ScoreTick,
        silent: bool,
        fast: bool,
        waker: Option<Waker>,
        daemon: Option<(std::path::PathBuf, DaemonLinkConfig)>,
    ) -> Result<Self> {
        if cfg!(test) {
            return Self::start_with(ws, tick, silent, fast, waker, None);
        }
        Self::supervised(
            ws,
            tick,
            Options {
                daemon,
                silent,
                fast,
                waker,
                program: std::env::current_exe()?,
            },
        )
    }
    fn supervised(ws: CompiledWorkspace, tick: ScoreTick, options: Options) -> Result<Self> {
        let silent = options.silent;
        let telemetry = Arc::new(SharedTelemetry::new(
            ShmTelemetrySnapshot {
                current_tick: tick.0,
                sample_rate: DEFAULT_SAMPLE_RATE,
                ..Default::default()
            },
            "starting live engine".into(),
        ));
        let latest = Arc::new(AtomicU64::new(1));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            meter: Mutex::new(Mirror::new(0)),
            telemetry: telemetry.clone(),
            status: Mutex::default(),
            stop: stop.clone(),
            recovering: AtomicBool::new(false),
            latest: latest.clone(),
            socket: Mutex::new(None),
        });
        let (sender, rx) = mpsc::channel();
        let proxy = Proxy {
            sender,
            shared: shared.clone(),
        };
        proxy.install(1, Box::new(ws), SwapMode::Seek(tick), None, BTreeMap::new());
        let thread = std::thread::Builder::new()
            .name("mz-live-control".into())
            .spawn(move || bridge::run(options, shared, rx))?;
        Ok(Self {
            inner: Arc::new(EngineInner {
                remote: Some(proxy),
                sample_rate: DEFAULT_SAMPLE_RATE,
                cmd_tx: mpsc::channel().0,
                loader_tx: mpsc::channel().0,
                load_seq: latest,
                telemetry,
                cursors: Arc::new(PcmRingCursors::new(RING_CAPACITY_FRAMES as u64)),
                silent,
                stop_flag: stop,
                worker: Mutex::new(Some(thread)),
                loader: Mutex::new(None),
                sink: Mutex::new(None),
            }),
        })
    }
    pub(super) fn stop_remote(&self) {
        if let Some(p) = &self.inner.remote {
            p.stop();
        }
    }
    fn read_status<T: Default>(&self, read: impl FnOnce(&mut Status) -> T) -> T {
        self.inner
            .remote
            .as_ref()
            .map(|p| read(&mut p.shared.status.lock().unwrap()))
            .unwrap_or_default()
    }
    pub fn fault(&self) -> Option<String> {
        self.read_status(|s| s.fault.clone())
    }
    pub fn needs_repair(&self) -> bool {
        self.read_status(|s| s.repair)
    }
    pub fn recovering(&self) -> bool {
        self.inner
            .remote
            .as_ref()
            .is_some_and(|p| p.shared.recovering.load(Ordering::Acquire))
    }
    pub fn open_editors(&self) -> BTreeSet<NodeId> {
        self.read_status(|s| s.open.clone())
    }
    pub fn captured_plugins(&self) -> BTreeSet<NodeId> {
        self.read_status(|s| s.captured.clone())
    }
    pub(super) fn remote_dirty(&self) -> BTreeSet<NodeId> {
        self.read_status(|s| s.dirty.clone())
    }
    pub fn request_restart(&self, discard_dirty: bool) {
        if let Some(p) = &self.inner.remote {
            p.recover(None, discard_dirty);
        }
    }
    pub fn request_replace(&self, ws: Box<CompiledWorkspace>, discard_dirty: bool) -> u64 {
        let Some(p) = &self.inner.remote else {
            return self.load_workspace(ws, SwapMode::Seek(ScoreTick::ZERO));
        };
        let seq = self.inner.load_seq.fetch_add(1, Ordering::AcqRel) + 1;
        p.recover(
            Some(Install {
                seq,
                ws,
                mode: SwapMode::Seek(ScoreTick::ZERO),
                mix: None,
                frozen: BTreeMap::new(),
            }),
            discard_dirty,
        );
        seq
    }
    fn remote_action(&self, action: Action<Effect>) {
        if let Some(p) = &self.inner.remote {
            let _ = p.sender.send(Message::Action(action));
        }
    }
    pub fn request_editor(&self, node: NodeId, open: bool) {
        self.remote_action(Action::Editor { node, open });
    }
    pub fn request_capture(&self, node: NodeId) {
        self.remote_action(Action::Capture(node));
    }
    pub(crate) fn send_midi(&self, cmd: MidiCommand) {
        self.remote_action(Action::Effect(Effect::Midi(cmd)));
    }
    pub(crate) fn drain_midi(&self) -> Vec<MidiStatus> {
        self.read_status(|s| std::mem::take(&mut s.midi))
    }
}
