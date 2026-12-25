use super::*;
use crate::engine::BouncePlayback;
use muz_render::RenderScope;
use muz_types::FormSpine;

pub type ScoreSpan = TickSpan;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackSourceMode {
    #[default]
    Auto,
    Live,
    Bounce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum BounceScope {
    WholePiece,
    Loop(ScoreSpan),
}

#[derive(Clone, Debug, PartialEq)]
pub enum BounceStatus {
    Rendering(f32),
    Ready(PathBuf),
    MemoryOnly,
    Failed(String),
    Stale,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BounceRecord {
    pub id: u64,
    pub target: Option<PathBuf>,
    pub scope: BounceScope,
    pub source_generation: u64,
    pub revision: u64,
    pub pending: usize,
    pub status: BounceStatus,
    pub duration_secs: f64,
    pub cached_hit: bool,
    pub(crate) artifact: Option<BounceArtifact>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BounceArtifact {
    pub(crate) receipt: Option<Box<muz_proto::RecordingReceipt>>,
    pub(crate) receipt_help: String,
    spine: Arc<FormSpine>,
    start_frame: u64,
    frames: usize,
    rate: u32,
    audible_tracks: BTreeSet<String>,
    workspace_key: String,
    mix_signature: String,
}

#[derive(Clone, Debug)]
pub(super) struct ActiveBounce {
    stamp: BounceStamp,
    pub(super) playback: BouncePlayback,
    scope: BounceScope,
    pub(super) audible_tracks: BTreeSet<String>,
    pub(super) selected_from_history: bool,
}

pub struct BounceJobOutput {
    pub(crate) audio: CachedAudio,
    pub(super) revision: u64,
    pub(super) sample_rate: u32,
    pub(super) mix_signature: String,
    pub(super) cached_hit: bool,
    pub(super) start_playing: bool,
    pub(super) audible_tracks: BTreeSet<String>,
    /// Why the audio was not saved, when it is damaged.
    pub(super) damage: Option<String>,
}

impl std::fmt::Debug for BounceJobOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BounceJobOutput")
            .field("path", &self.audio.path)
            .field("cached_hit", &self.cached_hit)
            .finish_non_exhaustive()
    }
}

impl DeskState {
    pub fn set_playback_source_mode(&mut self, mode: PlaybackSourceMode) {
        if self.transport.playback_source_mode == mode {
            return;
        }
        self.cancel_bg_job_kind(&BgJobKind::Bounce);
        self.transport.playback_source_mode = mode;
        if mode == PlaybackSourceMode::Bounce {
            self.dismiss_bounce_prompt();
            self.refresh_bounce_for_mix();
        } else {
            self.clear_active_bounce();
        }
    }

    pub fn dismiss_bounce_prompt(&mut self) {
        self.suggest_bounce_prompt = false;
        self.audio_backend.underruns_since = Some(Instant::now());
    }

    pub fn refresh_bounce_for_mix(&mut self) {
        self.transport.playback_source_mode = PlaybackSourceMode::Bounce;
        self.dismiss_bounce_prompt();
        self.request_bounce(self.current_bounce_scope(), false);
    }

    pub fn return_to_live_playback(&mut self) {
        self.set_playback_source_mode(PlaybackSourceMode::Live);
    }

    pub fn start_bounce(&mut self, scope: BounceScope) {
        self.transport.playback_source_mode = PlaybackSourceMode::Bounce;
        self.dismiss_bounce_prompt();
        self.request_bounce(scope, false);
    }

    pub fn active_loop_bounce_scope(&self) -> Option<BounceScope> {
        self.transport
            .loop_span
            .or(self.selection.bars)
            .map(BounceScope::Loop)
    }

    pub(crate) fn active_bounce_stamp(&self) -> Option<BounceStamp> {
        self.audio_backend
            .bounce
            .as_ref()
            .map(|active| active.stamp)
    }

    pub fn active_bounce_record_id(&self) -> Option<u64> {
        self.audio_backend
            .bounce
            .as_ref()
            .map(|active| active.stamp.id)
    }

    pub fn loading_bounce_record_id(&self) -> Option<u64> {
        let (job_id, record_id) = self.audio_backend.loading_bounce?;
        self.bg_jobs.contains_key(&job_id).then_some(record_id)
    }

    pub(in crate::state) fn bounce_artifact_job_id(&self) -> Option<BgJobId> {
        self.audio_backend.loading_bounce.map(|(job_id, _)| job_id)
    }

    pub fn play_bounce_record(&mut self, record_id: u64) {
        let Some(record) = self
            .bounce_history
            .iter()
            .find(|rec| rec.id == record_id)
            .cloned()
        else {
            return;
        };
        let (BounceStatus::Ready(path), Some(artifact)) = (record.status, record.artifact) else {
            return;
        };
        if self.pending_switch_target.is_some() || artifact.rate != self.audio_sample_rate() {
            return;
        }
        self.transport.playback_source_mode = PlaybackSourceMode::Bounce;
        self.dismiss_bounce_prompt();
        if let Some(active) = &mut self.audio_backend.bounce
            && active.stamp.id == record_id
        {
            active.selected_from_history = true;
            self.cancel_bg_job_kind(&BgJobKind::Bounce);
            self.play_loaded_bounce(record.scope);
            return;
        }

        let BounceArtifact {
            rate,
            start_frame,
            frames,
            ..
        } = artifact;
        let job = self.register_bg_job(BgJobKind::Bounce, "Bounce".into());
        self.audio_backend.loading_bounce = Some((job.stamp.job_id, record_id));
        self.spawn_bg_job(
            job,
            "mz-bounce-load",
            move |entry| {
                audio_cache::load_artifact(&path, rate, start_frame, frames, &entry.cancel)
                    .map_err(|err| err.to_string())
            },
            move |job, result| BgCompletion::BounceArtifactLoaded {
                job,
                record_id,
                rate,
                result,
            },
        );
    }

    fn play_loaded_bounce(&mut self, scope: BounceScope) {
        if self.abx.compare_active {
            self.stop_abx_compare();
        }
        if let BounceScope::Loop(span) = scope {
            self.transport.looping = true;
            self.transport.loop_span = Some(span);
            self.telemetry.current_tick = span.start.0;
            if let Some(active) = &self.audio_backend.bounce {
                self.telemetry.current_frame = active.playback.start_frame();
            }
            if let Some(engine) = &self.services.engine {
                engine.send(EngineCmd::SetLoop(Some(span)));
                engine.send(EngineCmd::SetLooping(true));
                engine.send(EngineCmd::SeekTick(span.start));
            }
            self.sync_note_scope_from_context();
            self.sync_keyboard_to_playhead();
            self.sync_live_bindings();
        }
        self.play();
    }

    pub(in crate::state) fn complete_bounce_artifact(
        &mut self,
        stamp: BgJobStamp,
        record_id: u64,
        rate: u32,
        result: Result<CachedAudio, String>,
    ) {
        if self.audio_backend.loading_bounce != Some((stamp.job_id, record_id))
            || self.finish_bg_job(&stamp).is_none()
        {
            return;
        }
        self.audio_backend.loading_bounce = None;
        if self.pending_switch_target.is_some()
            || self.transport.playback_source_mode != PlaybackSourceMode::Bounce
            || rate != self.audio_sample_rate()
        {
            return;
        }
        let Some(record) = self
            .bounce_history
            .iter_mut()
            .find(|record| record.id == record_id)
        else {
            return;
        };
        match result {
            Ok(audio) => {
                let record = record.clone();
                if let Some(artifact) = &record.artifact {
                    self.activate_bounce(&record, artifact, audio, true);
                    self.play_loaded_bounce(record.scope);
                }
            }
            Err(err) => {
                record.status = BounceStatus::Failed(err.clone());
                self.report_bg_job_error(Some(stamp), BgJobKind::Bounce, err);
            }
        }
    }

    fn current_bounce_scope(&self) -> BounceScope {
        if self.transport.looping
            && let Some(span) = self.transport.loop_span
            && contains_tick(span, self.playhead_tick())
        {
            return BounceScope::Loop(span);
        }
        BounceScope::WholePiece
    }

    fn request_bounce(&mut self, scope: BounceScope, start_playing: bool) {
        if self.pending_switch_target.is_some() {
            return;
        }
        let rate = self.audio_sample_rate();
        let topo = self.mix_reference_topology().clone();
        let mix = self.offline_mix(&topo, None);
        let mix_signature = mix.signature();
        let revision = self.document.revision;
        let audible_tracks = topo
            .tracks
            .iter()
            .filter(|track| {
                let out = track.insert_nodes.last().copied().or(track.instrument_node);
                out.and_then(|id| mix.live.overrides.get(&id))
                    .is_none_or(|value| value.audible)
                    && !mix.score_muted.contains(&track.track_id)
            })
            .map(|track| track.track_id.clone())
            .collect();
        let workspace_key = self.audible_workspace_key().to_owned();
        let cache_dir = self.audio_backend.bounce_cache_dir.clone();
        let job = self.register_bg_job(BgJobKind::Bounce, "Bounce".into());
        self.bounce_history.insert(
            0,
            BounceRecord {
                id: job.stamp.job_id,
                target: job.stamp.target.clone(),
                scope,
                source_generation: job.stamp.source_generation,
                revision,
                pending: self.edits.changes.len(),
                status: BounceStatus::Rendering(0.0),
                duration_secs: 0.0,
                cached_hit: false,
                artifact: None,
            },
        );
        self.bounce_history.truncate(20);
        let (mut request, start_frame) = match bounce_request(&topo, scope, rate) {
            Ok(request) => request,
            Err(err) => {
                self.complete_bounce(job.stamp, Err(err.to_string()));
                return;
            }
        };
        request.receipt = true;
        request.overrides = mix.recorded_overrides(&topo);
        let ws = self.audible_workspace().clone();
        let daemon = self.services.daemon.clone();
        self.spawn_bg_job(
            job,
            "mz-bounce",
            move |entry| {
                let run = || -> Result<_> {
                    let key = audio_cache::key(&[
                        b"bounce",
                        workspace_key.as_bytes(),
                        &audio_cache::asset_key(&ws, &topo, rate),
                        mix_signature.as_bytes(),
                        &muz_graph::identity::audio_digest("desk-bounce", &scope),
                        &rate.to_le_bytes(),
                    ]);
                    let path = cache_dir.map(|dir| dir.join(format!("{key}.toml")));
                    let cached = path.as_deref().and_then(|p| {
                        audio_cache::load(p, &key, rate, start_frame, &entry.cancel).ok()
                    });
                    let cached_hit = cached.is_some();
                    let (audio, damage) = match cached {
                        Some(audio) => (audio, None),
                        None => {
                            let DeskAudio { output, damage } = render_desk_audio(
                                &ws,
                                topo,
                                mix,
                                RenderOrigin::Score(daemon.as_ref()),
                                &request,
                                rate,
                                entry,
                            )?;
                            ensure!(output.start_frame == start_frame);
                            let audio = audio_cache::publish(
                                path.as_deref().filter(|_| damage.is_none()),
                                &key,
                                rate,
                                start_frame,
                                output.master,
                                output.receipt,
                                &entry.cancel,
                            )?;
                            (audio, damage)
                        }
                    };
                    Ok(BounceJobOutput {
                        audio,
                        revision,
                        sample_rate: rate,
                        mix_signature,
                        cached_hit,
                        start_playing,
                        audible_tracks,
                        damage,
                    })
                };
                run().map_err(|err| err.to_string())
            },
            |job, result| BgCompletion::BounceDone { job, result },
        );
    }

    pub(in crate::state) fn complete_bounce(
        &mut self,
        stamp: BgJobStamp,
        result: Result<BounceJobOutput, String>,
    ) {
        if self.finish_bg_job(&stamp).is_none() {
            return;
        }
        let rate = self.audio_sample_rate();
        let spine = Arc::new(self.mix_reference_topology().spine.clone());
        let workspace_key = self.audible_workspace_key().to_owned();
        let mix_signature = self
            .offline_mix(self.mix_reference_topology(), None)
            .signature();
        let Some(record) = self
            .bounce_history
            .iter_mut()
            .find(|record| record.id == stamp.job_id)
        else {
            return;
        };
        match result {
            Ok(output) => {
                if self.document.revision != output.revision
                    || rate != output.sample_rate
                    || self.transport.playback_source_mode != PlaybackSourceMode::Bounce
                    || self.pending_switch_target.is_some()
                    || mix_signature != output.mix_signature
                {
                    record.status = BounceStatus::Stale;
                    return;
                }

                record.duration_secs = output.audio.pcm.0.len() as f64 / f64::from(rate);
                record.status = output
                    .audio
                    .path
                    .clone()
                    .map_or(BounceStatus::MemoryOnly, BounceStatus::Ready);
                record.cached_hit = output.cached_hit;
                let artifact = BounceArtifact {
                    receipt_help: output.audio.receipt.as_ref().map_or_else(String::new, |r| {
                        toml::to_string(r.as_ref()).unwrap_or_else(|_| r.pcm_sha256.clone())
                    }),
                    receipt: output.audio.receipt.clone(),
                    spine,
                    start_frame: output.audio.start_frame,
                    frames: output.audio.pcm.0.len(),
                    rate,
                    audible_tracks: output.audible_tracks,
                    workspace_key,
                    mix_signature: output.mix_signature,
                };
                record.artifact = Some(artifact.clone());
                let record = record.clone();
                self.activate_bounce(&record, &artifact, output.audio, false);
                if output.start_playing {
                    self.play_loaded_bounce(record.scope);
                }
                if let Some(damage) = output.damage {
                    self.report_bg_job_cause(
                        BgJobKind::Bounce,
                        "lost events",
                        format!("The bounce plays but was not saved: {damage}"),
                    );
                }
            }
            Err(err) => {
                record.status = BounceStatus::Failed(err.clone());
                self.report_bg_job_error(
                    Some(stamp),
                    BgJobKind::Bounce,
                    format!("Render failed: {err}"),
                );
            }
        }
    }

    fn activate_bounce(
        &mut self,
        record: &BounceRecord,
        artifact: &BounceArtifact,
        audio: CachedAudio,
        selected_from_history: bool,
    ) {
        let mut playback =
            BouncePlayback::new(audio.start_frame, audio.pcm, artifact.rate, &artifact.spine);
        playback.record_id = record.id;
        self.bounce_mix_stale = record.target != self.document.compile_target_path
            || record.source_generation != self.document.source_generation
            || artifact.workspace_key != self.audible_workspace_key()
            || self
                .offline_mix(self.mix_reference_topology(), None)
                .signature()
                != artifact.mix_signature;
        self.audio_backend.bounce = Some(ActiveBounce {
            stamp: BounceStamp {
                id: record.id,
                source: record.source_generation,
                revision: record.revision,
                pending: record.pending,
            },
            playback,
            scope: record.scope,
            audible_tracks: artifact.audible_tracks.clone(),
            selected_from_history,
        });
        self.push_bounce_playback();
    }

    pub(in crate::state) fn push_bounce_playback(&self) {
        if let Some(engine) = &self.services.engine {
            engine.send(EngineCmd::SetCachedBounce(
                self.audio_backend
                    .bounce
                    .as_ref()
                    .map(|bounce| bounce.playback.clone()),
            ));
        }
    }

    pub(in crate::state) fn clear_active_bounce(&mut self) {
        if self.audio_backend.bounce.take().is_some()
            && let Some(engine) = &self.services.engine
        {
            engine.send(EngineCmd::SetCachedBounce(None));
        }
        self.bounce_mix_stale = false;
    }

    pub(in crate::state) fn handle_bounce_transport_edit(&mut self, tick: ScoreTick) {
        let needs_whole =
            self.audio_backend
                .bounce
                .as_ref()
                .is_some_and(|bounce| match bounce.scope {
                    BounceScope::Loop(span) => {
                        !self.transport.looping
                            || self.transport.loop_span != Some(span)
                            || !contains_tick(span, tick)
                    }
                    BounceScope::WholePiece => false,
                });
        let pending_wrong_scope = self.bounce_history.first().is_some_and(|record| {
            matches!(record.status, BounceStatus::Rendering(_))
                && matches!(record.scope, BounceScope::Loop(span)
                    if !self.transport.looping || self.transport.loop_span != Some(span) || !contains_tick(span, tick))
        });
        if needs_whole || pending_wrong_scope {
            self.clear_active_bounce();
            self.request_bounce(self.current_bounce_scope(), false);
        }
    }

    pub(in crate::state) fn mark_bounce_cancelled(&mut self, id: u64) {
        if self
            .audio_backend
            .loading_bounce
            .is_some_and(|(job_id, _)| job_id == id)
        {
            self.audio_backend.loading_bounce = None;
            return;
        }
        if let Some(record) = self
            .bounce_history
            .iter_mut()
            .find(|record| record.id == id)
        {
            record.status = BounceStatus::Stale;
        }
    }

    pub(in crate::state) fn poll_bounce_progress(&mut self) -> bool {
        let Some(record) = self.bounce_history.first_mut() else {
            return false;
        };
        let Some(job) = self.bg_jobs.get(&record.id) else {
            return false;
        };
        let status =
            BounceStatus::Rendering(f32::from(job.progress_pct.load(Ordering::Relaxed)) / 100.0);
        if record.status == status {
            return false;
        }
        record.status = status;
        true
    }

    pub(crate) fn update_bounce_prompt(
        &mut self,
        engine: &EngineHandle,
        now: Instant,
        was_playing: bool,
    ) -> bool {
        if !self.transport.playing
            || !was_playing
            || self.active_bounce_record_id().is_some()
            || self.abx.compare_active
        {
            self.audio_backend.underruns_since = Some(now);
            return false;
        }
        if self.transport.playback_source_mode != PlaybackSourceMode::Bounce
            && !self.suggest_bounce_prompt
            && engine.has_recent_live_underruns(now, self.audio_backend.underruns_since)
        {
            self.suggest_bounce_prompt = true;
            return true;
        }
        false
    }

    pub(in crate::state) fn toggle_cached_render_play(&mut self) {
        if self.active_bounce_record_id().is_some() {
            self.return_to_live_playback();
        } else if self
            .bg_jobs
            .values()
            .any(|entry| entry.kind == BgJobKind::Bounce)
        {
            self.cancel_bg_job_kind(&BgJobKind::Bounce);
        } else {
            self.transport.playback_source_mode = PlaybackSourceMode::Bounce;
            self.dismiss_bounce_prompt();
            self.request_bounce(BounceScope::WholePiece, true);
        }
    }
}

fn bounce_request(
    topo: &SessionTopology,
    scope: BounceScope,
    rate: u32,
) -> Result<(RenderRequest, u64)> {
    match scope {
        BounceScope::WholePiece => Ok((RenderRequest::full(), 0)),
        BounceScope::Loop(span) => {
            let frame =
                |tick| (topo.spine.ticks_to_seconds(tick).0 * f64::from(rate)).round() as u64;
            let (start, end) = (frame(span.start), frame(span.end));
            ensure!(span.start >= ScoreTick::ZERO && start < end);
            Ok((
                RenderRequest {
                    scope: RenderScope::Span {
                        frames: start..end,
                        mode: SectionMode::Exact,
                    },
                    ..RenderRequest::full()
                },
                start,
            ))
        }
    }
}

fn contains_tick(span: TickSpan, tick: ScoreTick) -> bool {
    span.start <= tick && tick < span.end
}
