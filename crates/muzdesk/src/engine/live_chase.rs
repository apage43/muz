//! Seeking in the live engine without re-striking held notes.
//!
//! The executor's state at a playhead position is whatever playing the score from frame
//! zero leaves there: notes still sounding, reverb tails, envelopes part-way through. A
//! seek renders the score up to the target without output, from one of two starts
//! ([`SeekMode`]):
//!
//! - **Pre-roll** (the default): the kernels are reset [`LIVE_PRE_ROLL_SECS`] before the
//!   target, the notes, controllers and automation in force there are chased, and the
//!   score is rendered from there. Tails, envelopes and dynamics settle within the
//!   pre-roll; free-running oscillator, noise and LFO phases start from their reset, so
//!   the result sounds like playing from the top without being sample-identical to it. A
//!   seek costs the same anywhere in a piece, and nothing is saved while playing.
//! - **Exact**: the nearest in-memory checkpoint at or before the target is restored (or
//!   the kernels reset to frame zero), so the result is sample-identical to playing from
//!   the top. Checkpoints are also taken while playing, every [`LiveChase::interval`]. A
//!   graph with a running kernel that cannot snapshot (a hosted plugin on a strip that
//!   is not frozen) is caught up from frame zero.
//!
//! In both modes the state at a seek target, a pause and a loop start is saved, so
//! returning there (a loop wrap, a resume, the same cue again) restores it instead of
//! rendering, within a memory budget. Pre-roll mode uses a saved state only when it lies
//! within the pre-roll before the target.
//!
//! Live mix moves (faders, pans, mutes, solos) are gestures on top of the score and do
//! not invalidate checkpoints; they apply from the restored point on. Device parameters
//! moved live (desk knobs) are set again whenever the kernels are restored or reset, at
//! the start of the catch-up so their glide is not heard. Live notes, knob gestures and
//! auditions make the running stream inexact, so it takes no checkpoints until the next
//! catch-up.

use super::{ENGINE_BLOCK_FRAMES, is_score_note_gesture};
use muz_graph::{GraphCheckpoint, GraphError, GraphExecutor, LiveMixOverride, SnapshotBuffers};
use muz_perform::GestureSchedule;
use muz_types::{GestureEvent, GestureKind, NodeId, ParamIdx, TransportSlice};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Default checkpoint spacing while playing in exact seek mode.
pub const LIVE_CHECKPOINT_INTERVAL_SECS: u64 = 4;
/// How far before a seek target pre-roll mode starts rendering.
pub const LIVE_PRE_ROLL_SECS: u64 = 4;

/// Where a seek starts rendering from: see the module documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekMode {
    PreRoll,
    Exact,
}
/// Memory the checkpoints of one revision may hold.
pub const LIVE_CHECKPOINT_BUDGET_BYTES: usize = 256 << 20;
/// Assumed speed of a save into prepared buffers before one has been timed.
const WARM_SAVE_BYTES_PER_SEC: f64 = 4e9;
/// Assumed speed of a save that must map fresh memory.
const COLD_SAVE_BYTES_PER_SEC: f64 = 1e9;
/// Margin on a timed save, for the next one's estimate.
const SAVE_ESTIMATE_MARGIN: f64 = 1.5;

/// How much audio the output ring holds while a checkpoint waits to be saved.
#[derive(Clone, Copy, Debug)]
pub(super) struct RingRoom {
    /// Frames queued once the block being rendered is pushed.
    pub queued: usize,
    /// The depth the producer keeps queued anyway (one device callback and some slack).
    pub base: usize,
    pub capacity: usize,
    pub sample_rate: u32,
    /// Saves wait for the ring to cover them. Off only in tests that take every block off
    /// the ring as soon as it is rendered, which no device does.
    pub guarded: bool,
}

/// Where a revision's live executor stands relative to its score.
pub(super) struct LiveChase {
    /// Step frame the next contiguous live block starts on, when the executor holds a
    /// stream (it trails the timeline by the graph latency like all live output).
    position: Option<u64>,
    /// The stream carries score events only, from a start the seek mode accepts: frame
    /// zero, a checkpoint of such a stream, or in pre-roll mode a pre-roll.
    exact: bool,
    mode: SeekMode,
    /// Pre-roll length in frames.
    pre_roll: u64,
    /// A pre-roll starts at this frame: its first block chases the score's state there.
    chase_from: Option<u64>,
    /// Nodes whose state the current pre-roll block has chased.
    chased: Vec<NodeId>,
    checkpoints: BTreeMap<u64, GraphCheckpoint>,
    /// Buffers the next checkpoint writes into: a dropped checkpoint's, or prepared by a
    /// helper thread. They are outside the budget.
    spare: Option<SnapshotBuffers>,
    /// A helper thread preparing `spare`.
    warming: Option<mpsc::Receiver<SnapshotBuffers>>,
    /// Kernel-state bytes one checkpoint takes, as last measured.
    pub(super) state_bytes: usize,
    /// Duration of the last save into prepared buffers.
    last_warm_save: Option<Duration>,
    /// A checkpoint boundary was crossed while playing and the save waits for the output
    /// ring to hold enough audio to cover it.
    wanted: Option<u64>,
    /// Checkpoints given up because the ring could not cover them.
    pub skipped: u64,
    bytes: usize,
    budget: usize,
    /// Spacing in frames of the checkpoints taken while playing; zero in pre-roll mode.
    pub interval: u64,
    /// A kernel cannot snapshot its state; seeks render from frame zero.
    unsupported: bool,
    /// The kernels were restored or reset and the next block has not yet set the live
    /// device parameters again.
    pub params_due: bool,
    /// Frame the last catch-up restarted from: a restored checkpoint, zero, or a pre-roll
    /// start. A catch-up that continues the running stream leaves it.
    pub last_start: Option<u64>,
}

impl LiveChase {
    pub fn new(sample_rate: u32, mode: SeekMode) -> Self {
        let mut chase = Self {
            position: None,
            exact: false,
            mode,
            pre_roll: u64::from(sample_rate) * LIVE_PRE_ROLL_SECS,
            chase_from: None,
            chased: Vec::new(),
            checkpoints: BTreeMap::new(),
            spare: None,
            warming: None,
            state_bytes: 0,
            last_warm_save: None,
            wanted: None,
            skipped: 0,
            bytes: 0,
            budget: LIVE_CHECKPOINT_BUDGET_BYTES,
            interval: 0,
            unsupported: false,
            last_start: None,
            params_due: false,
        };
        chase.interval = chase.interval_for(sample_rate);
        chase
    }

    fn interval_for(&self, sample_rate: u32) -> u64 {
        match self.mode {
            SeekMode::PreRoll => 0,
            SeekMode::Exact => u64::from(sample_rate) * LIVE_CHECKPOINT_INTERVAL_SECS,
        }
    }

    pub fn mode(&self) -> SeekMode {
        self.mode
    }

    /// Switches seek mode. Saved states of the other mode are dropped, and the running
    /// stream takes no checkpoints until the next catch-up.
    pub fn set_mode(&mut self, mode: SeekMode, sample_rate: u32) {
        if mode != self.mode {
            self.mode = mode;
            self.interval = self.interval_for(sample_rate);
            self.invalidate();
        }
    }

    pub fn position(&self) -> Option<u64> {
        self.position
    }

    /// The executor holds the exact score state for `frame`.
    pub fn is_exact_at(&self, frame: u64) -> bool {
        self.exact && self.position == Some(frame)
    }

    pub fn checkpoint_frames(&self) -> impl Iterator<Item = u64> + '_ {
        self.checkpoints.keys().copied()
    }

    /// The executor was reset or rendered something other than the next block.
    pub fn lose_position(&mut self) {
        self.position = None;
        self.exact = false;
        self.chase_from = None;
    }

    /// Live input reached the stream; it keeps playing but is no longer the score's.
    pub fn mark_inexact(&mut self) {
        self.exact = false;
    }

    /// A change that the saved states do not reflect (score mutes, frozen stems).
    pub fn invalidate(&mut self) {
        if let Some((_, last)) = self.checkpoints.pop_last() {
            self.spare.get_or_insert(last.into_buffers());
        }
        self.checkpoints.clear();
        self.wanted = None;
        self.bytes = 0;
        self.exact = false;
    }

    /// A strip was frozen or thawed. Freezing can take the last kernel that cannot
    /// snapshot out of the running graph.
    pub fn frozen_changed(&mut self) {
        self.invalidate();
        self.unsupported = false;
    }

    /// A live block `[start, start + frames)` was rendered.
    pub fn advanced(&mut self, start: u64, frames: usize) {
        if self.position != Some(start) {
            // A new stream started without a catch-up.
            self.exact = false;
        }
        self.position = Some(start + frames as u64);
    }

    /// The block `[start, start + frames)` crossed a checkpoint boundary.
    pub fn due(&self, start: u64, frames: usize) -> bool {
        self.interval > 0 && (start + frames as u64) / self.interval > start / self.interval
    }

    /// While playing, the block `[start, start + frames)` was rendered: a checkpoint
    /// boundary it crossed makes a save wanted, and a helper thread prepares the buffers
    /// for it if none are ready.
    pub fn playing_block(&mut self, exec: &GraphExecutor, start: u64, frames: usize) {
        if self.unsupported || !self.exact {
            self.wanted = None;
            return;
        }
        if self.due(start, frames) {
            self.wanted.get_or_insert(start + frames as u64);
        }
        if let Some(warming) = &self.warming {
            match warming.try_recv() {
                Ok(buffers) => {
                    self.spare = Some(buffers);
                    self.warming = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.warming = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.interval > 0 && self.spare.is_none() && self.warming.is_none() {
            let lens = exec.snapshot_lens();
            self.state_bytes = lens.iter().map(|&(_, len)| len).sum();
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("mz-checkpoint-warm".into())
                .spawn(move || {
                    let _ = tx.send(SnapshotBuffers::prefaulted(&lens));
                });
            if spawned.is_ok() {
                self.warming = Some(rx);
            }
        }
    }

    /// How long the next save is expected to take: a timed save into prepared buffers with
    /// a margin, else an estimate from the state size.
    fn save_estimate(&self) -> Duration {
        let bytes = self.state_bytes as f64;
        let estimate = match (&self.spare, self.last_warm_save) {
            (Some(_), Some(timed)) => timed.as_secs_f64() * SAVE_ESTIMATE_MARGIN,
            (Some(_), None) => bytes / WARM_SAVE_BYTES_PER_SEC,
            (None, _) => bytes / COLD_SAVE_BYTES_PER_SEC,
        };
        Duration::from_secs_f64(estimate)
    }

    /// Frames the output ring should hold beyond its usual depth while a save is wanted,
    /// so the producer can stop for the save without the output running dry.
    pub fn wanted_headroom(&self, sample_rate: u32) -> Option<usize> {
        self.wanted?;
        Some((self.save_estimate().as_secs_f64() * f64::from(sample_rate)).ceil() as usize)
    }

    /// Saves a wanted checkpoint at `frame` once the ring holds enough audio to cover the
    /// save. A save the ring cannot cover even when full, or that has waited half an
    /// interval, is given up: a later seek catches up from an earlier checkpoint instead.
    pub fn checkpoint_when_safe(&mut self, exec: &mut GraphExecutor, frame: u64, room: RingRoom) {
        let (Some(since), Some(headroom)) = (self.wanted, self.wanted_headroom(room.sample_rate))
        else {
            return;
        };
        let waited = frame.saturating_sub(since);
        let decision = if room.guarded {
            save_decision(room, headroom, waited, self.interval / 2)
        } else {
            SaveDecision::Save
        };
        match decision {
            SaveDecision::Save => {
                self.wanted = None;
                self.checkpoint(exec, room.sample_rate, frame);
            }
            SaveDecision::Wait => {}
            SaveDecision::Skip => {
                self.wanted = None;
                self.skipped += 1;
            }
        }
    }

    /// Saves the executor's state when it is the exact score state at `frame`.
    pub fn checkpoint(&mut self, exec: &mut GraphExecutor, sample_rate: u32, frame: u64) {
        if self.unsupported
            || frame == 0
            || !self.is_exact_at(frame)
            || self.checkpoints.contains_key(&frame)
        {
            return;
        }
        let buffers = self.spare.take();
        let warm = buffers.is_some();
        let started = Instant::now();
        let saved = exec.save_checkpoints(sample_rate, buffers.unwrap_or_default());
        if warm {
            self.last_warm_save = Some(started.elapsed());
        }
        match saved {
            Ok(checkpoint) => {
                let len = checkpoint.byte_len();
                self.state_bytes = len;
                if len > self.budget {
                    self.spare = Some(checkpoint.into_buffers());
                    return;
                }
                self.bytes += len;
                self.checkpoints.insert(frame, checkpoint);
                self.thin();
            }
            Err(GraphError::KernelSnapshot(_)) => self.unsupported = true,
            // A failed executor reports itself on its next block.
            Err(_) => {}
        }
    }

    /// Over budget, drop the checkpoint closest to its predecessor, which keeps the
    /// rest evenly spread.
    fn thin(&mut self) {
        while self.bytes > self.budget && self.checkpoints.len() > 1 {
            let frames: Vec<u64> = self.checkpoints.keys().copied().collect();
            let victim = frames
                .windows(2)
                .min_by_key(|pair| pair[1] - pair[0])
                .map(|pair| pair[1])
                .unwrap_or(frames[0]);
            if let Some(dropped) = self.checkpoints.remove(&victim) {
                self.bytes -= dropped.byte_len();
                self.spare.get_or_insert(dropped.into_buffers());
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SaveDecision {
    Save,
    Wait,
    Skip,
}

/// Whether a wanted save of `headroom` frames' duration can run now: the ring must hold
/// its usual depth on top. It waits while the ring fills, up to `patience` frames, and
/// skips a save the ring could not cover even when full.
pub(super) fn save_decision(
    room: RingRoom,
    headroom: usize,
    waited: u64,
    patience: u64,
) -> SaveDecision {
    let need = room.base.saturating_add(headroom);
    if need <= room.queued {
        SaveDecision::Save
    } else if need > room.capacity || waited > patience {
        SaveDecision::Skip
    } else {
        SaveDecision::Wait
    }
}

/// What a catch-up renders with.
pub(super) struct ChaseContext<'a> {
    pub schedule: &'a GestureSchedule,
    pub score_muted: &'a BTreeSet<NodeId>,
    pub mix: &'a BTreeMap<NodeId, LiveMixOverride>,
    pub live_params: &'a BTreeMap<(NodeId, ParamIdx), f32>,
    pub sample_rate: u32,
}

/// Sets `node`'s live device parameters at the start of a block, after the score's own
/// events there.
pub(super) fn live_param_events(
    params: &BTreeMap<(NodeId, ParamIdx), f32>,
    node: NodeId,
    out: &mut Vec<GestureEvent>,
) {
    let at = out.partition_point(|e| e.sample_offset == 0);
    let sets = params
        .range((node, ParamIdx(0))..=(node, ParamIdx(u16::MAX)))
        .map(|(&(_, param), &value)| GestureEvent {
            sample_offset: 0,
            kind: GestureKind::ParamSet { param, value },
        });
    out.splice(at..at, sets);
}

/// The score's events for one node's slice of a live block, without the written notes
/// of score-muted instruments.
pub(super) fn score_events(
    schedule: &GestureSchedule,
    score_muted: &BTreeSet<NodeId>,
    node: NodeId,
    slice: TransportSlice,
    out: &mut Vec<GestureEvent>,
) {
    let from = out.len();
    schedule.events_for_block(node, slice.start_frame, slice.frames, out);
    if score_muted.contains(&node) {
        let mut keep = from;
        for idx in from..out.len() {
            if !is_score_note_gesture(&out[idx].kind) {
                out.swap(keep, idx);
                keep += 1;
            }
        }
        out.truncate(keep);
    }
}

/// The state `node` is in just before `frame` (see
/// [`GestureSchedule::append_initial_state`]), without the notes of score-muted
/// instruments.
fn chased_state(
    schedule: &GestureSchedule,
    score_muted: &BTreeSet<NodeId>,
    node: NodeId,
    frame: u64,
    out: &mut Vec<GestureEvent>,
) {
    let from = out.len();
    schedule.append_initial_state(node, frame, out);
    if score_muted.contains(&node) {
        let mut keep = from;
        for idx in from..out.len() {
            if !is_score_note_gesture(&out[idx].kind) {
                out.swap(keep, idx);
                keep += 1;
            }
        }
        out.truncate(keep);
    }
}

/// Moves the executor toward the score state at `target`, exactly or through a pre-roll as
/// the seek mode says. Returns `Ok(true)` once
/// it stands there, `Ok(false)` when `deadline` passed first (call again to continue).
pub(super) fn catch_up(
    exec: &mut GraphExecutor,
    chase: &mut LiveChase,
    cx: &ChaseContext<'_>,
    target: u64,
    deadline: Option<Instant>,
) -> Result<bool, GraphError> {
    if !chase.is_exact_at(target) {
        // Start from the latest of: the running exact stream, a checkpoint, frame zero or
        // (in pre-roll mode) the pre-roll start. Pre-roll mode ignores anything earlier
        // than its pre-roll.
        let earliest = match chase.mode {
            SeekMode::PreRoll => target.saturating_sub(chase.pre_roll),
            SeekMode::Exact => 0,
        };
        let stream = chase
            .position
            .filter(|&at| chase.exact && (earliest..=target).contains(&at));
        let saved = chase
            .checkpoints
            .range(earliest..=target)
            .next_back()
            .map(|(&frame, _)| frame)
            .filter(|&frame| stream.is_none_or(|at| frame > at));
        if let Some(frame) = saved {
            match exec.restore_checkpoints(cx.sample_rate, &chase.checkpoints[&frame]) {
                Ok(()) => {
                    chase.position = Some(frame);
                    chase.exact = true;
                    chase.last_start = Some(frame);
                    chase.params_due = true;
                }
                Err(error @ (GraphError::KernelPanicked { .. } | GraphError::WorkerLost)) => {
                    return Err(error);
                }
                // Taken from a graph state this executor no longer matches.
                Err(_) => chase.invalidate(),
            }
        }
        if !(chase.exact
            && chase
                .position
                .is_some_and(|at| (earliest..=target).contains(&at)))
        {
            exec.reset_all(cx.sample_rate);
            let from = earliest - earliest % ENGINE_BLOCK_FRAMES as u64;
            chase.position = Some(from);
            chase.exact = true;
            chase.last_start = Some(from);
            chase.params_due = true;
            chase.chase_from = (from > 0).then_some(from);
        }
    }
    let mut silent_l = [0.0_f32; ENGINE_BLOCK_FRAMES];
    let mut silent_r = [0.0_f32; ENGINE_BLOCK_FRAMES];
    while let Some(at) = chase.position.filter(|&at| at < target) {
        let frames = (target - at).min(ENGINE_BLOCK_FRAMES as u64) as usize;
        let params = std::mem::take(&mut chase.params_due).then_some(cx.live_params);
        // A pre-roll's first block restarts the notes held there and restores controllers
        // and automation, once per node (a latent node's events come in more than one
        // slice).
        let chasing = chase.chase_from == Some(at);
        let mut chased = std::mem::take(&mut chase.chased);
        chased.clear();
        let rendered = exec.try_render_block_live(
            &cx.schedule.tempo,
            cx.sample_rate,
            at,
            frames,
            |node, slice, out| {
                if chasing && !chased.contains(&node) {
                    chased.push(node);
                    chased_state(cx.schedule, cx.score_muted, node, slice.start_frame, out);
                }
                score_events(cx.schedule, cx.score_muted, node, slice, out);
                if let Some(params) = params {
                    live_param_events(params, node, out);
                }
            },
            cx.mix,
            &[],
            &mut silent_l[..frames],
            &mut silent_r[..frames],
            &mut [],
            &mut [],
        );
        chase.chased = chased;
        if chasing {
            chase.chase_from = None;
        }
        rendered?;
        chase.advanced(at, frames);
        if chase.due(at, frames) {
            chase.checkpoint(exec, cx.sample_rate, at + frames as u64);
        }
        if chase.position != Some(target) && deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(false);
        }
    }
    // The seek point itself, so returning to it (a loop start, a resume) is instant.
    chase.checkpoint(exec, cx.sample_rate, target);
    Ok(true)
}
