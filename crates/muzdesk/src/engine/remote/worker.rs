//! Entry point in the worker process. Owns the sink, MIDI receiver and
//! plugin host. Acknowledgements wait for the producer's block boundary.
use super::*;
use muz_workspace::live::WorkerFence;

#[derive(Default)]
struct Worker {
    modules: BTreeMap<std::path::PathBuf, String>,
    midi: Option<MidiWorker>,
    engine: Option<EngineHandle>,
    compiler: muz_score::CompileSession,
    program: u64,
    previous: u64,
    fence: u64,
    audible: Option<u64>,
    through: u64,
    serial: u64,
}
impl Worker {
    fn local(&self) -> Result<&EngineHandle> {
        self.engine.as_ref().context("no active engine")
    }
    fn barrier(&mut self) -> Result<()> {
        self.fence += 1;
        let engine = self.local()?;
        engine.send(EngineCmd::Fence(self.fence));
        while engine.inner.telemetry.completed.load(Ordering::Acquire) < self.fence {
            anyhow::ensure!(
                !engine.inner.stop_flag.load(Ordering::Acquire),
                "audio worker stopped"
            );
            std::thread::sleep(Duration::from_micros(100));
        }
        Ok(())
    }
    fn observation(&mut self) -> Result<Observation> {
        let engine = self.local()?;
        let snap = engine.telemetry();
        let position = Position {
            tick: ScoreTick(snap.current_tick),
            frame: snap.current_frame,
            sample_rate: engine.sample_rate(),
            playing: snap.playing != 0,
        };
        let dirty_plugins = engine.dirty_plugins();
        if let OutputSource::Live(generation, _) = engine.last_output() {
            let id = if generation == engine.loaded_generation() {
                self.program
            } else {
                self.previous
            };
            if id != 0 {
                self.audible = Some(id);
            }
        }
        Ok(Observation {
            installed: self.program,
            audible: self.audible,
            position,
            dirty_plugins,
        })
    }

    fn install(&mut self, state: &State, gapless: bool, request: &Request) -> Result<()> {
        let assets = request
            .assets
            .as_ref()
            .context("missing program dependencies")?;
        let ws = self
            .compiler
            .compile_image(&state.source)
            .map_err(|d| anyhow::anyhow!("worker compile failed: {d:?}"))?;
        let (digest, plugins) = dependencies::identify_in_process(&ws, &mut self.modules)?;
        anyhow::ensure!(
            digest == assets.digest
                && plugins.len() == state.plugins.len()
                && plugins.iter().all(|(id, p)| state
                    .plugins
                    .get(id)
                    .is_some_and(|known| known.fingerprint == p.fingerprint)),
            "live dependencies changed, reload the current score"
        );
        let mix = LiveMixState {
            overrides: state
                .controls
                .mix
                .iter()
                .map(|(&n, m)| (n, local_mix(m)))
                .collect(),
            muted_edges: state.controls.muted_edges.clone(),
        };
        let mut frozen = media::load_map(&assets.frozen)?;
        let first = self.engine.is_none();
        if first {
            let engine = EngineHandle::start_with(
                ws,
                state.position.tick,
                request.silent,
                request.fast,
                None,
                None,
            )?;
            self.midi = Some(MidiWorker::new(
                engine.inner.cmd_tx.clone(),
                engine.inner.telemetry.clone(),
            ));
            self.engine = Some(engine);
        } else {
            let mode = if gapless {
                SwapMode::Gapless
            } else {
                SwapMode::Seek(state.position.tick)
            };
            self.local()?.load_workspace_with_frozen(
                Box::new(ws),
                mode,
                Some(mix.clone()),
                std::mem::take(&mut frozen),
            );
        }
        let engine = self.local()?;
        while engine.is_load_pending() {
            anyhow::ensure!(
                !engine.inner.stop_flag.load(Ordering::Acquire),
                "engine stopped during installation"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        anyhow::ensure!(
            engine.loaded_seq() == engine.latest_load_seq(),
            "{}",
            engine
                .take_error()
                .unwrap_or_else(|| "live graph failed to load".into())
        );
        if first {
            engine.send(EngineCmd::SetAllMix {
                overrides: mix.overrides,
                muted_edges: mix.muted_edges,
            });
            for (n, input) in frozen {
                engine.send(EngineCmd::SetFrozenInput(n, Some(input)));
            }
            if state.position.sample_rate == engine.sample_rate() {
                engine.send(EngineCmd::RestorePosition(
                    state.position.frame,
                    state.position.tick,
                ));
            }
        }
        engine.send(EngineCmd::SetLoop(state.loop_span));
        engine.send(EngineCmd::SetLooping(state.looping));
        engine.send(EngineCmd::SetSeekMode(if state.exact_seek {
            SeekMode::Exact
        } else {
            SeekMode::PreRoll
        }));
        engine.send(EngineCmd::SetScoreMutedNodes(
            state.controls.score_muted.clone(),
        ));
        for (&node, plugin) in &state.plugins {
            if let Some(capture) = &plugin.capture {
                engine.restore_plugin(node, capture.bytes.clone())?;
            }
        }
        for (&node_id, values) in &state.controls.params {
            for (&param, &value) in values {
                engine.send(EngineCmd::SetDeviceParam {
                    node_id,
                    param,
                    value,
                });
            }
        }
        self.previous = self.program;
        self.program = state.program;
        Ok(())
    }

    fn apply(&mut self, action: &Action<Effect>, request: &Request) -> Result<Applied> {
        let mut captured = None;
        let mut refusal = None;
        match action {
            Action::Install { state, gapless } => self.install(state, *gapless, request)?,
            Action::Restore(state) => self.install(state, false, request)?,
            Action::Editor { .. } | Action::Capture(_) => {
                let result = match action {
                    Action::Editor { node, open } => {
                        self.local()?.plugin_editor(*node, *open).map(|()| None)
                    }
                    Action::Capture(node) => self.local()?.capture_plugin(*node).map(Some),
                    _ => unreachable!(),
                };
                match result {
                    Ok(bytes) => captured = bytes,
                    Err(e) if e.is::<plugin_control::Refused>() => refusal = Some(e.to_string()),
                    Err(e) => return Err(e),
                }
            }
            Action::Effect(Effect::Midi(m)) => self
                .midi
                .as_mut()
                .context("missing MIDI worker")?
                .command(m.clone()),
            other => self.local()?.send(super::local_command(other)?),
        }
        self.barrier()?;
        Ok(Applied {
            observation: self.observation()?,
            captured,
            refusal,
        })
    }
}

pub(in crate::engine) fn local_command(other: &Action<Effect>) -> Result<EngineCmd> {
    Ok(match other {
        Action::SetPlaying(true) => EngineCmd::Play,
        Action::SetPlaying(false) | Action::Shutdown => EngineCmd::Pause,
        Action::Seek(t) => EngineCmd::SeekTick(*t),
        Action::Loop(span) => EngineCmd::SetLoop(*span),
        Action::Looping(l) => EngineCmd::SetLooping(*l),
        Action::ExactSeek(exact) => EngineCmd::SetSeekMode(if *exact {
            SeekMode::Exact
        } else {
            SeekMode::PreRoll
        }),
        Action::TrackMix(node, m) => EngineCmd::SetTrackMix {
            node_id: *node,
            mix: local_mix(m),
        },
        Action::AllMix { mix, muted_edges } => EngineCmd::SetAllMix {
            overrides: mix.iter().map(|(&n, m)| (n, local_mix(m))).collect(),
            muted_edges: muted_edges.clone(),
        },
        Action::ScoreMuted(nodes) => EngineCmd::SetScoreMutedNodes(nodes.clone()),
        Action::Parameter(node, param, value) => EngineCmd::SetDeviceParam {
            node_id: *node,
            param: *param,
            value: *value,
        },
        Action::Effect(e) => e.local()?,
        _ => anyhow::bail!("operation needs the live loader"),
    })
}

pub fn serve_live_engine() -> Result<()> {
    let (epoch, mut stream) = muz_workspace::live_process::worker_channel()?;
    let mut fence = WorkerFence::new(epoch);
    let mut worker = Worker::default();
    loop {
        let Some(request) = wire::read::<Request>(&mut stream)? else {
            return Ok(());
        };
        let mut response = Response {
            ack: None,
            progress: None,
            meter: None,
            midi: Vec::new(),
            failure: None,
            editors: BTreeSet::new(),
        };
        let mut done = false;
        if let Some(cmd) = &request.command {
            let ack = fence.dispatch(cmd, |a| {
                worker
                    .apply(a, &request)
                    .map_err(|e| Fault::Load(format!("{e:#}")))
            })?;
            worker.through = ack.stamp.sequence;
            done = ack.result.is_err() || matches!(cmd.action, Action::Shutdown);
            response.ack = Some(ack);
        } else {
            // A responsive control socket does not prove the DSP is advancing.
            // A wedged processor must also miss its heartbeat.
            worker.barrier()?;
            worker.serial += 1;
            response.progress = Some(Progress {
                epoch,
                through: worker.through,
                serial: worker.serial,
                observation: worker.observation()?,
            });
        }
        if let Some(engine) = &worker.engine {
            let t = &engine.inner.telemetry;
            if let Some(failure) = t.fatal.get() {
                response.failure = Some(failure.clone());
                done = true;
            }
            response.editors = t.editors.lock().unwrap().clone();
            fence.retain_editors(&response.editors);
            response.meter = Some(Heartbeat::capture(
                epoch.generation,
                t,
                &engine.inner.cursors,
            ));
        }
        if let Some(midi) = &worker.midi {
            response.midi = midi.drain();
        }
        if let Some(progress) = &response.progress {
            fence.observe_progress(progress);
        }
        wire::write(&mut stream, &response)?;
        if done {
            return Ok(());
        }
    }
}

#[test]
fn a_lost_device_fences_the_worker_even_with_an_older_warning() {
    let t = SharedTelemetry::new(Default::default(), "simulated".into());
    t.report("older warning".into());
    t.stream_error(cpal::ErrorKind::Xrun, &"late");
    assert!(t.fatal.get().is_none());
    t.stream_error(cpal::ErrorKind::DeviceNotAvailable, &"unplugged");
    assert_eq!(
        t.fatal.get(),
        Some(&Fault::Device("Audio stream error: unplugged".into()))
    );
    assert_eq!(t.take_error().as_deref(), Some("older warning"));
}
