//! Live audition gesture routing (`muz-kb` & `SketchRoll` -> `EngineCmd::LiveGesture`)
//! on reserved voice slots `128..192`, plus a rolling capture / replay buffer with
//! real-time visualization, audition replay, selection, trimming, quantization,
//! transposition, and direct promotion into the active `SketchRoll`.

use crate::engine::{EngineCmd, EngineHandle};
use muz_kb::KeyboardEvent;
use muz_sketch::SketchRoll;
use muz_types::{CANONICAL_PPQ, DefId, GestureKind, NodeId, ScoreTick};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;

/// First voice slot reserved for live auditioning (slots `128..192`).
pub const AUDITION_VOICE_BASE: u16 = 128;
pub const AUDITION_VOICE_COUNT: u16 = 64;
const AUDITION_TONE_MASK: u64 = 0xF000_0000_0000_0000;
const MAX_CAPTURED_NOTES: usize = 256;

/// One captured live performance note in the rolling noodle replay buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapturedNote {
    pub id: u64,
    pub pitch_midi: u8,
    pub velocity: f32,
    pub start_tick: ScoreTick,
    pub dur_ticks: ScoreTick,
    pub selected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct HeldNote {
    node_id: NodeId,
    slot: u16,
    tone_raw: u64,
    start_tick: ScoreTick,
    velocity: f32,
}

impl HeldNote {
    fn new(node_id: NodeId, pitch: u8, velocity: u8, start_tick: ScoreTick, seq: u64) -> Self {
        Self {
            node_id,
            slot: AUDITION_VOICE_BASE + u16::from(pitch) % AUDITION_VOICE_COUNT,
            tone_raw: AUDITION_TONE_MASK | (u64::from(pitch) << 32) | (seq & 0xffff_ffff),
            start_tick,
            velocity: (f32::from(velocity) / 127.0).clamp(0.05, 1.0),
        }
    }

    pub(crate) fn midi(node: NodeId, pitch: u8, velocity: u8, at: ScoreTick, seq: u64) -> Self {
        let mut note = Self::new(node, pitch, velocity, at, seq);
        // Distinguish hardware from QWERTY and pointer notes on the same slot.
        note.tone_raw |= 1 << 48;
        note
    }

    pub(crate) fn attack(self, pitch: u8) -> EngineCmd {
        EngineCmd::LiveGesture {
            node_id: self.node_id,
            kind: GestureKind::NoteOn {
                voice_slot: self.slot,
                voicing_id: DefId(self.tone_raw),
                tone_id: DefId(self.tone_raw),
                pitch_midi: f64::from(pitch),
                velocity: self.velocity,
            },
        }
    }

    pub(crate) fn release(self) -> EngineCmd {
        EngineCmd::LiveGesture {
            node_id: self.node_id,
            kind: GestureKind::NoteOff {
                voice_slot: self.slot,
                tone_id: DefId(self.tone_raw),
                release_velocity: 0.0,
            },
        }
    }
}

pub(crate) fn paused_tick(base: ScoreTick, elapsed: std::time::Duration, bpm: f64) -> ScoreTick {
    let ticks = (elapsed.as_secs_f64() * (bpm.clamp(20.0, 360.0) / 60.0) * CANONICAL_PPQ as f64)
        .round() as i64;
    ScoreTick(base.0.saturating_add(ticks))
}

#[derive(Clone, Debug, Default)]
pub struct NoodleBuffer {
    held: BTreeMap<u8, HeldNote>,
    midi_held: BTreeMap<u8, HeldNote>,
    next_seq: u64,
    /// Anchor `(wall_instant, base_tick)` used to preserve rhythmic timing when noodling while paused.
    wall_anchor: Option<(Instant, ScoreTick)>,
    pub captured: Vec<CapturedNote>,
}

impl NoodleBuffer {
    /// Compute the effective capture tick: uses transport `at_tick` while playing,
    /// or wall-clock elapsed time converted at `bpm` when transport is paused so
    /// rhythms and note durations are preserved faithfully even without rolling transport.
    pub fn effective_tick(&mut self, at_tick: ScoreTick, playing: bool, bpm: f64) -> ScoreTick {
        if playing {
            self.wall_anchor = None;
            return at_tick;
        }
        let now = Instant::now();
        let (anchor_time, anchor_tick) = match self.wall_anchor {
            Some((t, base)) if !self.is_empty() => (t, base),
            _ => {
                self.wall_anchor = Some((now, at_tick));
                (now, at_tick)
            }
        };
        paused_tick(anchor_tick, now.saturating_duration_since(anchor_time), bpm)
    }

    pub fn effective_tick_readonly(
        &self,
        at_tick: ScoreTick,
        playing: bool,
        bpm: f64,
    ) -> ScoreTick {
        if playing {
            return at_tick;
        }
        let Some((anchor_time, anchor_tick)) = self.wall_anchor else {
            return at_tick;
        };
        paused_tick(
            anchor_tick,
            Instant::now().saturating_duration_since(anchor_time),
            bpm,
        )
    }

    pub fn note_on(
        &mut self,
        engine: Option<&EngineHandle>,
        node_id: NodeId,
        pitch: u8,
        velocity_u8: u8,
        at_tick: ScoreTick,
    ) {
        self.next_seq = self.next_seq.wrapping_add(1);
        let note = HeldNote::new(node_id, pitch, velocity_u8, at_tick, self.next_seq);
        self.held.insert(pitch, note);
        if let Some(eng) = engine {
            eng.send(note.attack(pitch));
        }
    }

    pub fn note_off(
        &mut self,
        engine: Option<&EngineHandle>,
        fallback_node: NodeId,
        pitch: u8,
        at_tick: ScoreTick,
    ) {
        let note = self.held.remove(&pitch).unwrap_or_else(|| HeldNote {
            velocity: 0.75,
            ..HeldNote::new(fallback_node, pitch, 0, at_tick, 0)
        });
        if let Some(eng) = engine {
            eng.send(note.release());
        }
        self.capture(pitch, note, at_tick);
    }

    // These events have already sounded in the live engine. Monitor the key
    // and capture its original timing without sending a second gesture.
    pub(crate) fn midi_attack(&mut self, pitch: u8, note: HeldNote, playing: bool) {
        self.wall_anchor = (!playing).then(|| (Instant::now(), note.start_tick));
        self.midi_held.insert(pitch, note);
    }

    pub(crate) fn midi_release(&mut self, pitch: u8, tick: ScoreTick, playing: bool) {
        self.wall_anchor = (!playing).then(|| (Instant::now(), tick));
        if let Some(note) = self.midi_held.remove(&pitch) {
            self.capture(pitch, note, tick);
        }
    }

    pub(crate) fn reset_midi(&mut self) {
        self.midi_held.clear();
    }

    fn capture(&mut self, pitch: u8, note: HeldNote, at_tick: ScoreTick) {
        let start_tick = note.start_tick;
        let dur = (at_tick.0 - start_tick.0).max(CANONICAL_PPQ / 8);
        self.next_seq = self.next_seq.wrapping_add(1);
        let id = self.next_seq;
        self.captured.push(CapturedNote {
            id,
            pitch_midi: pitch,
            velocity: note.velocity,
            start_tick,
            dur_ticks: ScoreTick(dur),
            selected: false,
        });
        if self.captured.len() > MAX_CAPTURED_NOTES {
            let excess = self.captured.len() - MAX_CAPTURED_NOTES;
            self.captured.drain(0..excess);
        }
    }

    pub fn panic(&mut self, engine: Option<&EngineHandle>) {
        self.held.clear();
        self.reset_midi();
        if let Some(eng) = engine {
            eng.send(EngineCmd::AllNotesOff);
        }
    }

    /// Translate a `muz-kb` [`KeyboardEvent`] into live audio gestures + rolling capture.
    pub fn handle_kb_event(
        &mut self,
        engine: Option<&EngineHandle>,
        node_id: NodeId,
        ev: KeyboardEvent,
        at_tick: ScoreTick,
    ) {
        match ev {
            KeyboardEvent::NoteOn { pitch, velocity } => {
                self.note_on(engine, node_id, pitch, velocity, at_tick);
            }
            KeyboardEvent::NoteOff { pitch } => {
                self.note_off(engine, node_id, pitch, at_tick);
            }
            KeyboardEvent::SustainPedal { .. } => {}
        }
    }

    /// Audition a quick transient note (used when clicking/dragging notes in `SketchRoll`).
    pub fn audition_preview(
        &mut self,
        engine: Option<&EngineHandle>,
        node_id: NodeId,
        midi: f64,
        velocity: f32,
        at_tick: ScoreTick,
    ) {
        let p = midi.round().clamp(0.0, 127.0) as u8;
        let vel_u8 = (velocity * 127.0).round().clamp(16.0, 127.0) as u8;
        self.note_on(engine, node_id, p, vel_u8, at_tick);
    }

    /// Release any held preview note without recording it into the noodle capture buffer.
    pub fn release_preview(&mut self, engine: Option<&EngineHandle>, node_id: NodeId, midi: f64) {
        let p = midi.round().clamp(0.0, 127.0) as u8;
        let note = self
            .held
            .remove(&p)
            .unwrap_or_else(|| HeldNote::new(node_id, p, 0, ScoreTick::ZERO, 0));
        if let Some(eng) = engine {
            eng.send(note.release());
        }
    }

    // ---- Replay Buffer Visualization & Manipulation ----

    pub fn clear(&mut self) {
        self.captured.clear();
        self.wall_anchor = None;
    }

    pub fn is_empty(&self) -> bool {
        self.captured.is_empty() && self.held.is_empty() && self.midi_held.is_empty()
    }

    pub fn selected_count(&self) -> usize {
        self.captured.iter().filter(|n| n.selected).count()
    }

    pub fn clear_selection(&mut self) {
        for n in &mut self.captured {
            n.selected = false;
        }
    }

    pub fn toggle_select(&mut self, id: u64) {
        if let Some(n) = self.captured.iter_mut().find(|n| n.id == id) {
            n.selected = !n.selected;
        }
    }

    pub fn select_only(&mut self, id: u64) {
        for n in &mut self.captured {
            n.selected = n.id == id;
        }
    }

    pub fn select_in_tick_range(&mut self, t0: ScoreTick, t1: ScoreTick, additive: bool) -> usize {
        let lo = t0.0.min(t1.0);
        let hi = t0.0.max(t1.0).max(lo + 1);
        let mut count = 0;
        for n in &mut self.captured {
            let end = n.start_tick.0 + n.dur_ticks.0;
            let hit = n.start_tick.0 < hi && end > lo;
            n.selected = if additive { n.selected || hit } else { hit };
            if n.selected {
                count += 1;
            }
        }
        count
    }

    pub fn delete_note(&mut self, id: u64) -> bool {
        let before = self.captured.len();
        self.captured.retain(|n| n.id != id);
        if self.captured.is_empty() {
            self.wall_anchor = None;
        }
        self.captured.len() != before
    }

    pub fn delete_selected(&mut self) -> usize {
        let before = self.captured.len();
        self.captured.retain(|n| !n.selected);
        if self.captured.is_empty() {
            self.wall_anchor = None;
        }
        before.saturating_sub(self.captured.len())
    }

    /// Keep ONLY selected notes in the replay buffer, discarding everything outside the selection.
    pub fn trim_to_selected(&mut self) -> usize {
        if self.selected_count() == 0 {
            return 0;
        }
        let before = self.captured.len();
        self.captured.retain(|n| n.selected);
        before.saturating_sub(self.captured.len())
    }

    /// Drop the most recently captured note from the buffer.
    pub fn drop_last(&mut self) -> bool {
        let popped = self.captured.pop().is_some();
        if self.captured.is_empty() {
            self.wall_anchor = None;
        }
        popped
    }

    /// Snap captured notes (selected notes if any, otherwise all notes) to `grid_ticks`.
    pub fn quantize(&mut self, grid_ticks: i64) -> usize {
        let step = grid_ticks.max(CANONICAL_PPQ / 16);
        let any_sel = self.selected_count() > 0;
        let mut touched = 0;
        for n in &mut self.captured {
            if !any_sel || n.selected {
                let snapped = ((n.start_tick.0 + step / 2) / step) * step;
                n.start_tick = ScoreTick(snapped.max(0));
                let dur = (((n.dur_ticks.0 + step / 2) / step) * step).max(step);
                n.dur_ticks = ScoreTick(dur);
                touched += 1;
            }
        }
        touched
    }

    /// Transpose captured notes (selected notes if any, otherwise all notes) by `semitones`.
    pub fn transpose(&mut self, semitones: i16) -> usize {
        if semitones == 0 {
            return 0;
        }
        let any_sel = self.selected_count() > 0;
        let mut touched = 0;
        for n in &mut self.captured {
            if !any_sel || n.selected {
                n.pitch_midi = (n.pitch_midi as i16 + semitones).clamp(0, 127) as u8;
                touched += 1;
            }
        }
        touched
    }

    /// Snapshot of currently held live notes for real-time visualization.
    pub fn held_preview_notes(&self, now_tick: ScoreTick) -> Vec<CapturedNote> {
        self.held
            .iter()
            .chain(&self.midi_held)
            .map(|(&pitch, info)| CapturedNote {
                id: 0,
                pitch_midi: pitch,
                velocity: info.velocity,
                start_tick: info.start_tick,
                dur_ticks: ScoreTick((now_tick.0 - info.start_tick.0).max(CANONICAL_PPQ / 4)),
                selected: false,
            })
            .collect()
    }

    /// Time span `(min_tick, max_tick)` covering all captured + held notes (min 2 beats).
    pub fn visual_time_bounds(&self, now_tick: ScoreTick) -> (ScoreTick, ScoreTick) {
        let mut lo = i64::MAX;
        let mut hi = i64::MIN;
        for n in &self.captured {
            lo = lo.min(n.start_tick.0);
            hi = hi.max(n.start_tick.0 + n.dur_ticks.0);
        }
        for info in self.held.values().chain(self.midi_held.values()) {
            lo = lo.min(info.start_tick.0);
            hi = hi.max(now_tick.0.max(info.start_tick.0 + CANONICAL_PPQ / 4));
        }
        if lo == i64::MAX {
            (ScoreTick::ZERO, ScoreTick(CANONICAL_PPQ * 4))
        } else {
            let min_span = CANONICAL_PPQ * 2;
            let right_pad = CANONICAL_PPQ / 4;
            (
                ScoreTick(lo),
                ScoreTick((hi + right_pad).max(lo + min_span)),
            )
        }
    }

    /// MIDI pitch bounds `(min_midi, max_midi)` padded by ±2 semitones (min 12 semitones).
    pub fn visual_pitch_bounds(&self) -> (u8, u8) {
        let mut lo = u8::MAX;
        let mut hi = 0u8;
        for n in &self.captured {
            lo = lo.min(n.pitch_midi);
            hi = hi.max(n.pitch_midi);
        }
        for &p in self.held.keys().chain(self.midi_held.keys()) {
            lo = lo.min(p);
            hi = hi.max(p);
        }
        if lo == u8::MAX {
            (54, 72)
        } else {
            let mut p0 = lo.saturating_sub(2);
            let mut p1 = (hi + 2).min(127);
            if p1.saturating_sub(p0) < 12 {
                let pad = (12 - p1.saturating_sub(p0)) / 2;
                p0 = p0.saturating_sub(pad);
                p1 = (p1 + pad + 1).min(127);
            }
            (p0, p1)
        }
    }

    /// Build relative `(start_ticks_rel, dur_ticks, pitch_midi, velocity)` payload for
    /// `EngineCmd::PlayNoodleReplay`. Uses selected notes when any are selected, otherwise all.
    pub fn replay_payload(&self) -> Vec<(i64, i64, u8, f32)> {
        let any_sel = self.selected_count() > 0;
        let active: Vec<&CapturedNote> = self
            .captured
            .iter()
            .filter(|n| !any_sel || n.selected)
            .collect();
        let Some(t0) = active.iter().map(|n| n.start_tick.0).min() else {
            return Vec::new();
        };
        active
            .into_iter()
            .map(|n| {
                (
                    (n.start_tick.0 - t0).max(0),
                    n.dur_ticks.0.max(CANONICAL_PPQ / 16),
                    n.pitch_midi,
                    n.velocity,
                )
            })
            .collect()
    }

    /// Commit captured live notes (selected subset if any, otherwise entire buffer) into `sketch`
    /// aligned inside `sketch.span`, returning count added.
    pub fn capture_into_sketch(&mut self, sketch: &mut SketchRoll) -> usize {
        if self.captured.is_empty() {
            return 0;
        }
        let any_sel = self.selected_count() > 0;
        let notes: Vec<CapturedNote> = if any_sel {
            let mut kept = Vec::new();
            let mut taking = Vec::new();
            for n in self.captured.drain(..) {
                if n.selected {
                    taking.push(n);
                } else {
                    kept.push(n);
                }
            }
            self.captured = kept;
            taking
        } else {
            self.wall_anchor = None;
            std::mem::take(&mut self.captured)
        };
        if self.captured.is_empty() {
            self.wall_anchor = None;
        }

        let span_len = (sketch.span.end.0 - sketch.span.start.0).max(CANONICAL_PPQ);
        let first_t = notes
            .iter()
            .map(|n| n.start_tick.0)
            .min()
            .unwrap_or(sketch.span.start.0);
        let in_span = notes
            .iter()
            .any(|n| n.start_tick >= sketch.span.start && n.start_tick < sketch.span.end);

        let mut added = 0usize;
        let step = sketch.grid.ticks().0.max(CANONICAL_PPQ / 4);
        for (idx, cn) in notes.iter().enumerate() {
            let at = if in_span {
                ScoreTick(cn.start_tick.0.clamp(
                    sketch.span.start.0,
                    (sketch.span.end.0 - step).max(sketch.span.start.0),
                ))
            } else {
                let rel = (cn.start_tick.0 - first_t).max(0);
                let placed = if rel == 0 && idx > 0 {
                    (idx as i64 * step) % span_len
                } else {
                    rel % span_len
                };
                ScoreTick(sketch.span.start.0 + placed)
            };
            let max_dur = (sketch.span.end.0 - at.0).max(step);
            let dur = ScoreTick(cn.dur_ticks.0.clamp(step, max_dur));
            if sketch
                .add_note_midi(cn.pitch_midi as f64, at, dur, cn.velocity, true)
                .is_ok()
            {
                added += 1;
            }
        }
        added
    }
}
