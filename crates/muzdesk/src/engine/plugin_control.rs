//! Worker-local commands. Only the worker's control thread waits for a reply.
//! The loader keeps ownership of every controller, editor and state buffer.
use super::*;

/// The host answered and left the instance under worker control.
#[derive(Debug)]
pub(super) struct Refused(String);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refused {}

enum Operation {
    Editor(bool),
    Capture,
    Restore(Vec<u8>),
}

const PENDING: u8 = 0;
const APPLIED: u8 = 1;
const REFUSED: u8 = 2;

/// The producer must observe the loader's outcome before taking another
/// command. A knob move after capture belongs to the new baseline.
#[derive(Clone)]
pub(super) struct StateTransfer {
    node: NodeId,
    outcome: Arc<AtomicU8>,
}

impl StateTransfer {
    pub(super) fn new(node: NodeId) -> Self {
        Self {
            node,
            outcome: Arc::new(AtomicU8::new(PENDING)),
        }
    }

    pub(super) fn complete(&self, success: bool) {
        self.outcome
            .store(if success { APPLIED } else { REFUSED }, Ordering::Release);
    }
}

#[doc(hidden)]
pub struct PluginControl {
    session: u64,
    node: NodeId,
    operation: Operation,
    denied: Option<&'static str>,
    transfer: StateTransfer,
    reply: mpsc::SyncSender<Result<Vec<u8>>>,
}

impl std::fmt::Debug for PluginControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginControl")
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

impl EngineHandle {
    fn control_plugin(&self, node: NodeId, operation: Operation) -> Result<Vec<u8>> {
        let (reply, rx) = mpsc::sync_channel(1);
        let request = PluginControl {
            session: self.loaded_seq(),
            node,
            operation,
            denied: None,
            transfer: StateTransfer::new(node),
            reply,
        };
        self.inner
            .cmd_tx
            .send(EngineCmd::PluginControl(Box::new(request)))
            .map_err(|_| anyhow::anyhow!("audio producer stopped"))?;
        rx.recv().context("plugin loader stopped")?
    }

    pub(crate) fn plugin_editor(&self, node: NodeId, open: bool) -> Result<()> {
        self.control_plugin(node, Operation::Editor(open)).map(drop)
    }

    pub(crate) fn capture_plugin(&self, node: NodeId) -> Result<Vec<u8>> {
        self.control_plugin(node, Operation::Capture)
    }

    pub(crate) fn restore_plugin(&self, node: NodeId, bytes: Vec<u8>) -> Result<()> {
        self.control_plugin(node, Operation::Restore(bytes))
            .map(drop)
    }

    pub fn dirty_plugins(&self) -> BTreeSet<NodeId> {
        if self.inner.remote.is_some() {
            return self.remote_dirty();
        }
        let (session, dirty) = &*self.inner.telemetry.plugin_edits.lock().unwrap();
        if *session == self.loaded_seq() {
            dirty.clone()
        } else {
            BTreeSet::new()
        }
    }
}

impl EngineWorker {
    pub(super) fn plugin_state_busy(&mut self) -> bool {
        let Some(transfer) = self.plugin_stop.as_ref() else {
            return false;
        };
        let node = transfer.node;
        match transfer.outcome.load(Ordering::Acquire) {
            PENDING => return true,
            APPLIED => {
                self.live_params.retain(|(id, _), _| *id != node);
                self.audition_cache.invalidate(node, true);
                self.finish_warming();
                self.warm_completed = None;
                self.live.invalidate();
                self.live.lose_position();
            }
            _ => {}
        }
        self.plugin_stop = None;
        false
    }

    /// A stopped transport can still be warming a graph, chasing a seek
    /// or auditioning. Only suspend idle work at a complete block boundary.
    pub(super) fn dispatch_plugin(&mut self, mut request: Box<PluginControl>) {
        let state = !matches!(request.operation, Operation::Editor(_));
        request.denied = if self.plugins != Some(request.session) {
            Some("no hosted plugin in this revision")
        } else if self.staged.is_some() || self.restart_slots.iter().any(|slot| slot.in_flight) {
            Some("plugin graph is changing")
        } else if state && (self.playing || self.audition_active()) {
            Some("stop playback and audition before changing plugin state")
        } else {
            if state {
                self.plugin_stop = Some(request.transfer.clone());
            }
            None
        };
        if self
            .loader_tx
            .send(LoaderMsg::PluginControl(request))
            .is_err()
        {
            self.plugin_stop = None;
        }
    }
}

impl PluginControl {
    pub(super) fn run(
        self,
        sessions: &mut BTreeMap<u64, LivePlugins>,
        telemetry: &SharedTelemetry,
    ) {
        let result = self
            .apply(sessions, telemetry)
            .map_err(|e| Refused(e.to_string()).into());
        self.transfer.complete(result.is_ok());
        let _ = self.reply.send(result);
    }

    fn apply(
        &self,
        sessions: &mut BTreeMap<u64, LivePlugins>,
        telemetry: &SharedTelemetry,
    ) -> Result<Vec<u8>> {
        if let Some(reason) = self.denied {
            anyhow::bail!("{reason}");
        }
        let plugins = sessions
            .get_mut(&self.session)
            .filter(|_| telemetry.loaded_seq() == self.session)
            .context("plugin revision was retired")?;
        let result = match &self.operation {
            Operation::Capture => plugins.capture(self.node),
            Operation::Restore(bytes) => plugins.restore(self.node, bytes).map(|()| Vec::new()),
            Operation::Editor(open) => plugins.editor(self.node, *open).map(|()| Vec::new()),
        };
        service_plugins(sessions, telemetry);
        result.map_err(|error| anyhow::anyhow!("plugin node {}: {error}", self.node.0))
    }
}

/// Publish events the playing revision's plugins lost since the last call.
pub(super) fn report_lost_events(
    sessions: &BTreeMap<u64, LivePlugins>,
    telemetry: &SharedTelemetry,
) {
    let playing = sessions.get(&telemetry.loaded_seq());
    let lost = playing.map(LivePlugins::take_lost_events);
    for (device, count) in telemetry.note_lost_events(lost.unwrap_or_default()) {
        report_warnings(&[RenderWarning::PluginEventsDropped { device, count }]);
    }
}

/// Give plugin windows and controller callbacks a turn even with a stopped
/// transport. Never hold the publication lock across a plugin call.
pub(super) fn service_plugins(
    sessions: &mut BTreeMap<u64, LivePlugins>,
    telemetry: &SharedTelemetry,
) {
    let seq = telemetry.loaded_seq();
    if let Some(plugins) = sessions.get_mut(&seq) {
        match plugins.idle() {
            Ok(dirty) => {
                let mut snapshot = telemetry.plugin_edits.lock().unwrap();
                snapshot.0 = seq;
                snapshot.1.clone_from(dirty);
                drop(snapshot);
                if let Ok(open) = plugins.open_editors() {
                    *telemetry.editors.lock().unwrap() = open;
                }
            }
            Err(error) => telemetry.report(format!("plugin editor: {error}")),
        }
    }
}
