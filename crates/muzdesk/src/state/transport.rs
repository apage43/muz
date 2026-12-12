//! Transport intent and navigation. The engine still owns the output clock.
use super::*;
#[derive(Clone, Debug)]
pub struct DeskTransport {
    pub(crate) output: crate::engine::OutputSource,
    pub playing: bool,
    pub looping: bool,
    pub loop_span: Option<TickSpan>,
    /// Seeks resume sample-identical to playing from the start, at the cost of checkpoints
    /// saved while playing; off, a seek pre-rolls a few seconds with held notes chased.
    pub perfect_seek: bool,
    pub follow_playhead: bool,
    pub follow_paused_by_scroll: bool,
    /// If the user presses Play while a piece switch is still compiling or loading instruments,
    /// start playing automatically the instant the new piece is ready.
    pub play_when_ready: bool,
    pub playback_source_mode: PlaybackSourceMode,
}
impl Default for DeskTransport {
    fn default() -> Self {
        Self {
            output: crate::engine::OutputSource::Idle,
            playing: false,
            looping: false,
            loop_span: None,
            perfect_seek: false,
            follow_playhead: true,
            follow_paused_by_scroll: false,
            play_when_ready: false,
            playback_source_mode: PlaybackSourceMode::default(),
        }
    }
}

impl DeskTransport {
    fn toggle_queue(&mut self) {
        self.play_when_ready = !self.play_when_ready;
    }
    fn play(&mut self) {
        self.play_when_ready = false;
        self.playing = true;
        self.resume_follow();
    }
    fn pause(&mut self) {
        self.play_when_ready = false;
        self.playing = false;
    }
    fn resume_follow(&mut self) {
        if self.follow_paused_by_scroll {
            self.follow_playhead = true;
            self.follow_paused_by_scroll = false;
        }
    }
    /// Returns true when the engine needs a new loop range.
    fn toggle_loop(&mut self, fallback: Option<TickSpan>) -> bool {
        self.looping = !self.looping;
        if self.looping && self.loop_span.is_none() {
            self.loop_span = fallback;
            true
        } else {
            false
        }
    }
}
#[test]
fn transport_consumes_queued_play_and_keeps_explicit_loop_and_follow_choices() {
    let mut t = DeskTransport {
        follow_playhead: false,
        ..DeskTransport::default()
    };
    t.toggle_queue();
    assert!(!t.playing && t.play_when_ready);
    t.pause();
    assert!(!t.playing && !t.play_when_ready);
    t.toggle_queue();
    t.play();
    assert!(t.playing && !t.play_when_ready && !t.follow_playhead);
    t.pause();
    t.follow_paused_by_scroll = true;
    t.play();
    assert!(t.follow_playhead && !t.follow_paused_by_scroll);
    let span = Some(TickSpan {
        start: ScoreTick(1),
        end: ScoreTick(3),
    });
    assert!(t.toggle_loop(span));
    assert!(!t.toggle_loop(None));
    assert!(!t.toggle_loop(None));
    assert!(t.looping);
    assert_eq!(t.loop_span, span);
}

impl DeskState {
    // ---- Transport & Navigation ----

    pub fn play(&mut self) {
        if self.recovery.status.stopped() {
            self.shell.show_engine_popover = true;
            self.shell.show_diagnostics_popover = false;
            return;
        }
        if !self.is_compatible_switch
            && let Some((target, _)) = self.piece_loading_summary()
        {
            self.transport.play_when_ready = true;
            if let Some(origin) = &mut self.switch_origin {
                origin.playing = true;
            }
            self.set_status(format!(
                "Will play {target} as soon as it finishes loading…"
            ));
            return;
        }
        if !self.transport.looping && self.playhead_tick() >= self.total_ticks() {
            self.telemetry.current_tick = 0;
            self.telemetry.current_frame = 0;
        }
        self.transport.play();
        self.telemetry.playing = 1;
        self.refresh_provenance(std::time::Instant::now(), true);
        if self.transport.playback_source_mode == PlaybackSourceMode::Bounce
            && self.active_bounce_record_id().is_none()
            && !self
                .bg_jobs
                .values()
                .any(|entry| entry.kind == BgJobKind::Bounce)
        {
            self.refresh_bounce_for_mix();
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::Play);
        }
        self.update_follow_playhead();
        self.set_status(format!(
            "Playing {} at {}",
            self.document.topology.piece_name,
            self.playhead_bar_beat()
        ));
    }

    pub fn pause(&mut self) {
        let tick = self.playhead_tick();
        if let Some(origin) = &mut self.switch_origin {
            origin.playing = false;
            origin.tick = tick;
        }
        self.transport.pause();
        self.telemetry.playing = 0;
        self.refresh_provenance(std::time::Instant::now(), true);
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::Pause);
        }
        self.set_status(format!("Paused at {}", self.playhead_bar_beat()));
    }

    pub fn toggle_play(&mut self) {
        if self.recovery.status.stopped() {
            self.shell.show_engine_popover = true;
            self.shell.show_diagnostics_popover = false;
            return;
        }
        if !self.is_compatible_switch
            && let Some((target, _)) = self.piece_loading_summary()
        {
            self.transport.toggle_queue();
            if let Some(origin) = &mut self.switch_origin {
                origin.playing = self.transport.play_when_ready;
            }
            self.set_status(if self.transport.play_when_ready {
                format!("Queued to play {target} as soon as it's ready…")
            } else {
                format!("Loading {target}… (play cancelled)")
            });
            return;
        }
        if self.transport.playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn seek_to_tick(&mut self, tick: ScoreTick) {
        let clamped = ScoreTick(tick.0.clamp(0, self.total_ticks().0));
        if let Some(origin) = &mut self.switch_origin {
            origin.tick = clamped;
        }
        let secs = self.document.topology.spine.ticks_to_seconds(clamped).0;
        self.telemetry.current_tick = clamped.0;
        self.telemetry.current_frame = (secs * f64::from(self.audio_sample_rate()))
            .round()
            .max(0.0) as u64;
        self.handle_bounce_transport_edit(clamped);
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SeekTick(clamped));
        }
        self.refresh_provenance(std::time::Instant::now(), true);
        self.sync_keyboard_to_playhead();
        self.sync_live_bindings();
    }

    pub fn skip_to_first_sound(&mut self) {
        let t = first_sounding_tick(&self.document.workspace);
        self.seek_to_tick(t);
        self.set_status(format!(
            "Skipped to first sound ({})",
            self.playhead_bar_beat()
        ));
    }

    pub fn first_sound_tick(&self) -> ScoreTick {
        first_sounding_tick(&self.document.workspace)
    }

    pub fn seek_to_section(&mut self, sec_idx: usize) {
        if let Some(sec) = self.document.topology.spine.sections.get(sec_idx).cloned() {
            self.seek_to_tick(sec.span.start);
            self.on_selection_or_playhead_changed();
            self.set_status(format!("Section {}", self.humanized_section_name(&sec.id)));
        }
    }

    pub fn loop_section(&mut self, sec_idx: usize) {
        if let Some(sec) = self.document.topology.spine.sections.get(sec_idx).cloned() {
            self.transport.looping = true;
            self.set_loop_span(Some(sec.span));
            self.seek_to_tick(sec.span.start);
            self.sync_note_scope_from_context();
            self.handle_bounce_transport_edit(self.playhead_tick());
            self.on_selection_or_playhead_changed();
            self.set_status(format!("Looping {}", self.humanized_section_name(&sec.id)));
        }
    }

    pub fn set_loop_span(&mut self, span: Option<TickSpan>) {
        self.transport.loop_span = span;
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetLoop(span));
            eng.send(EngineCmd::SetLooping(self.transport.looping));
        }
        self.handle_bounce_transport_edit(self.playhead_tick());
        self.sync_note_scope_from_context();
    }

    pub fn toggle_loop(&mut self) {
        let fallback = self
            .selection
            .bars
            .or_else(|| self.active_section().map(|s| s.span));
        if self.transport.toggle_loop(fallback) {
            let span = self.transport.loop_span;
            if let Some(eng) = &self.services.engine {
                eng.send(EngineCmd::SetLoop(span));
            }
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetLooping(self.transport.looping));
        }
        self.handle_bounce_transport_edit(self.playhead_tick());
        self.set_status(if self.transport.looping {
            "Loop on"
        } else {
            "Loop off"
        });
    }

    pub fn set_bar_selection(&mut self, span: Option<TickSpan>) {
        self.selection.bars = span;
        self.sync_note_scope_from_context();
        self.on_selection_or_playhead_changed();
    }

    pub fn clear_selection(&mut self) {
        self.selection.bars = None;
        self.sync_note_scope_from_context();
    }

    pub fn jump_home(&mut self) {
        self.transport.resume_follow();
        if self.transport.follow_playhead {
            self.camera.scroll_beat = 0.0;
        }
        self.seek_to_tick(ScoreTick::ZERO);
        self.on_selection_or_playhead_changed();
        self.set_status("Jumped to bar 1");
    }

    pub fn jump_end(&mut self) {
        let end = self.total_ticks();
        self.seek_to_tick(end);
        if self.transport.follow_playhead {
            self.ensure_playhead_visible(true);
        }
        self.on_selection_or_playhead_changed();
        self.set_status("Jumped to end of piece");
    }

    pub fn jump_section(&mut self, delta: isize) {
        let len = self.document.topology.spine.sections.len();
        if len == 0 {
            return;
        }
        let cur_idx = self
            .active_section()
            .and_then(|a| {
                self.document
                    .topology
                    .spine
                    .sections
                    .iter()
                    .position(|s| s.id == a.id)
            })
            .unwrap_or(0);
        let next = (cur_idx as isize + delta).clamp(0, len as isize - 1) as usize;
        self.seek_to_section(next);
    }

    pub fn step_bars(&mut self, delta_bars: i64) {
        let tick = self.playhead_tick();
        let current = self.document.bars.number_at(tick);
        let next = i64::from(current).saturating_add(delta_bars);
        let target = if next < i64::from(self.document.bars.first_number()) {
            ScoreTick::ZERO
        } else if next > i64::from(self.document.bars.last_number()) {
            self.total_ticks()
        } else if let Some(dest) = self.document.bars.span(next as u32, next as u32) {
            let offset = self
                .document
                .bars
                .at(tick)
                .map_or(0, |b| tick.0 - b.bar.start.0);
            ScoreTick((dest.start.0 + offset).min(dest.end.0 - 1))
        } else {
            return;
        };
        self.seek_to_tick(target);
        if self.transport.follow_playhead {
            self.ensure_playhead_visible(true);
        }
    }
}

impl DeskState {
    pub(crate) fn output_summary(&self) -> String {
        use crate::engine::{OutputSource, SeekMode};
        if self.silent {
            return "Silent mode · no device output".into();
        }
        match self.transport.output {
            OutputSource::Idle => "No device frames".into(),
            OutputSource::Live(g, mode) => format!(
                "Last output · live {g} · {}",
                match mode {
                    SeekMode::PreRoll => "4 s pre-roll",
                    SeekMode::Exact => "perfect seek",
                }
            ),
            OutputSource::Bounce(id) => format!("Last output · bounce #{id}"),
            OutputSource::Trial(g, side) => format!("Last output · pair {g} · {}", side.label()),
            OutputSource::Crossfade => "Last output · crossfade".into(),
        }
    }
}
