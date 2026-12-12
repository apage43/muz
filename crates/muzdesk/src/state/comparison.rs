//! Pair preparation, blind trials and request preference voting.
use super::*;

fn generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialKey {
    pub(super) request: Option<String>,
    ids: [String; 2],
    generation: u64,
}

impl TrialKey {
    pub(super) fn staged() -> Self {
        Self {
            request: None,
            ids: ["Current source".into(), "Pending edits".into()],
            generation: generation(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TrialPhase {
    Idle,
    Loading(TrialKey),
    Ready(TrialKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListeningMode {
    Preference,
    Discrimination,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AbxSide {
    A,
    B,
    X,
}

impl AbxSide {
    pub const fn label(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::X => "X",
        }
    }
}

/// Source of the hidden X assignment. Its state is never displayed, logged or serialised.
#[derive(Clone)]
struct TrialRng(u64);

impl std::fmt::Debug for TrialRng {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrialRng(..)")
    }
}

impl TrialRng {
    /// Seed from process entropy (the standard library's per-process random hasher keys),
    /// the wall clock and a per-process counter, so no two sessions share a sequence.
    fn from_entropy() -> Self {
        use std::hash::{BuildHasher, Hasher};
        static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        hasher.write_u64(DRAWS.fetch_add(1, Ordering::Relaxed));
        Self(hasher.finish())
    }

    /// SplitMix64 step; the top bit decides one trial.
    fn next_bool(&mut self) -> bool {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) >> 63 == 1
    }
}

/// Blind A/B/X listening comparator state (honest LUFS & missing-file handling).
#[derive(Clone)]
pub struct AbxState {
    pub active: AbxSide,
    /// Which clip X plays in the current trial. Redrawn by [`AbxState::begin_trial`];
    /// shown (by [`AbxState::status_text`] and `Debug`) only while `revealed`.
    pub(crate) hidden_x_is_b: bool,
    pub revealed: bool,
    pub compare_active: bool,
    pub(super) phase: TrialPhase,
    pub mode: ListeningMode,
    pub guess: Option<AbxSide>,
    heard: u64,
    pub label_a: String,
    pub label_b: String,
    /// `None` until actually measured via BS.1770 (never faked as `-14.0`).
    pub lufs_a: Option<f32>,
    pub lufs_b: Option<f32>,
    pub disabled_reason: Option<String>,

    trial_rng: TrialRng,
}

impl Default for AbxState {
    fn default() -> Self {
        Self::with_rng(TrialRng::from_entropy())
    }
}

impl std::fmt::Debug for AbxState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let x_is_b: &dyn std::fmt::Debug = if self.revealed {
            &self.hidden_x_is_b
        } else {
            &"(hidden)"
        };
        f.debug_struct("AbxState")
            .field("active", &self.active)
            .field("hidden_x_is_b", x_is_b)
            .field("revealed", &self.revealed)
            .field("compare_active", &self.compare_active)
            .field("phase", &self.phase)
            .field("mode", &self.mode)
            .field("label_a", &self.label_a)
            .field("label_b", &self.label_b)
            .field("lufs_a", &self.lufs_a)
            .field("lufs_b", &self.lufs_b)
            .field("disabled_reason", &self.disabled_reason)
            .field("trial_rng", &self.trial_rng)
            .finish()
    }
}

impl AbxState {
    /// Comparator whose trial sequence is fixed by `seed` (headless scenes and tests).
    pub fn with_trial_seed(seed: u64) -> Self {
        Self::with_rng(TrialRng(seed))
    }

    fn with_rng(mut trial_rng: TrialRng) -> Self {
        Self {
            active: AbxSide::A,
            hidden_x_is_b: trial_rng.next_bool(),
            revealed: false,
            compare_active: false,
            phase: TrialPhase::Idle,
            mode: ListeningMode::Preference,
            guess: None,
            heard: 0,
            label_a: "Candidate A".into(),
            label_b: "Candidate B".into(),
            lufs_a: None,
            lufs_b: None,
            disabled_reason: None,

            trial_rng,
        }
    }

    /// Restart the trial sequence from `seed` (headless scenes need a repeatable picture).
    pub fn reseed_trials(&mut self, seed: u64) {
        self.trial_rng = TrialRng(seed);
        self.begin_trial();
    }

    /// Start a new blind trial: redraw which clip X plays and hide it again.
    /// Returns the new assignment so the caller can hand it to the engine.
    pub fn begin_trial(&mut self) -> bool {
        self.hidden_x_is_b = self.trial_rng.next_bool();
        self.revealed = false;
        self.guess = None;
        self.heard = 0;
        self.hidden_x_is_b
    }

    pub(crate) fn effective_is_b(&self) -> bool {
        match self.active {
            AbxSide::A => false,
            AbxSide::B => true,
            AbxSide::X => self.hidden_x_is_b,
        }
    }

    /// Loudness of the clip being heard. `None` while listening to an unrevealed X, whose
    /// loudness would give its identity away.
    pub fn active_lufs(&self) -> Option<f32> {
        if self.active == AbxSide::X && !self.revealed {
            return None;
        }
        if self.effective_is_b() {
            self.lufs_b
        } else {
            self.lufs_a
        }
    }

    pub fn is_level_matched(&self) -> bool {
        self.clips_loaded() && self.lufs_a.is_some() && self.lufs_b.is_some()
    }

    pub fn clips_loaded(&self) -> bool {
        matches!(self.phase, TrialPhase::Ready(_))
    }
    pub fn rendering(&self) -> bool {
        matches!(self.phase, TrialPhase::Loading(_))
    }
    pub(super) fn key(&self) -> Option<&TrialKey> {
        match &self.phase {
            TrialPhase::Ready(k) | TrialPhase::Loading(k) => Some(k),
            TrialPhase::Idle => None,
        }
    }
    pub(super) fn staged(&self) -> bool {
        self.key().is_some_and(|k| k.request.is_none())
    }
    pub(crate) fn pair_summary(&self) -> Option<String> {
        let key = self.key()?;
        let state = if self.rendering() {
            "Loading"
        } else if self.compare_active {
            "Active"
        } else {
            "Ready"
        };
        let owner = key
            .request
            .as_deref()
            .map(|id| format!("Request {id}"))
            .unwrap_or_else(|| "Source vs edits".into());
        Some(format!(
            "{owner} · {state} pair {} · A {} · B {}",
            key.generation, key.ids[0], key.ids[1]
        ))
    }

    pub(crate) fn request_id(&self) -> Option<&str> {
        self.key()?.request.as_deref()
    }

    pub fn heard_x(&self) -> bool {
        self.heard & AbxSide::X.playback_mask() != 0
    }
    pub(crate) fn scene_pair(&mut self) {
        let key = TrialKey::staged();
        [self.label_a, self.label_b] = key.ids.clone();
        self.phase = TrialPhase::Ready(key);
        self.mode = ListeningMode::Discrimination;
    }

    pub fn status_text(&self) -> String {
        if self.revealed {
            let x_was = if self.hidden_x_is_b { "B" } else { "A" };
            format!("X = {x_was}")
        } else {
            match self.active {
                AbxSide::A => self.label_a.clone(),
                AbxSide::B => self.label_b.clone(),
                AbxSide::X => "Blind X".into(),
            }
        }
    }
}
impl DeskState {
    pub fn select_request_candidate(&mut self, req_idx: usize, candidate_id: &str) {
        let Some(req) = self.requests.get(req_idx) else {
            return;
        };
        if !req.candidates.iter().any(|c| c.id == candidate_id)
            || self.answer_for_request(&req.ulid).is_some()
        {
            return;
        }
        let id = req.ulid.clone();
        self.focus_request(req_idx);
        self.review.pending_request_choice = Some((id, candidate_id.to_owned()));
        self.review.confirm_unauditioned_req = None;
    }

    pub fn send_pending_request_answer(&mut self, req_idx: usize) {
        let Some((idx, cand_id)) = self.review.pending_request_choice.clone() else {
            self.set_status("Choose a candidate before sending your answer");
            return;
        };

        let Some(req) = self.requests.get(req_idx) else {
            return;
        };
        if idx != req.ulid
            || !req.candidates.iter().any(|c| c.id == cand_id)
            || self.answer_for_request(&idx).is_some()
        {
            return;
        }
        let choice = (idx, cand_id.clone());
        // Guard unauditioned answer with a two-press confirmation when audio files exist
        let has_audio = req.candidates.iter().any(|c| c.audio_path.is_some());
        if has_audio
            && !self.review.heard_candidates.contains(&choice)
            && self.review.confirm_unauditioned_req.as_ref() != Some(&choice)
        {
            self.review.confirm_unauditioned_req = Some(choice);
            self.set_status("Not auditioned yet — press Send answer again to confirm");
            return;
        }
        self.submit_request_answer(req_idx, &cand_id);
        self.review.pending_request_choice = None;
        self.review.confirm_unauditioned_req = None;
    }

    pub fn submit_request_answer(&mut self, req_idx: usize, candidate_id: &str) {
        let Some(req) = self.requests.get(req_idx).cloned() else {
            return;
        };
        let comment = {
            let trimmed = self.review.answer_comment.text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        };
        let ulid = generate_ulid();
        let answer = AnswerRecord {
            ulid,
            request_ulid: req.ulid,
            chosen_candidate_id: Some(candidate_id.to_owned()),
            comment,
        };
        // The store write runs on the desk worker; the comment is cleared when it is saved.
        self.send_desk_command(
            DeskCommand::WriteAnswer {
                answer: Box::new(answer),
            },
            Some("Sending answer…"),
        );
    }

    pub fn focus_request(&mut self, idx: usize) {
        if self.review.expanded_request_idx != idx {
            self.discard_trial();
            self.review.expanded_request_idx = idx;
            self.review.confirm_unauditioned_req = None;
        }
    }

    pub(super) fn discard_trial(&mut self) {
        self.cancel_bg_job_kind(&BgJobKind::Abx);
        if self.abx.compare_active
            && let Some(eng) = &self.services.engine
        {
            eng.send(EngineCmd::SetAbxCompareActive(false));
        }
        self.abx = AbxState::with_rng(self.abx.trial_rng.clone());
    }

    pub fn load_abx_for_request(&mut self, idx: usize) {
        let ids = self
            .requests
            .get(idx)
            .and_then(|r| {
                Some([
                    r.candidates.first()?.id.clone(),
                    r.candidates.get(1)?.id.clone(),
                ])
            })
            .unwrap_or_default();
        self.load_request_pair(idx, ids);
    }

    fn pair_files(&self, idx: usize, ids: &[String; 2]) -> Result<[(String, PathBuf); 2], String> {
        let req = self
            .requests
            .get(idx)
            .ok_or("No listening request selected")?;
        if ids[0] == ids[1] {
            return Err("Choose two distinct candidates".into());
        }
        let resolve = |id: &str| {
            let mut matching = req.candidates.iter().filter(|c| c.id == id);
            let cand = matching
                .next()
                .ok_or_else(|| format!("Unknown candidate {id}"))?;
            if matching.next().is_some() {
                return Err(format!("Duplicate candidate {id}"));
            }
            let rel = cand
                .audio_path
                .as_deref()
                .ok_or_else(|| format!("Candidate {id} has no audio file attached"))?;
            let full = self
                .document
                .project_root
                .as_deref()
                .unwrap_or(Path::new("."))
                .join(rel);
            if !full.is_file() {
                return Err(format!("Audio file missing for candidate {id}"));
            }
            let label = if req.blind {
                id.to_owned()
            } else {
                format!("{id} · {}", cand.label)
            };
            Ok((label, full))
        };
        Ok([resolve(&ids[0])?, resolve(&ids[1])?])
    }

    pub(crate) fn trial_owner(&self) -> String {
        match self.abx.request_id() {
            Some(id) => self
                .requests
                .iter()
                .position(|r| r.ulid == id)
                .map(|idx| format!("Request #{} · {id}", idx + 1))
                .unwrap_or_else(|| format!("Request {id}")),
            None => "Current source vs pending edits".into(),
        }
    }

    pub fn load_request_pair(&mut self, idx: usize, ids: [String; 2]) {
        self.discard_trial();
        if self.requests.get(idx).is_some() {
            self.review.expanded_request_idx = idx;
            self.review.confirm_unauditioned_req = None;
        }
        let files = match self.pair_files(idx, &ids) {
            Ok(files) => files,
            Err(reason) => {
                let reason = format!(
                    "Request #{} · {reason}. Check the candidate files before retrying.",
                    idx.saturating_add(1)
                );
                self.abx.disabled_reason = Some(reason.clone());
                self.set_error(reason);
                return;
            }
        };
        let key = TrialKey {
            request: Some(self.requests[idx].ulid.clone()),
            ids,
            generation: generation(),
        };
        let job = self.register_bg_job(BgJobKind::Abx, "Loading candidate audio".into());
        self.abx.phase = TrialPhase::Loading(key.clone());
        self.set_status("Loading candidate audio…");
        self.spawn_bg_job(
            job,
            "mz-abx-load",
            move |entry| {
                let load = |(label, path): (String, PathBuf)| {
                    if entry.cancel.load(Ordering::Relaxed) {
                        return Err("Comparison cancelled".to_string());
                    }
                    BounceClip::load_file(&label, &path)
                        .map_err(|err| format!("Failed to load {label} ({err})"))
                };
                let [a, b] = files;
                let a = load(a)?;
                entry.progress_pct.store(50, Ordering::Relaxed);
                MatchedPair::new([a, load(b)?])
            },
            move |job, result| BgCompletion::AbxReady {
                job,
                key,
                offset_secs: 0.0,
                result,
            },
        );
    }

    /// Render an explicit Live-vs-Pending-Edits A/B comparison in the background,
    /// compiling the FULL piece (NEVER `sources[0]`, NEVER substituting A as B on failure!).
    pub fn prepare_live_vs_staged_abx(&mut self) {
        self.discard_trial();
        if self.edits.changes.is_empty() {
            let reason = "No pending edits to compare against current source".to_owned();
            self.abx.disabled_reason = Some(reason.clone());
            self.set_status(reason);
            return;
        }
        let span = self
            .selection
            .bars
            .or(self.transport.loop_span)
            .or_else(|| self.active_section().map(|s| s.span))
            .unwrap_or(self.sketch.span);
        let offset_secs = self.document.topology.spine.ticks_to_seconds(span.start).0;
        let ws_a = self.document.workspace.clone();
        let changes: Vec<ChangeRecord> = self
            .edits
            .changes
            .iter()
            .map(|c| c.record.clone())
            .collect();
        let project_root = self.document.project_root.clone();
        let sr = self.telemetry.sample_rate.max(DEFAULT_SAMPLE_RATE);
        let daemon = self.services.daemon.clone();
        let job = self.register_bg_job(BgJobKind::Abx, "Rendering A/B comparison".into());
        let key = TrialKey::staged();
        self.abx.phase = TrialPhase::Loading(key.clone());
        self.abx.disabled_reason = None;
        self.set_status("Rendering A/B comparison in background…");
        self.spawn_bg_job(
            job,
            "mz-abx-render",
            move |entry| {
                let request = span_clip_request(&ensure_renderable_topology(&ws_a).spine, span, sr);
                let clip_a = match daemon_render(
                    daemon.as_ref(),
                    &ws_a,
                    &request,
                    sr,
                    &entry.cancel,
                    &entry.progress_pct,
                ) {
                    Some(rendered) => rendered.map(|output| {
                        let (l, r) = output.master;
                        BounceClip::from_planar("Current source", &l, &r, sr)
                    }),
                    None => render_workspace_span_monitored(
                        "Current source",
                        &ws_a,
                        span,
                        sr,
                        &entry.cancel,
                        &entry.progress_pct,
                    ),
                }
                .map_err(|e| format!("Failed rendering A: {e}"))?;
                if entry.cancel.load(Ordering::Relaxed) {
                    return Err("render cancelled".into());
                }
                let eval = evaluate_changes(&ws_a, &changes, project_root.as_deref())
                    .map_err(|e| format!("Failed compiling staged B: {e}"))?;
                if let Some((ulid, why)) = eval.failures.first() {
                    return Err(format!("Failed applying edit {ulid} for B: {why}"));
                }
                let staged_start = eval.workspace.topology.spine.ticks_to_seconds(span.start).0;
                if (staged_start - offset_secs).abs() > 1.0 / sr as f64 {
                    return Err("Cannot align comparisons with different start times".into());
                }
                let clip_b = render_workspace_span_monitored(
                    "Pending edits",
                    &eval.workspace,
                    span,
                    sr,
                    &entry.cancel,
                    &entry.progress_pct,
                )
                .map_err(|e| format!("Failed rendering B: {e}"))?;
                MatchedPair::new([clip_a, clip_b])
            },
            move |job, result| BgCompletion::AbxReady {
                job,
                key,
                offset_secs,
                result,
            },
        );
    }

    pub(super) fn install_abx_clips(
        &mut self,
        key: TrialKey,
        clips: MatchedPair,
        offset_secs: f64,
    ) {
        let [a, b] = clips.clips();
        self.abx.label_a = a.label.clone();
        self.abx.label_b = b.label.clone();
        self.abx.lufs_a = a.integrated_lufs.map(|v| v as f32);
        self.abx.lufs_b = b.integrated_lufs.map(|v| v as f32);
        self.return_to_live_playback();
        self.abx.compare_active = true;
        let generation = key.generation;
        self.abx.phase = TrialPhase::Ready(key);
        let hidden_x_is_b = self.abx.begin_trial();
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::LoadAbxClips {
                clips,
                generation,
                offset_secs,
                enabled: true,
                hidden_x_is_b: hidden_x_is_b.into(),
            });
        }
        self.set_status("Pair ready · level matched");
    }

    pub(super) fn observe_playback(&mut self, tag: u64) -> bool {
        let TrialPhase::Ready(key) = &self.abx.phase else {
            return false;
        };
        let mask = tag & 7;
        if tag >> 3 != key.generation || self.abx.heard & mask == mask {
            return false;
        }
        self.abx.heard |= mask;
        if let Some(req) = &key.request {
            for (side, id) in [AbxSide::A, AbxSide::B].into_iter().zip(&key.ids) {
                if mask & side.playback_mask() != 0 {
                    self.review
                        .heard_candidates
                        .insert((req.clone(), id.clone()));
                }
            }
        }
        true
    }

    pub fn switch_abx(&mut self, side: AbxSide) {
        if self.abx.clips_loaded() && !self.abx.compare_active {
            self.toggle_abx_compare();
        }
        self.abx.active = side;
        if side == AbxSide::X {
            self.abx.mode = ListeningMode::Discrimination;
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SwitchAbx(side));
        }
        let lufs = self
            .abx
            .active_lufs()
            .map(|v| format!(" ({v:.1} LUFS)"))
            .unwrap_or_default();
        self.set_status(format!("Selected {}{lufs}", side.label()));
    }

    pub fn toggle_abx_compare(&mut self) {
        if self.abx.rendering() {
            self.discard_trial();
            return;
        }
        if !self.abx.clips_loaded() {
            if !self.requests.is_empty() {
                self.load_abx_for_request(
                    self.review
                        .expanded_request_idx
                        .min(self.requests.len() - 1),
                );
            } else {
                self.prepare_live_vs_staged_abx();
            }
            return;
        }
        self.abx.compare_active = !self.abx.compare_active;
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetAbxCompareActive(self.abx.compare_active));
        }
        self.set_status(if self.abx.compare_active {
            format!("Selected render {}", self.abx.active.label())
        } else {
            "Returned to live playback".into()
        });
    }

    pub fn stop_abx_compare(&mut self) {
        if self.abx.rendering() {
            self.discard_trial();
            return;
        }
        self.abx.compare_active = false;
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetAbxCompareActive(false));
        }
        self.set_status("Returned to live playback");
    }

    pub fn guess_x(&mut self, side: AbxSide) {
        if !self.abx.heard_x() || self.abx.revealed || side == AbxSide::X {
            return;
        }
        self.abx.guess = Some(side);
        self.abx.revealed = true;
    }

    /// Reveal which clip X was; hiding it again starts the next trial with a fresh draw.
    pub fn toggle_abx_reveal(&mut self) {
        if !self.abx.revealed {
            self.abx.revealed = true;
            return;
        }
        let hidden_x_is_b = self.abx.begin_trial();
        let next = generation();
        if let TrialPhase::Ready(key) = &mut self.abx.phase {
            key.generation = next;
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetAbxHiddenX(hidden_x_is_b.into(), next));
        }
    }
}

#[cfg(test)]
mod tests;
