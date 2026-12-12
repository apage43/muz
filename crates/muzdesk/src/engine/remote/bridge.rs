//! One control thread serializes UI operations and owns the last recoverable
//! state. Dropping the handle closes the socket even during a blocked read.
use super::*;
use muz_workspace::live::Supervisor;
use std::time::Instant;

const IDLE: Duration = Duration::from_millis(16);
const TIMEOUT: Duration = Duration::from_secs(5);
const LOAD: Duration = Duration::from_secs(60);

pub(super) fn run(options: Options, shared: Arc<Shared>, rx: mpsc::Receiver<Message>) {
    let mut bridge = Bridge {
        options,
        shared,
        process: None,
        control: None,
        assets: BTreeMap::new(),
        midi: None,
    };
    while !bridge.shared.stop.load(Ordering::Acquire) {
        let incoming = if bridge.process.is_none() {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(IDLE)
        };
        if bridge.shared.stop.load(Ordering::Acquire) {
            break;
        }
        let result = match incoming {
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => bridge.exchange(),
            Ok(Message::Recover {
                replacement,
                discard,
            }) => {
                let result = bridge.recover(replacement, discard);
                bridge.shared.recovering.store(false, Ordering::Release);
                result
            }
            Ok(Message::Load(install)) => bridge.install(install),
            Ok(_) if bridge.process.is_none() => continue,
            Ok(Message::Send(EngineCmd::Shutdown)) => break,
            Ok(Message::Send(cmd)) => {
                let playing = bridge
                    .control
                    .as_ref()
                    .and_then(Supervisor::state)
                    .is_some_and(|s| s.position.playing);
                action(cmd, playing).and_then(|a| bridge.issue(a))
            }
            Ok(Message::Action(a)) => bridge.issue(a),
        };
        if let Err(error) = result {
            bridge.fail(format!("{error:#}"));
        }
        if let Some(wake) = &bridge.options.waker {
            wake();
        }
    }
}

struct Bridge {
    options: Options,
    shared: Arc<Shared>,
    process: Option<LiveProcess>,
    control: Option<Supervisor<Effect>>,
    assets: BTreeMap<u64, Assets>,
    midi: Option<MidiCommand>,
}
impl Bridge {
    fn launch(&mut self) -> Result<Epoch> {
        let session = match &self.options.daemon {
            Some((root, config)) if config.attach => match DaemonLink::attach(root, config) {
                Ok(link) => Some(link.session()?),
                Err(error) => {
                    self.shared
                        .telemetry
                        .report(format!("Starting standalone audio worker ({error})"));
                    None
                }
            },
            _ => None,
        };
        let process = LiveProcess::start(session, &self.options.program)?;
        let epoch = process.epoch();
        let mut socket = self.shared.socket.lock().unwrap();
        anyhow::ensure!(
            !self.shared.stop.load(Ordering::Acquire),
            "engine start cancelled"
        );
        *socket = Some(process.stream().try_clone()?);
        drop(socket);
        self.shared.meter.lock().unwrap().reset(epoch.generation);
        self.process = Some(process);
        Ok(epoch)
    }
    fn fail(&mut self, detail: String) {
        let t = &self.shared.telemetry;
        let mut repair = true;
        if let Some(mut process) = self.process.take() {
            if let Some(control) = &mut self.control {
                control.fail(process.epoch(), Fault::Exited(detail.clone()));
                control.abandon_swap();
                if let Some(known) = control.state() {
                    let bootstrap = control
                        .fault()
                        .and_then(|f| f.pending)
                        .is_some_and(|stamp| stamp.expected_program.is_none());
                    if !bootstrap {
                        self.assets.retain(|id, _| *id == known.program);
                    }
                }
            }
            process.shutdown();
        }
        self.shared.socket.lock().unwrap().take();
        if let Some(control) = &self.control {
            repair = control.needs_repair()
                || control.fault().is_none()
                || control.state().is_none() && self.assets.is_empty();
        }
        let mut status = self.shared.status.lock().unwrap();
        status.fault = Some(detail.clone());
        status.repair = repair;
        status.open.clear();
        if let Some(state) = self.control.as_ref().and_then(Supervisor::state) {
            status.dirty = dirty(state);
        }
        status.midi.clear();
        status.midi.push(MidiStatus::Disconnected);
        t.active_playing.store(false, Ordering::Release);
        t.live_auditioning.store(false, Ordering::Release);
        t.last_output.store(0, Ordering::Release);
        t.catching_up.store(false, Ordering::Release);
        let mut snap = t.read();
        snap.playing = 0;
        t.snapshot.publish(|s| *s = snap);
        let latest = self.shared.latest.load(Ordering::Acquire);
        if t.loaded_seq() < latest {
            t.mark_load_failed(latest, detail);
        }
    }

    fn prepare(&mut self, install: Install) -> Result<State> {
        let Install {
            seq,
            ws,
            mode,
            mix: console,
            frozen,
        } = install;
        let mut state = State::new(seq, ws.source.image());
        let (digest, plugins) = dependencies::identify(&ws)?;
        state.plugins = plugins;
        if let Some(old) = self.control.as_ref().and_then(Supervisor::state) {
            state.exact_seek = old.exact_seek;
            state.loop_span = old.loop_span;
            state.looping = old.looping;
            state.controls.mix.clone_from(&old.controls.mix);
            state
                .controls
                .muted_edges
                .clone_from(&old.controls.muted_edges);
            state
                .controls
                .score_muted
                .clone_from(&old.controls.score_muted);
        }
        if let SwapMode::Seek(tick) = mode {
            state.position.tick = tick;
        }
        if let Some(console) = console {
            state.controls.mix = console
                .overrides
                .into_iter()
                .map(|(node, m)| (node, mix(m)))
                .collect();
            state.controls.muted_edges = console.muted_edges;
        }
        self.assets.insert(
            seq,
            Assets {
                digest,
                frozen: media::save_map(&frozen)?,
            },
        );
        Ok(state)
    }
    fn install(&mut self, install: Install) -> Result<()> {
        let seq = install.seq;
        if self
            .shared
            .telemetry
            .cancelled_load_seq
            .load(Ordering::Acquire)
            >= seq
        {
            self.shared
                .telemetry
                .mark_load_failed(seq, "Cancelled load".into());
            return Ok(());
        }
        if self.shared.status.lock().unwrap().fault.is_some()
            || self
                .control
                .as_ref()
                .and_then(Supervisor::state)
                .is_some_and(|s| !dirty(s).is_empty())
        {
            self.shared.telemetry.mark_load_failed(
                seq,
                "Restart the engine or capture pending plugin edits before reloading.".into(),
            );
            return Ok(());
        }
        let gapless = install.mode == SwapMode::Gapless;
        let state = self.prepare(install)?;
        if self.process.is_none() {
            let epoch = self.launch()?;
            self.control = Some(Supervisor::new(epoch, LOAD, Instant::now()));
        }
        self.issue(Action::Install {
            state: Box::new(state),
            gapless,
        })
    }
    fn issue(&mut self, action: Action<Effect>) -> Result<()> {
        let control = self.control.as_mut().context("engine not connected")?;
        let revision = match &action {
            Action::Install { state, .. } => state.program,
            _ => control.revision(),
        };
        if let Err(e) = control.issue(revision, action, Instant::now()) {
            self.shared.telemetry.report(e.to_string());
            return Ok(());
        }
        self.exchange()
    }
    fn recover(&mut self, replacement: Option<Install>, discard: bool) -> Result<()> {
        if !discard
            && self
                .control
                .as_ref()
                .and_then(Supervisor::state)
                .is_some_and(|s| {
                    !dirty(s).is_empty()
                        || replacement.is_some() && s.plugins.values().any(|p| p.capture.is_some())
                })
        {
            self.shared
                .telemetry
                .report("Confirm discarding plugin changes first.".into());
            return Ok(());
        }
        let replacement = replacement.map(|i| self.prepare(i)).transpose()?;
        if let Some(mut process) = self.process.take() {
            if let Some(control) = &mut self.control {
                control.fail(process.epoch(), Fault::Exited("replaced".into()));
            }
            process.shutdown();
        }
        let epoch = self.launch()?;
        let now = Instant::now();
        match (&mut self.control, replacement) {
            (Some(c), Some(state)) => {
                c.replace(epoch, state.program, state, now)?;
            }
            (Some(c), None) => {
                c.restart(epoch, discard, now)?;
            }
            (None, Some(state)) => {
                let mut c = Supervisor::new(epoch, LOAD, now);
                c.issue(
                    state.program,
                    Action::Install {
                        state: Box::new(state),
                        gapless: false,
                    },
                    now,
                )?;
                self.control = Some(c);
            }
            _ => anyhow::bail!("Load the current score to start a new engine."),
        }
        self.exchange()?;
        if let Some(midi) = self.midi.clone() {
            self.issue(Action::Effect(Effect::Midi(midi)))?;
        }
        Ok(())
    }
    fn exchange(&mut self) -> Result<()> {
        let process = self.process.as_ref().context("live worker stopped")?;
        let mut stream = process.stream().try_clone()?;
        let control = self.control.as_mut().context("missing worker state")?;
        loop {
            let command = control.pending().cloned();
            let install = match command.as_ref().map(|c| &c.action) {
                Some(Action::Install { state, .. } | Action::Restore(state)) => Some(state.program),
                _ => None,
            };
            let assets = install.and_then(|id| self.assets.get(&id)).cloned();
            let timeout = if install.is_some() { LOAD } else { TIMEOUT };
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            let request = Request {
                command,
                assets,
                silent: self.options.silent,
                fast: self.options.fast,
            };
            wire::write(&mut stream, &request)?;
            let response: Response = wire::read(&mut stream)
                .context("live worker stopped responding")?
                .context("live worker disconnected")?;
            if let Some(failure) = response.failure {
                control.fail(process.epoch(), failure.clone());
                anyhow::bail!("Live engine failed: {failure:?}");
            }
            let now = Instant::now();
            if let Some(ref command) = request.command {
                if let Action::Install { state, .. } = &command.action
                    && command.stamp.expected_program.is_some()
                    && self
                        .shared
                        .telemetry
                        .cancelled_load_seq
                        .load(Ordering::Acquire)
                        >= state.program
                {
                    // The new graph may already be installed. Never publish its
                    // meters under the old document or replay the abandoned swap.
                    anyhow::bail!(
                        "Cancelled during graph installation. Restart to hear the previous score."
                    );
                }
                let ack = response.ack.context("missing worker acknowledgement")?;
                let refusal = ack.result.as_ref().ok().and_then(|a| a.refusal.clone());
                anyhow::ensure!(
                    control.receive(ack, now),
                    "unexpected worker acknowledgement"
                );
                if let Some(f) = control.fault() {
                    anyhow::bail!("{:?}", f.reason);
                }
                if let Some(detail) = refusal {
                    self.shared.telemetry.report(detail);
                }
                if let Action::Effect(effect) = &command.action {
                    if let Effect::Midi(m) = effect
                        && m.is_config()
                    {
                        self.midi = Some(m.clone());
                    }
                    if let Some(assets) = control
                        .state()
                        .and_then(|s| self.assets.get_mut(&s.program))
                    {
                        match effect {
                            Effect::Frozen(node, Some(f)) => {
                                assets.frozen.insert(*node, f.clone());
                            }
                            Effect::Frozen(node, None) => {
                                assets.frozen.remove(node);
                            }
                            Effect::Slots(slots) => {
                                assets.frozen = slots
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, f)| f.clone().map(|f| (NodeId(i as u32), f)))
                                    .collect()
                            }
                            _ => {}
                        }
                    }
                }
            } else {
                anyhow::ensure!(
                    control.observe(response.progress.context("missing engine progress")?, now),
                    "invalid live progress"
                );
            }
            control.retain_editors(&response.editors);
            let state = control.state().context("worker has no program")?;
            let mut status = self.shared.status.lock().unwrap();
            if install.is_some() {
                status.open.clear();
                if control.pending().is_none() {
                    self.assets.retain(|&id, _| id == state.program);
                }
            }
            status.open = response.editors;
            status.dirty = dirty(state);
            status.captured = state
                .plugins
                .iter()
                .filter_map(|(&n, p)| p.capture.is_some().then_some(n))
                .collect();
            if response
                .midi
                .iter()
                .any(|m| matches!(m, MidiStatus::Failed(_)))
            {
                self.midi = None;
            }
            if status.midi.len() + response.midi.len() > 1024 {
                status.midi.clear();
                status.midi.push(MidiStatus::Reset { overflow: true });
            }
            status.midi.extend(response.midi);
            if let Some(mut beat) = response.meter {
                beat.bind_program(state.program, control.audible());
                anyhow::ensure!(
                    self.shared
                        .meter
                        .lock()
                        .unwrap()
                        .apply(beat, &self.shared.telemetry),
                    "stale meter frame"
                );
            }
            if control.pending().is_none() {
                status.fault = None;
                status.repair = false;
                return Ok(());
            }
        }
    }
}

fn dirty(state: &State) -> BTreeSet<NodeId> {
    state
        .plugins
        .iter()
        .filter_map(|(&n, p)| p.dirty.then_some(n))
        .collect()
}
