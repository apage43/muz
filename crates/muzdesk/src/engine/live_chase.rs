//! Seeking in the live engine without re-striking held notes.
//!
//! The executor's state at a playhead position is whatever playing the score from frame
//! zero leaves there: notes still sounding, reverb tails, envelopes part-way through. A
//! seek reproduces that state instead of approximating it: it restores the nearest
//! in-memory checkpoint at or before the target (or resets to frame zero) and renders
//! the score from there to the target without output. Checkpoints are taken while a
//! stream carries score events only, spaced [`LiveChase::interval`] apart and at every
//! seek target, within a memory budget. A graph whose kernels cannot snapshot (hosted
//! plugins) is still caught up exactly, always from frame zero.
//!
//! Live mix moves (faders, pans, mutes, solos) are gestures on top of the score and do
//! not invalidate checkpoints; they apply from the restored point on. Device parameters
//! moved live (desk knobs) are set again whenever the kernels are restored or reset, at
//! the start of the catch-up so their glide is not heard. Live notes, knob gestures and
//! auditions make the running stream inexact, so it takes no checkpoints until the next
//! catch-up.

use super::{ENGINE_BLOCK_FRAMES, is_score_note_gesture};
use muz_graph::{GraphCheckpoint, GraphError, GraphExecutor, LiveMixOverride};
use muz_perform::GestureSchedule;
use muz_types::{GestureEvent, GestureKind, NodeId, ParamIdx, TransportSlice};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// Default checkpoint spacing.
pub const LIVE_CHECKPOINT_INTERVAL_SECS: u64 = 4;
/// Memory the checkpoints of one revision may hold.
pub const LIVE_CHECKPOINT_BUDGET_BYTES: usize = 256 << 20;

/// Where a revision's live executor stands relative to its score.
pub(super) struct LiveChase {
    /// Step frame the next contiguous live block starts on, when the executor holds a
    /// stream (it trails the timeline by the graph latency like all live output).
    position: Option<u64>,
    /// The stream carries score events only, from frame zero or from a checkpoint of
    /// such a stream.
    exact: bool,
    checkpoints: BTreeMap<u64, GraphCheckpoint>,
    bytes: usize,
    budget: usize,
    /// Checkpoint spacing in frames.
    pub interval: u64,
    /// A kernel cannot snapshot its state; seeks render from frame zero.
    unsupported: bool,
    /// The kernels were restored or reset and the next block has not yet set the live
    /// device parameters again.
    pub params_due: bool,
    /// Frame the last catch-up restarted from: a restored checkpoint, or zero after a
    /// reset. A catch-up that continues the running stream leaves it.
    pub last_start: Option<u64>,
}

impl LiveChase {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            position: None,
            exact: false,
            checkpoints: BTreeMap::new(),
            bytes: 0,
            budget: LIVE_CHECKPOINT_BUDGET_BYTES,
            interval: u64::from(sample_rate) * LIVE_CHECKPOINT_INTERVAL_SECS,
            unsupported: false,
            last_start: None,
            params_due: false,
        }
    }

    pub fn position(&self) -> Option<u64> {
        self.position
    }

    /// The executor holds the exact score state for `frame`.
    pub fn is_exact_at(&self, frame: u64) -> bool {
        self.exact && self.position == Some(frame)
    }

    #[cfg(test)]
    pub fn checkpoint_frames(&self) -> impl Iterator<Item = u64> + '_ {
        self.checkpoints.keys().copied()
    }

    /// The executor was reset or rendered something other than the next block.
    pub fn lose_position(&mut self) {
        self.position = None;
        self.exact = false;
    }

    /// Live input reached the stream; it keeps playing but is no longer the score's.
    pub fn mark_inexact(&mut self) {
        self.exact = false;
    }

    /// A change that the saved states do not reflect (score mutes, frozen stems).
    pub fn invalidate(&mut self) {
        self.checkpoints.clear();
        self.bytes = 0;
        self.exact = false;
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

    /// Saves the executor's state when it is the exact score state at `frame`.
    pub fn checkpoint(&mut self, exec: &GraphExecutor, sample_rate: u32, frame: u64) {
        if self.unsupported
            || frame == 0
            || !self.is_exact_at(frame)
            || self.checkpoints.contains_key(&frame)
        {
            return;
        }
        match exec.save_checkpoints(sample_rate) {
            Ok(checkpoint) => {
                let len = checkpoint.byte_len();
                if len > self.budget {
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
            }
        }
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

/// Moves the executor toward the exact score state at `target`. Returns `Ok(true)` once
/// it stands there, `Ok(false)` when `deadline` passed first (call again to continue).
pub(super) fn catch_up(
    exec: &mut GraphExecutor,
    chase: &mut LiveChase,
    cx: &ChaseContext<'_>,
    target: u64,
    deadline: Option<Instant>,
) -> Result<bool, GraphError> {
    if !chase.is_exact_at(target) {
        // Start from the latest of: the running exact stream, a checkpoint, frame zero.
        let stream = chase.position.filter(|&at| chase.exact && at <= target);
        let saved = chase
            .checkpoints
            .range(..=target)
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
        if !(chase.exact && chase.position.is_some_and(|at| at <= target)) {
            exec.reset_all(cx.sample_rate);
            chase.position = Some(0);
            chase.exact = true;
            chase.last_start = Some(0);
            chase.params_due = true;
        }
    }
    let mut silent_l = [0.0_f32; ENGINE_BLOCK_FRAMES];
    let mut silent_r = [0.0_f32; ENGINE_BLOCK_FRAMES];
    while let Some(at) = chase.position.filter(|&at| at < target) {
        let frames = (target - at).min(ENGINE_BLOCK_FRAMES as u64) as usize;
        let params = std::mem::take(&mut chase.params_due).then_some(cx.live_params);
        exec.try_render_block_live(
            &cx.schedule.tempo,
            cx.sample_rate,
            at,
            frames,
            |node, slice, out| {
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
        )?;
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
