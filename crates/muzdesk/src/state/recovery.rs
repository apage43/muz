//! Playback may stop while the written document, edits and offline jobs stay usable.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    Restart,
    Replace,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EngineStatus {
    pub fault: Option<String>,
    pub recovering: bool,
    pub needs_repair: bool,
    pub dirty: BTreeSet<NodeId>,
    pub captured: BTreeSet<NodeId>,
    pub editors: BTreeSet<NodeId>,
}

impl EngineStatus {
    fn read(engine: &EngineHandle) -> Self {
        Self {
            fault: engine.fault(),
            recovering: engine.recovering(),
            needs_repair: engine.needs_repair(),
            dirty: engine.dirty_plugins(),
            captured: engine.captured_plugins(),
            editors: engine.open_editors(),
        }
    }

    pub fn stopped(&self) -> bool {
        self.fault.is_some() || self.recovering
    }

    /// A graph for another source must never become audible under the
    /// current document. Hold new loads while capture or recovery is pending.
    pub fn defers_source(&self) -> bool {
        self.recovering || (self.fault.is_none() && !self.dirty.is_empty())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EngineRecovery {
    pub status: EngineStatus,
    pub changed_offline: bool,
    pub confirm: Option<RecoveryAction>,
}

impl EngineRecovery {
    pub fn can_restart(&self) -> bool {
        self.status.fault.is_some() && !self.changed_offline && !self.status.needs_repair
    }

    pub fn can_replace(&self) -> bool {
        self.status.fault.is_some() || !self.status.dirty.is_empty()
    }

    pub fn loses_state(&self, action: RecoveryAction) -> bool {
        !self.status.dirty.is_empty()
            || (action == RecoveryAction::Replace && !self.status.captured.is_empty())
    }

    pub fn source_changed(&mut self) {
        self.confirm = None;
        self.changed_offline = self.status.fault.is_some();
    }
}

impl DeskState {
    pub(crate) fn live_swap_blocked(&self) -> bool {
        let status = &self.recovery.status;
        status.stopped() || !status.dirty.is_empty()
    }

    pub(crate) fn poll_recovery(&mut self) -> bool {
        if !self.shell.show_engine_popover {
            self.recovery.confirm = None;
        }
        let Some(engine) = &self.services.engine else {
            return false;
        };
        self.observe_engine(EngineStatus::read(engine))
    }

    fn observe_engine(&mut self, status: EngineStatus) -> bool {
        if self.recovery.status == status {
            return false;
        }
        let previous = std::mem::replace(&mut self.recovery.status, status);
        self.recovery.confirm = None;
        let status = &self.recovery.status;
        if status.fault.is_some()
            && !status.recovering
            && (previous.fault.is_none() || previous.recovering)
        {
            // The failed generation cannot acknowledge pending loads. Keep
            // the installed document and outstanding edits. Never retry a
            // failed graph just because a watcher or telemetry timer fired.
            self.stop_live_transport();
            self.loading_seq = None;
            self.engine_loading_piece = None;
            self.pending_source_load = None;
            if self.loading_piece_label.is_none() {
                self.pending_switch_target = None;
                self.is_compatible_switch = false;
                self.switch_origin = None;
            }
            self.edits.audition.worker_stopped();
            self.pending_vocal_audio = None;
            self.reset_midi_monitor();
            let _ = self.keyboard.release_all();
            self.noodle.panic(None);
            self.noodle_replay_progress = None;
            self.node_cpu_pct.clear();
            self.telemetry.master_peak_l = 0.;
            self.telemetry.master_peak_r = 0.;
            self.telemetry.strip_peak_l.fill(0.);
            self.telemetry.strip_peak_r.fill(0.);
            self.sync_live_bindings();
        } else if previous.stopped() && !status.stopped() {
            self.recovery.changed_offline = false;
            self.last_telemetry_seq = u64::MAX;
            self.set_status("Live engine ready. Press Play to resume.");
        }
        true
    }

    fn stop_live_transport(&mut self) {
        self.transport.playing = false;
        self.transport.play_when_ready = false;
        self.transport.output = crate::engine::OutputSource::Idle;
        self.telemetry.playing = 0;
        if let Some(origin) = &mut self.switch_origin {
            origin.playing = false;
        }
    }

    pub(crate) fn request_recovery(&mut self, action: RecoveryAction, confirmed: bool) {
        // Never apply confirmation to a later fault, a different graph or
        // plugin edits that arrived while the question was visible.
        self.poll_recovery();
        let recovery = &mut self.recovery;
        if recovery.status.recovering
            || match action {
                RecoveryAction::Restart => !recovery.can_restart(),
                RecoveryAction::Replace => !recovery.can_replace(),
            }
        {
            return;
        }
        if confirmed && recovery.confirm != Some(action) {
            return;
        }
        if recovery.loses_state(action) && !confirmed {
            recovery.confirm = Some(action);
            return;
        }
        recovery.confirm = None;
        let Some(engine) = self.services.engine.clone() else {
            return;
        };
        self.stop_live_transport();
        match action {
            RecoveryAction::Restart => engine.request_restart(confirmed),
            RecoveryAction::Replace => {
                self.loading_seq = Some(
                    engine.request_replace(Box::new(self.document.workspace.clone()), confirmed),
                );
            }
        }
        self.recovery.status.recovering = true;
        self.set_status("Starting live engine…");
    }

    pub(crate) fn plugin_command(&mut self, node: NodeId, editor: Option<bool>) {
        self.poll_recovery();
        if self.recovery.status.stopped()
            || self.loading_seq.is_some()
            || !self
                .mix_reference_topology()
                .devices
                .iter()
                .any(|d| d.node_id == node && d.is_external_plugin())
        {
            return;
        }
        let Some(engine) = &self.services.engine else {
            return;
        };
        match editor {
            Some(open) => engine.request_editor(node, open),
            None => engine.request_capture(node),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn session() -> DeskState {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("score.mz");
        std::fs::write(&file, "piece recovery\nmeter 4/4\ntempo 120bpm\nform main:1\npart line in main : Poly { score { | c4:w | } }\ntrack melody = line -> synth.studio() -> master\n").unwrap();
        DeskState::load_project_dir(&file, true)
    }

    #[test]
    fn fault_cancels_autoplay_and_pending_load_but_leaves_document_and_edits() {
        let mut desk = session();
        let generation = desk.document.source_generation;
        desk.document.revision = 7;
        desk.edits
            .rebase_conflicts
            .insert("pending".into(), "review".into());
        desk.loading_seq = Some(5);
        desk.engine_loading_piece = Some("New score".into());
        desk.transport.play_when_ready = true;
        desk.transport.playing = true;
        desk.telemetry.current_tick = 4200;
        let stopped = EngineStatus {
            fault: Some("Worker timed out".into()),
            ..Default::default()
        };
        assert!(desk.observe_engine(stopped.clone()));
        assert!(!desk.observe_engine(stopped));
        assert!(!desk.transport.playing && !desk.transport.play_when_ready);
        assert_eq!(desk.playhead_tick(), ScoreTick(4200));
        assert!(desk.loading_seq.is_none() && !desk.is_piece_loading());
        assert_eq!(desk.document.source_generation, generation);
        assert_eq!(desk.document.revision, 7);
        assert!(desk.edits.rebase_conflicts.contains_key("pending"));
        desk.play();
        assert!(!desk.transport.playing && desk.shell.show_engine_popover);
        assert!(desk.recovery.can_restart());
        let source = PreparedSource::prepare(desk.document.workspace.clone());
        desk.install_prepared_source(source, false, false, "Refreshed".into());
        assert!(desk.document.source_generation > generation);
        assert!(desk.recovery.can_replace() && !desk.recovery.can_restart());
        assert!(!desk.transport.playing);
    }

    #[test]
    fn dirty_defers_refresh_and_confirmation_expires_when_state_changes() {
        let mut desk = session();
        let generation = desk.document.source_generation;
        let dirty = EngineStatus {
            dirty: [NodeId(4)].into(),
            ..Default::default()
        };
        desk.observe_engine(dirty);
        let source = PreparedSource::prepare(desk.document.workspace.clone());
        desk.install_prepared_source(source, false, false, "Refreshed".into());
        desk.start_queued_source_load();
        assert_eq!(desk.document.source_generation, generation);
        assert!(desk.live_swap_blocked() && desk.queued_source_load.is_some());
        desk.shell.show_engine_popover = true;
        desk.request_recovery(RecoveryAction::Replace, false);
        assert_eq!(desk.recovery.confirm, Some(RecoveryAction::Replace));
        desk.observe_engine(EngineStatus {
            captured: [NodeId(4)].into(),
            ..Default::default()
        });
        assert!(desk.recovery.confirm.is_none());
        assert!(!desk.live_swap_blocked());
        desk.start_queued_source_load();
        assert!(desk.queued_source_load.is_none());
        assert!(desk.document.source_generation > generation);
    }

    #[test]
    fn repeated_fault_offers_replacement_only_and_explicit_discard() {
        let mut desk = session();
        desk.observe_engine(EngineStatus {
            fault: Some("Plugin failed twice".into()),
            needs_repair: true,
            dirty: [NodeId(4)].into(),
            ..Default::default()
        });
        desk.shell.show_engine_popover = true;
        desk.viewport = (1280., 720.);
        let mut rt = Runtime::new(
            desk,
            crate::view::desk_view,
            (1280., 720.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        rt.frame(0.016);
        assert!(rt.presented("engine-fault").is_some());
        assert!(rt.presented("engine-restart").is_none());
        assert!(rt.presented("engine-replace").is_some());
        rt.state.request_recovery(RecoveryAction::Replace, false);
        rt.invalidate();
        rt.frame(0.032);
        assert!(rt.presented("engine-confirm-discard").is_some());
        assert!(rt.presented("engine-cancel-discard").is_some());
    }
}
