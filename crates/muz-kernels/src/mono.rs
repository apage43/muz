use muz_types::{DefId, GestureKind, ParamIdx, VoiceMode};

state!(
    pub(crate) struct HeldNote {
        tone: u64,
        voicing: u64,
        pitch: f64,
        velocity: f32,
        slot: u32,
        expression: [f32; 8],
    }
);

state!(
    pub(crate) struct HeldNotes {
        notes: [HeldNote; 32],
        count: u32,
    }
);

/// Glide used when an overlapping note joins legato onto a sounding voice.
pub(crate) fn overlap_glide_frames(rate: u32) -> u32 {
    (rate.saturating_mul(30) / 1000).max(1)
}

pub(crate) fn is_mono(mode: &VoiceMode) -> bool {
    matches!(mode, VoiceMode::Mono | VoiceMode::MonoLegato)
}

impl HeldNotes {
    pub(crate) fn expression(&self) -> Option<[f32; 8]> {
        self.current().map(|n| n.expression)
    }

    pub(crate) fn contains(&self, tone: u64) -> bool {
        self.notes[..self.count as usize]
            .iter()
            .any(|n| n.tone == tone)
    }

    fn current(&self) -> Option<&HeldNote> {
        self.notes[..self.count as usize].last()
    }

    fn remove(&mut self, i: usize) {
        let end = self.count as usize;
        self.notes.copy_within(i + 1..end, i);
        self.count -= 1;
    }

    pub(crate) fn route(&mut self, event: GestureKind, rate: u32) -> Option<GestureKind> {
        use GestureKind::*;
        let overlap_glide = overlap_glide_frames(rate);
        let glide = |n: HeldNote, predecessor_tone_id, frames| NoteGlide {
            voice_slot: 0,
            tone_id: DefId(n.tone),
            predecessor_tone_id,
            voicing_id: DefId(n.voicing),
            target_pitch_midi: n.pitch,
            velocity: n.velocity,
            glide_frames: frames,
        };
        match event {
            NoteOn {
                voice_slot,
                tone_id,
                voicing_id,
                pitch_midi,
                velocity,
            }
            | NoteGlide {
                voice_slot,
                tone_id,
                voicing_id,
                target_pitch_midi: pitch_midi,
                velocity,
                ..
            } => {
                let predecessor = self.current().map(|n| DefId(n.tone));
                let tied = matches!(event, NoteGlide { .. });
                let mut expression = [f32::NAN; 8];
                if let Some(i) = self.notes[..self.count as usize]
                    .iter()
                    .rposition(|n| n.tone == tone_id.0 || tied && n.slot == u32::from(voice_slot))
                {
                    if self.notes[i].tone == tone_id.0 {
                        expression = self.notes[i].expression;
                    }
                    self.remove(i);
                }
                if self.count as usize == self.notes.len() {
                    self.remove(0);
                }
                let note = HeldNote {
                    tone: tone_id.0,
                    voicing: voicing_id.0,
                    pitch: pitch_midi,
                    velocity,
                    slot: voice_slot.into(),
                    expression,
                };
                self.notes[self.count as usize] = note;
                self.count += 1;
                Some(match (predecessor, event) {
                    (Some(predecessor), NoteGlide { glide_frames, .. }) => {
                        glide(note, predecessor, glide_frames)
                    }
                    (Some(predecessor), _) => glide(note, predecessor, overlap_glide),
                    (
                        None,
                        NoteGlide {
                            predecessor_tone_id,
                            glide_frames,
                            ..
                        },
                    ) => glide(note, predecessor_tone_id, glide_frames),
                    (None, _) => NoteOn {
                        voice_slot: 0,
                        tone_id,
                        voicing_id,
                        pitch_midi,
                        velocity,
                    },
                })
            }
            NoteOff {
                tone_id,
                release_velocity,
                ..
            } => {
                let i = self.notes[..self.count as usize]
                    .iter()
                    .position(|n| n.tone == tone_id.0)?;
                let was_current = i + 1 == self.count as usize;
                self.remove(i);
                if !was_current {
                    return None;
                }
                Some(self.current().map_or(
                    NoteOff {
                        voice_slot: 0,
                        tone_id,
                        release_velocity,
                    },
                    |n| glide(*n, tone_id, overlap_glide),
                ))
            }
            VoiceExpression {
                voice_slot,
                param,
                value,
            }
            | VoiceExpressionRamp {
                voice_slot,
                param,
                target: value,
                ..
            } => {
                let i = self.notes[..self.count as usize]
                    .iter()
                    .rposition(|n| n.slot == u32::from(voice_slot))?;
                if let Some(lane) = self.notes[i].expression.get_mut(param.0 as usize) {
                    *lane = value;
                }
                (i + 1 == self.count as usize).then_some(match event {
                    VoiceExpressionRamp {
                        duration_frames, ..
                    } => VoiceExpressionRamp {
                        voice_slot: 0,
                        param,
                        target: value,
                        duration_frames,
                    },
                    _ => VoiceExpression {
                        voice_slot: 0,
                        param,
                        value,
                    },
                })
            }
            ControlChange { cc: 120 | 123, .. } => {
                self.count = 0;
                Some(event)
            }
            _ => Some(event),
        }
    }
}

pub(crate) fn expression_events(values: [f32; 8]) -> impl Iterator<Item = GestureKind> {
    values
        .into_iter()
        .enumerate()
        .filter(|(i, value)| *i < 6 || value.is_finite())
        .map(|(i, value)| GestureKind::VoiceExpression {
            voice_slot: 0,
            param: ParamIdx(i as u16),
            value,
        })
}
