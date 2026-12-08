use super::*;
use crate::engine::BouncePlayback;
use muz_render::RenderScope;

pub type ScoreSpan = TickSpan;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackSourceMode {
    #[default]
    Auto,
    Live,
    Bounce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BounceScope {
    WholePiece,
    Loop(ScoreSpan),
}

#[derive(Clone, Debug, PartialEq)]
pub enum BounceStatus {
    Rendering(f32),
    Ready(PathBuf),
    Failed(String),
    Stale,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BounceRecord {
    pub id: u64,
    pub target: Option<PathBuf>,
    pub scope: BounceScope,
    pub source_generation: u64,
    pub status: BounceStatus,
    pub duration_secs: f64,
    pub cached_hit: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ActiveBounce {
    playback: BouncePlayback,
    scope: BounceScope,
    pub(super) audible_tracks: BTreeSet<String>,
}

pub struct BounceJobOutput {
    pub(crate) audio: CachedAudio,
    pub(super) revision: u64,
    pub(super) sample_rate: u32,
    pub(super) mix_signature: String,
    pub(super) cached_hit: bool,
    pub(super) start_playing: bool,
    pub(super) audible_tracks: BTreeSet<String>,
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
        if self.playback_source_mode == mode {
            return;
        }
        self.cancel_bg_job_kind(&BgJobKind::Bounce);
        self.playback_source_mode = mode;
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
        self.playback_source_mode = PlaybackSourceMode::Bounce;
        self.dismiss_bounce_prompt();
        self.request_bounce(self.current_bounce_scope(), false);
    }

    pub fn return_to_live_playback(&mut self) {
        self.set_playback_source_mode(PlaybackSourceMode::Live);
    }

    pub fn start_bounce(&mut self, scope: BounceScope) {
        self.playback_source_mode = PlaybackSourceMode::Bounce;
        self.dismiss_bounce_prompt();
        self.request_bounce(scope, false);
    }

    pub fn active_loop_bounce_scope(&self) -> Option<BounceScope> {
        self.loop_span
            .or(self.selection.bars)
            .map(BounceScope::Loop)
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
        if matches!(record.status, BounceStatus::Ready(_))
            && self.render_play_active
            && !self.bounce_mix_stale
            && self
                .audio_backend
                .bounce
                .as_ref()
                .is_some_and(|active| active.scope == record.scope)
        {
            self.play();
            return;
        }
        self.playback_source_mode = PlaybackSourceMode::Bounce;
        self.dismiss_bounce_prompt();
        self.request_bounce(record.scope, true);
    }

    fn current_bounce_scope(&self) -> BounceScope {
        if self.looping
            && let Some(span) = self.loop_span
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
        let topo = self.topology.clone();
        let mix = self.offline_mix(&topo, None);
        let mix_signature = mix.signature();
        let revision = self.revision;
        let audible_tracks = topo
            .tracks
            .iter()
            .zip(self.track_audibilities())
            .filter(|(track, audible)| *audible && !mix.score_muted.contains(&track.track_id))
            .map(|(track, _)| track.track_id.clone())
            .collect();
        let key = audio_cache::key(&[
            b"bounce",
            self.audio_backend.source.key.as_bytes(),
            mix_signature.as_bytes(),
            format!("{scope:?}").as_bytes(),
            &rate.to_le_bytes(),
        ]);
        let path = self
            .audio_backend
            .bounce_cache_dir
            .as_ref()
            .map(|dir| dir.join(format!("{key}.toml")));
        let job = self.register_bg_job(BgJobKind::Bounce, "Bounce".into());
        self.bounce_history.insert(
            0,
            BounceRecord {
                id: job.stamp.job_id,
                target: job.stamp.target.clone(),
                scope,
                source_generation: job.stamp.source_generation,
                status: BounceStatus::Rendering(0.0),
                duration_secs: 0.0,
                cached_hit: false,
            },
        );
        self.bounce_history.truncate(20);
        let (request, start_frame) = match bounce_request(&topo, scope, rate) {
            Ok(request) => request,
            Err(err) => {
                self.complete_bounce(job.stamp, Err(err.to_string()));
                return;
            }
        };
        if let Some(audio) = path
            .as_deref()
            .and_then(|path| audio_cache::load(path, &key, rate, start_frame).ok())
        {
            self.complete_bounce(
                job.stamp,
                Ok(BounceJobOutput {
                    audio,
                    revision,
                    sample_rate: rate,
                    mix_signature,
                    cached_hit: true,
                    start_playing,
                    audible_tracks,
                }),
            );
            return;
        }
        let ws = self.workspace.clone();
        let daemon = self.services.daemon.clone();
        self.spawn_bg_job(
            job,
            "mz-bounce",
            move |entry| {
                let run = || -> Result<_> {
                    let path = path
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("bounce cache directory unavailable"))?;
                    let output = render_desk_audio(
                        &ws,
                        topo,
                        mix,
                        true,
                        daemon.as_ref(),
                        &request,
                        rate,
                        entry,
                    )?;
                    ensure!(output.start_frame == start_frame);
                    let audio = audio_cache::publish(
                        Some(path),
                        &key,
                        rate,
                        start_frame,
                        output.master,
                        &entry.cancel,
                    )?;
                    Ok(BounceJobOutput {
                        audio,
                        revision,
                        sample_rate: rate,
                        mix_signature,
                        cached_hit: false,
                        start_playing,
                        audible_tracks,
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
        let mix_signature = self.offline_mix(&self.topology, None).signature();
        let Some(record) = self
            .bounce_history
            .iter_mut()
            .find(|record| record.id == stamp.job_id)
        else {
            return;
        };
        match result {
            Ok(output) => {
                if self.revision != output.revision
                    || rate != output.sample_rate
                    || self.playback_source_mode != PlaybackSourceMode::Bounce
                    || self.pending_switch_target.is_some()
                    || mix_signature != output.mix_signature
                {
                    record.status = BounceStatus::Stale;
                    return;
                }
                let Some(path) = output.audio.path else {
                    record.status = BounceStatus::Stale;
                    return;
                };
                let scope = record.scope;
                let playback = BouncePlayback::new(
                    output.audio.start_frame,
                    output.audio.pcm,
                    rate,
                    &self.topology.spine,
                );
                record.duration_secs = playback.duration_secs();
                record.status = BounceStatus::Ready(path);
                record.cached_hit = output.cached_hit;
                self.render_play_active = true;
                self.render_play_revision = Some(self.revision);
                self.bounce_mix_stale = false;
                self.audio_backend.bounce = Some(ActiveBounce {
                    playback,
                    scope,
                    audible_tracks: output.audible_tracks,
                });
                self.push_bounce_playback();
                if output.start_playing {
                    self.play();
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

    pub(in crate::state) fn push_bounce_playback(&self) {
        if self.loading_seq.is_none()
            && let Some(engine) = &self.services.engine
        {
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
        self.render_play_active = false;
        self.render_play_revision = None;
        self.bounce_mix_stale = false;
    }

    pub(in crate::state) fn handle_bounce_transport_edit(&mut self, tick: ScoreTick) {
        let needs_whole =
            self.audio_backend
                .bounce
                .as_ref()
                .is_some_and(|bounce| match bounce.scope {
                    BounceScope::Loop(span) => {
                        !self.looping || self.loop_span != Some(span) || !contains_tick(span, tick)
                    }
                    BounceScope::WholePiece => false,
                });
        let pending_wrong_scope = self.bounce_history.first().is_some_and(|record| {
            matches!(record.status, BounceStatus::Rendering(_))
                && matches!(record.scope, BounceScope::Loop(span)
                    if !self.looping || self.loop_span != Some(span) || !contains_tick(span, tick))
        });
        if needs_whole || pending_wrong_scope {
            self.clear_active_bounce();
            self.request_bounce(self.current_bounce_scope(), false);
        }
    }

    pub(in crate::state) fn mark_bounce_cancelled(&mut self, id: u64) {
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
        if !self.playing || !was_playing || self.render_play_active || self.abx.compare_active {
            self.audio_backend.underruns_since = Some(now);
            return false;
        }
        if self.playback_source_mode != PlaybackSourceMode::Bounce
            && !self.suggest_bounce_prompt
            && engine.has_recent_live_underruns(now, self.audio_backend.underruns_since)
        {
            self.suggest_bounce_prompt = true;
            return true;
        }
        false
    }

    pub(in crate::state) fn toggle_cached_render_play(&mut self) {
        if self.render_play_active {
            self.return_to_live_playback();
        } else if self
            .bg_jobs
            .values()
            .any(|entry| entry.kind == BgJobKind::Bounce)
        {
            self.cancel_bg_job_kind(&BgJobKind::Bounce);
        } else {
            self.playback_source_mode = PlaybackSourceMode::Bounce;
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
