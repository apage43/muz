//! Live audition gesture routing (`muz-kb` & `SketchRoll` -> `EngineCmd::LiveGesture`)
//! on reserved voice slots `128..192`, plus a rolling capture buffer that can commit
//! noodled phrases directly into the active `SketchRoll`.

use crate::engine::{EngineCmd, EngineHandle};
use muz_kb::KeyboardEvent;
use muz_sketch::SketchRoll;
use muz_types::{CANONICAL_PPQ, DefId, GestureKind, NodeId, ScoreTick};
use std::collections::BTreeMap;

/// First voice slot reserved for live auditioning (slots `128..192`).
pub const AUDITION_VOICE_BASE: u16 = 128;
pub const AUDITION_VOICE_COUNT: u16 = 64;
const AUDITION_TONE_MASK: u64 = 0xF000_0000_0000_0000;

/// One captured live performance note waiting to be dropped into `SketchRoll`.
#[derive(Clone, Copy, Debug)]
pub struct CapturedNote {
    pub pitch_midi: u8,
    pub velocity: f32,
    pub start_tick: ScoreTick,
    pub dur_ticks: ScoreTick,
}

#[derive(Clone, Debug, Default)]
pub struct NoodleBuffer {
    held: BTreeMap<u8, (NodeId, u16, u64, ScoreTick, f32)>,
    next_seq: u64,
    pub captured: Vec<CapturedNote>,
}

impl NoodleBuffer {
    pub fn note_on(
        &mut self,
        engine: Option<&EngineHandle>,
        node_id: NodeId,
        pitch: u8,
        velocity_u8: u8,
        at_tick: ScoreTick,
    ) {
        let slot = AUDITION_VOICE_BASE + (pitch as u16 % AUDITION_VOICE_COUNT);
        self.next_seq = self.next_seq.wrapping_add(1);
        let tone_raw = AUDITION_TONE_MASK | ((pitch as u64) << 32) | self.next_seq;
        let vel = (velocity_u8 as f32 / 127.0).clamp(0.05, 1.0);
        self.held.insert(pitch, (node_id, slot, tone_raw, at_tick, vel));
        if let Some(eng) = engine {
            eng.send(EngineCmd::LiveGesture {
                node_id,
                kind: GestureKind::NoteOn {
                    voice_slot: slot,
                    voicing_id: DefId(tone_raw),
                    tone_id: DefId(tone_raw),
                    pitch_midi: pitch as f64,
                    velocity: vel,
                },
            });
        }
    }

    pub fn note_off(
        &mut self,
        engine: Option<&EngineHandle>,
        fallback_node: NodeId,
        pitch: u8,
        at_tick: ScoreTick,
    ) {
        let (node_id, slot, tone_raw, start_tick, vel) =
            if let Some(info) = self.held.remove(&pitch) {
                info
            } else {
                let slot = AUDITION_VOICE_BASE + (pitch as u16 % AUDITION_VOICE_COUNT);
                (fallback_node, slot, AUDITION_TONE_MASK | ((pitch as u64) << 32), at_tick, 0.75)
            };

        if let Some(eng) = engine {
            eng.send(EngineCmd::LiveGesture {
                node_id,
                kind: GestureKind::NoteOff {
                    voice_slot: slot,
                    tone_id: DefId(tone_raw),
                    release_velocity: 0.0,
                },
            });
        }

        let dur = (at_tick.0 - start_tick.0).max(CANONICAL_PPQ / 4);
        self.captured.push(CapturedNote {
            pitch_midi: pitch,
            velocity: vel,
            start_tick,
            dur_ticks: ScoreTick(dur),
        });
        if self.captured.len() > 64 {
            let excess = self.captured.len() - 64;
            self.captured.drain(0..excess);
        }
    }

    pub fn panic(&mut self, engine: Option<&EngineHandle>) {
        self.held.clear();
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
        if let Some((nid, slot, tone_raw, _, _)) = self.held.remove(&p) {
            if let Some(eng) = engine {
                eng.send(EngineCmd::LiveGesture {
                    node_id: nid,
                    kind: GestureKind::NoteOff {
                        voice_slot: slot,
                        tone_id: DefId(tone_raw),
                        release_velocity: 0.0,
                    },
                });
            }
        } else if let Some(eng) = engine {
            let slot = AUDITION_VOICE_BASE + (p as u16 % AUDITION_VOICE_COUNT);
            eng.send(EngineCmd::LiveGesture {
                node_id,
                kind: GestureKind::NoteOff {
                    voice_slot: slot,
                    tone_id: DefId(AUDITION_TONE_MASK | ((p as u64) << 32)),
                    release_velocity: 0.0,
                },
            });
        }
    }

    /// Commit captured live notes into `sketch` aligned inside `sketch.span`, returning count added.
    pub fn capture_into_sketch(&mut self, sketch: &mut SketchRoll) -> usize {
        if self.captured.is_empty() {
            return 0;
        }
        let notes = std::mem::take(&mut self.captured);
        let span_len = (sketch.span.end.0 - sketch.span.start.0).max(CANONICAL_PPQ);
        let first_t = notes.first().map_or(sketch.span.start.0, |n| n.start_tick.0);
        let in_span = notes
            .iter()
            .any(|n| n.start_tick >= sketch.span.start && n.start_tick < sketch.span.end);

        let mut added = 0usize;
        let step = sketch.grid.ticks().0.max(CANONICAL_PPQ / 4);
        for (idx, cn) in notes.iter().enumerate() {
            let at = if in_span {
                ScoreTick(
                    cn.start_tick
                        .0
                        .clamp(sketch.span.start.0, sketch.span.end.0 - step),
                )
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
