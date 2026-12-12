//! The live worker's command fence and the client's acknowledged recovery
//! state. Drive both from the control threads, never from a device callback.
//! The caller owns the transport and process lifetime.
use muz_proto::live::*;
use muz_types::NodeId;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("another live command is awaiting acknowledgement")]
    Busy,
    #[error("stale worker generation, client or transport lease")]
    Epoch,
    #[error("out of order or conflicting live command")]
    Order,
    #[error("command targets a different document revision or program")]
    Program,
    #[error("invalid live command")]
    Invalid,
    #[error("this engine session has stopped")]
    Stopped,
    #[error("plugin capture requires a stopped transport and closed editor")]
    UnsafeCapture,
    #[error("plugin changes newer than the last capture would be lost")]
    Uncaptured,
    #[error("startup failed repeatedly; select a repaired program")]
    RepeatedFailure,
}

fn valid_mix(mix: &Mix) -> bool {
    mix.gain_scale.is_finite() && mix.gain_scale >= 0. && (-1.0..=1.0).contains(&mix.pan)
}

fn validate<E>(
    program: Option<u64>,
    revision: u64,
    stamp: Stamp,
    action: &Action<E>,
) -> Result<(), Refusal> {
    if stamp.expected_program != program || stamp.revision < revision {
        return Err(Refusal::Program);
    }
    let valid = match action {
        Action::Install { state, .. } | Action::Restore(state) => {
            if state.program <= program.unwrap_or(0) {
                return Err(Refusal::Program);
            }
            state.source.intact()
                && (program.is_some() || !state.position.playing)
                && state.controls.mix.values().all(valid_mix)
                && state
                    .controls
                    .params
                    .values()
                    .flat_map(|p| p.values())
                    .all(|v| v.is_finite())
                && state.plugins.values().all(|s| !s.fingerprint.is_empty())
                && state.loop_span.is_none_or(|s| s.start < s.end)
        }
        _ if program.is_none() || stamp.revision != revision => return Err(Refusal::Program),
        Action::Parameter(_, _, v) => v.is_finite(),
        Action::TrackMix(_, m) => valid_mix(m),
        Action::AllMix { mix, .. } => mix.values().all(valid_mix),
        Action::Loop(Some(s)) => s.start < s.end,
        _ => true,
    };
    valid.then_some(()).ok_or(Refusal::Invalid)
}

fn valid_observation(program: u64, o: &Observation) -> bool {
    program == o.installed
        && o.position.sample_rate != 0
        && o.audible.is_none_or(|id| id != 0 && id <= program)
}

fn valid_reply<E>(cmd: &Command<E>, applied: &Applied) -> bool {
    let obs = &applied.observation;
    let program = match &cmd.action {
        Action::Install { state, .. } | Action::Restore(state) => state.program,
        _ => cmd.stamp.expected_program.unwrap_or(0),
    };
    let paused = cmd.stamp.expected_program.is_none()
        || matches!(
            cmd.action,
            Action::SetPlaying(false) | Action::Capture(_) | Action::Shutdown
        );
    valid_observation(program, obs)
        && (!paused || !obs.position.playing)
        && match &applied.refusal {
            None => matches!(cmd.action, Action::Capture(_)) == applied.captured.is_some(),
            Some(reason) => {
                matches!(cmd.action, Action::Editor { .. } | Action::Capture(_))
                    && !reason.trim().is_empty()
                    && applied.captured.is_none()
            }
        }
}

/// Single ordered connection. One cached result suffices because the sender
/// has at most one operation in flight. An older command is always refused.
pub struct WorkerFence<E = ()> {
    epoch: Epoch,
    last: Option<(Command<E>, Ack)>,
    playing: bool,
    plugins: BTreeSet<NodeId>,
    editors: BTreeSet<NodeId>,
}

impl<E: Clone + PartialEq> WorkerFence<E> {
    /// Native close notifications may only remove previously opened windows.
    pub fn retain_editors(&mut self, open: &BTreeSet<NodeId>) {
        self.editors.retain(|node| open.contains(node));
    }

    /// A piece can end after the latest command. Keep the cached reply
    /// immutable for retransmission, but let a matching local heartbeat
    /// release the transport guard for the next stopped-state capture.
    pub fn observe_progress(&mut self, progress: &Progress) {
        if let Some((command, ack)) = &self.last
            && let Ok(applied) = &ack.result
            && self.epoch == progress.epoch
            && command.stamp.sequence == progress.through
            && valid_observation(applied.observation.installed, &progress.observation)
            && !progress.observation.position.playing
        {
            self.playing = false;
        }
    }

    pub fn new(epoch: Epoch) -> Self {
        Self {
            epoch,
            last: None,
            playing: false,
            plugins: BTreeSet::new(),
            editors: BTreeSet::new(),
        }
    }

    /// Return only after installation or a safe capture has completed. A
    /// loader queue receipt is not a completion.
    pub fn dispatch(
        &mut self,
        command: &Command<E>,
        run: impl FnOnce(&Action<E>) -> Result<Applied, Fault>,
    ) -> Result<Ack, Refusal> {
        let stamp = command.stamp;
        if stamp.epoch != self.epoch {
            return Err(Refusal::Epoch);
        }
        let (program, revision) = if let Some((prev, ack)) = &self.last {
            if command == prev {
                return Ok(ack.clone());
            }
            if stamp.sequence != prev.stamp.sequence + 1 || stamp.operation <= prev.stamp.operation
            {
                return Err(Refusal::Order);
            }
            let applied = ack.result.as_ref().map_err(|_| Refusal::Stopped)?;
            if matches!(prev.action, Action::Shutdown) {
                return Err(Refusal::Stopped);
            }
            if let Action::Capture(node) = &command.action
                && (self.playing || self.editors.contains(node))
            {
                return Err(Refusal::UnsafeCapture);
            }
            (Some(applied.observation.installed), prev.stamp.revision)
        } else {
            if stamp.sequence != 1 {
                return Err(Refusal::Order);
            }
            (None, 0)
        };
        if matches!(command.action, Action::Restore(_)) != (stamp.operation == 0) {
            return Err(Refusal::Order);
        }
        validate(program, revision, stamp, &command.action)?;
        if let Action::Editor { node, .. } | Action::Capture(node) = &command.action
            && !self.plugins.contains(node)
        {
            return Err(Refusal::Program);
        }
        let result = run(&command.action).and_then(|reply| {
            if valid_reply(command, &reply) {
                Ok(reply)
            } else {
                Err(Fault::InvalidReply)
            }
        });
        if let Ok(applied) = &result {
            self.playing = applied.observation.position.playing;
        }
        if result.as_ref().is_ok_and(|a| a.refusal.is_none()) {
            match &command.action {
                Action::Install { state, .. } | Action::Restore(state) => {
                    self.plugins = state.plugins.keys().copied().collect();
                    self.editors.clear();
                }
                Action::Editor { node, open: true } => {
                    self.editors.insert(*node);
                }
                Action::Editor { node, open: false } => {
                    self.editors.remove(node);
                }
                _ => {}
            }
        }
        let ack = Ack { stamp, result };
        self.last = Some((command.clone(), ack.clone()));
        Ok(ack)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub epoch: Epoch,
    pub pending: Option<Stamp>,
    pub reason: Fault,
}

/// Private to the controlling desk, surviving the worker and the daemon.
/// The durable document and edit queue never pass into this state machine.
pub struct Supervisor<E = ()> {
    epoch: Epoch,
    timeout: Duration,
    since: Instant,
    through: u64,
    serial: u64,
    operation: u64,
    revision: u64,
    current: Option<Box<State>>,
    audible: Option<u64>,
    editors: BTreeSet<NodeId>,
    pending: Option<Command<E>>,
    retry: Option<Command<E>>,
    fault: Option<Failure>,
    failures: u8,
    closed: bool,
}

impl<E> Supervisor<E> {
    /// Native close notifications may only remove previously opened windows.
    pub fn retain_editors(&mut self, open: &BTreeSet<NodeId>) {
        self.editors.retain(|node| open.contains(node));
    }

    pub fn new(epoch: Epoch, timeout: Duration, now: Instant) -> Self {
        Self {
            epoch,
            timeout,
            since: now,
            through: 0,
            serial: 0,
            operation: 0,
            revision: 0,
            current: None,
            audible: None,
            editors: BTreeSet::new(),
            pending: None,
            retry: None,
            fault: None,
            failures: 0,
            closed: false,
        }
    }

    pub fn state(&self) -> Option<&State> {
        self.current.as_deref()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn audible(&self) -> Option<u64> {
        self.audible
    }
    pub fn fault(&self) -> Option<&Failure> {
        self.fault.as_ref()
    }
    pub fn pending(&self) -> Option<&Command<E>> {
        self.pending.as_ref()
    }
    pub fn needs_repair(&self) -> bool {
        self.failures >= 2
    }

    fn program(&self) -> Option<u64> {
        self.state().map(|s| s.program)
    }

    /// Keep queued UI work outside the supervisor. Retry a lost reply by
    /// resending pending() verbatim, never by assigning another operation ID.
    pub fn issue(
        &mut self,
        revision: u64,
        action: Action<E>,
        now: Instant,
    ) -> Result<&Command<E>, Refusal> {
        if self.closed || self.fault.is_some() {
            return Err(Refusal::Stopped);
        }
        if self.pending.is_some() {
            return Err(Refusal::Busy);
        }
        if matches!(action, Action::Restore(_)) {
            return Err(Refusal::Order);
        }
        let stamp = Stamp {
            epoch: self.epoch,
            sequence: self.through + 1,
            operation: self.operation + 1,
            revision,
            expected_program: self.program(),
        };
        validate(self.program(), self.revision, stamp, &action)?;
        if let Action::Capture(node) | Action::Editor { node, .. } = &action {
            let state = self.state().ok_or(Refusal::Program)?;
            if !state.plugins.contains_key(node) {
                return Err(Refusal::Program);
            }
            if matches!(action, Action::Capture(_))
                && (state.position.playing || self.editors.contains(node))
            {
                return Err(Refusal::UnsafeCapture);
            }
        }
        self.operation = stamp.operation;
        self.since = now;
        Ok(self.pending.insert(Command { stamp, action }))
    }

    /// A stale reply cannot retire a command, move the playhead or prolong
    /// the timeout. After a restore, pending() may contain one reconciled edit.
    pub fn receive(&mut self, ack: Ack, now: Instant) -> bool {
        let Some(cmd) = self.pending.as_ref().filter(|c| c.stamp == ack.stamp) else {
            return false;
        };
        let candidate = match &cmd.action {
            Action::Install { state, .. } | Action::Restore(state) => state.as_ref(),
            _ => self.state().expect("installed"),
        };
        let reply = match ack.result {
            Ok(a)
                if valid_reply(cmd, &a)
                    && a.observation
                        .dirty_plugins
                        .iter()
                        .all(|node| candidate.plugins.contains_key(node))
                    && (self.failures == 0 || !a.observation.position.playing) =>
            {
                a
            }
            Ok(_) => return self.fail(self.epoch, Fault::InvalidReply),
            Err(reason) => return self.fail(self.epoch, reason),
        };
        let cmd = self.pending.take().expect("matched pending");
        let stamp = cmd.stamp;
        self.through = stamp.sequence;
        self.revision = stamp.revision;
        self.since = now;
        let restoring = matches!(cmd.action, Action::Restore(_));
        match cmd.action {
            _ if reply.refusal.is_some() => {}
            Action::Install { state, .. } | Action::Restore(state) => {
                self.current = Some(state);
                self.editors.clear();
            }
            Action::Shutdown => self.closed = true,
            Action::Editor { node, open } => {
                if open {
                    self.mark_dirty(node);
                    self.editors.insert(node);
                } else {
                    self.editors.remove(&node);
                }
            }
            action => commit(
                self.current.as_mut().expect("installed"),
                action,
                stamp.operation,
                reply.captured,
            ),
        }
        self.record(reply.observation);
        if restoring && let Some(mut edit) = self.retry.take() {
            edit.stamp.epoch = self.epoch;
            edit.stamp.sequence = self.through + 1;
            self.pending = Some(edit);
        } else {
            self.failures = 0;
        }
        true
    }

    fn mark_dirty(&mut self, node: NodeId) {
        if let Some(plugin) = self.current.as_mut().and_then(|s| s.plugins.get_mut(&node)) {
            plugin.dirty = true;
        }
    }

    fn record(&mut self, observation: Observation) {
        let s = self.current.as_mut().expect("installed");
        s.position = observation.position;
        self.audible = observation.audible;
        for node in observation.dirty_plugins {
            self.mark_dirty(node);
        }
    }

    /// Accept progress only from the installed generation, at the most
    /// recently acknowledged sequence. A busy worker must still complete
    /// its command on time even if it keeps producing telemetry.
    pub fn observe(&mut self, progress: Progress, now: Instant) -> bool {
        if self.closed
            || self.fault.is_some()
            || progress.epoch != self.epoch
            || self.through == 0
            || progress.through != self.through
            || progress.serial <= self.serial
            || self.state().is_none_or(|state| {
                !valid_observation(state.program, &progress.observation)
                    || !state.position.playing && progress.observation.position.playing
                    || progress
                        .observation
                        .dirty_plugins
                        .iter()
                        .any(|n| !state.plugins.contains_key(n))
            })
        {
            return false;
        }
        self.serial = progress.serial;
        if self.pending.is_none() {
            self.since = now;
        }
        self.record(progress.observation);
        true
    }

    pub fn poll(&mut self, now: Instant) -> Option<&Failure> {
        if now.saturating_duration_since(self.since) >= self.timeout {
            self.fail(self.epoch, Fault::Timeout);
        }
        self.fault()
    }

    /// Closing a generation is terminal. Never retry play, gestures, editor
    /// actions or save operations as a side effect of restarting.
    pub fn fail(&mut self, epoch: Epoch, reason: Fault) -> bool {
        if self.closed || epoch != self.epoch || self.fault.is_some() {
            return false;
        }
        self.fault = Some(Failure {
            epoch,
            reason,
            pending: self.pending.as_ref().map(|p| p.stamp),
        });
        self.failures = self.failures.saturating_add(1);
        if let Some(mut command) = self.pending.take() {
            match &mut command.action {
                // A lost open reply leaves the editor's side effects unknown.
                Action::Editor { node, open: true } => self.mark_dirty(*node),
                Action::Restore(_) => {} // Keep the original interrupted edit.
                Action::SetPlaying(_)
                | Action::Effect(_)
                | Action::Editor { .. }
                | Action::Capture(_)
                | Action::Shutdown => {}
                Action::Install { state, .. } => {
                    state.position.playing = false;
                    self.retry = Some(command);
                }
                _ => self.retry = Some(command),
            }
        }
        if let Some(s) = &mut self.current {
            s.position.playing = false;
        }
        self.editors.clear();
        true
    }

    /// The desk abandoned an in-flight source swap. Restart the last
    /// acknowledged score without replaying a graph the UI no longer owns.
    /// Initial startup and explicit replacement have no previous program.
    pub fn abandon_swap(&mut self) {
        if self.retry.as_ref().is_some_and(|cmd| {
            cmd.stamp.expected_program.is_some() && matches!(cmd.action, Action::Install { .. })
        }) {
            self.retry = None;
        }
    }

    fn reconnect(&mut self, epoch: Epoch, now: Instant) -> Result<(), Refusal> {
        if self.closed || self.fault.is_none() {
            return Err(Refusal::Order);
        }
        if epoch.generation <= self.epoch.generation {
            return Err(Refusal::Epoch);
        }
        self.epoch = epoch;
        self.through = 0;
        self.serial = 0;
        self.fault = None;
        self.since = now;
        Ok(())
    }

    /// User-requested restart only. Restore the last confirmed source and
    /// controls before offering the unacknowledged edit to the fresh engine.
    pub fn restart(
        &mut self,
        epoch: Epoch,
        allow_uncaptured: bool,
        now: Instant,
    ) -> Result<&Command<E>, Refusal> {
        if self.needs_repair() {
            return Err(Refusal::RepeatedFailure);
        }
        if self.current.is_none() && self.retry.is_none() {
            return Err(Refusal::Program);
        }
        if !allow_uncaptured
            && self
                .state()
                .is_some_and(|s| s.plugins.values().any(|p| p.dirty))
        {
            return Err(Refusal::Uncaptured);
        }
        self.reconnect(epoch, now)?;
        // A replacement that failed during startup must never try to
        // bootstrap from the old, explicitly superseded graph.
        let command = if self
            .retry
            .as_ref()
            .is_some_and(|edit| edit.stamp.expected_program.is_none())
        {
            let mut load = self.retry.take().expect("initial install");
            load.stamp.epoch = epoch;
            load
        } else {
            // Consent applies only to the clone being restored. Until the
            // worker acknowledges it, the last live state remains unchanged.
            let mut state = self.current.clone().expect("installed");
            if allow_uncaptured {
                for plugin in state.plugins.values_mut() {
                    plugin.dirty = false;
                }
            }
            Command {
                stamp: Stamp {
                    epoch,
                    sequence: 1,
                    operation: 0,
                    revision: self.revision,
                    expected_program: None,
                },
                action: Action::Restore(state),
            }
        };
        Ok(self.pending.insert(command))
    }

    /// An explicit replacement never attempts to start a repeatedly failing
    /// graph. The previous acknowledged source survives until install succeeds.
    pub fn replace(
        &mut self,
        epoch: Epoch,
        revision: u64,
        mut state: State,
        now: Instant,
    ) -> Result<&Command<E>, Refusal> {
        if state.program <= self.program().unwrap_or(0) || revision < self.revision {
            return Err(Refusal::Program);
        }
        state.position.playing = false;
        let action = Action::Install {
            state: Box::new(state),
            gapless: false,
        };
        let stamp = Stamp {
            epoch,
            sequence: 1,
            operation: self.operation + 1,
            revision,
            expected_program: None,
        };
        validate(None, 0, stamp, &action)?;
        self.reconnect(epoch, now)?;
        self.retry = None;
        self.failures = 0;
        self.operation = stamp.operation;
        Ok(self.pending.insert(Command { stamp, action }))
    }
}

fn commit<E>(s: &mut State, action: Action<E>, operation: u64, captured: Option<Vec<u8>>) {
    let c = &mut s.controls;
    match action {
        Action::Loop(span) => s.loop_span = span,
        Action::Looping(enabled) => s.looping = enabled,
        Action::ExactSeek(exact) => s.exact_seek = exact,
        Action::TrackMix(node, m) => {
            c.mix.insert(node, m);
        }
        Action::AllMix { mix, muted_edges } => {
            c.mix = mix;
            c.muted_edges = muted_edges;
        }
        Action::ScoreMuted(nodes) => c.score_muted = nodes,
        Action::Parameter(node, key, value) => {
            c.params.entry(node).or_default().insert(key, value);
        }
        Action::Capture(node) => {
            let plugin = s.plugins.get_mut(&node).expect("checked capture");
            plugin.capture = Some(Capture {
                operation,
                bytes: captured.expect("checked capture reply"),
            });
            plugin.dirty = false;
            c.params.remove(&node);
        }
        Action::SetPlaying(_) | Action::Seek(_) | Action::Effect(_) => {}
        _ => unreachable!("handled separately"),
    }
}

#[cfg(test)]
mod tests;
