//! Layer `S` (`muz-score`): `FormSpine` resolution, orthogonal `Voicing` ×
//! `TieFrom` × `SyllableSpan` score events, and boundary-/ownership-checked
//! `put` lenses.

use muz_types::{
    BoundaryPolicy, ControlOwner, DefId, FormSpine, LensError, OccurrencePath, ScoreTick, Seconds,
    SemanticHash, StrumDirection, TickSpan, TieFrom,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PitchSpec {
    Midi(f64),
    ChordDegree { degree: i8, octave: i8 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToneAtom {
    pub id: DefId,
    pub pitch: PitchSpec,
    pub velocity: f32,
    pub tie_from: Option<TieFrom>,
}

/// Independent prosodic span: decouples onset/nucleus/coda consonant placement
/// from musical slurs and rearticulated attacks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyllableSpan {
    pub span: TickSpan,
    pub onset_consonants: Vec<String>,
    pub nucleus_vowel: String,
    pub coda_consonants: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScoreEvent {
    Voicing {
        voicing_id: DefId,
        at: ScoreTick,
        dur: ScoreTick,
        tones: Vec<ToneAtom>,
        strum: Option<(StrumDirection, Seconds)>,
        gate: f32,
    },
}

impl ScoreEvent {
    pub fn semantic_hash(&self) -> SemanticHash {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
        };
        match self {
            Self::Voicing {
                voicing_id,
                at,
                dur,
                tones,
                strum,
                gate,
            } => {
                mix(&voicing_id.0.to_le_bytes());
                mix(&at.0.to_le_bytes());
                mix(&dur.0.to_le_bytes());
                for t in tones {
                    mix(&t.id.0.to_le_bytes());
                    match t.pitch {
                        PitchSpec::Midi(m) => {
                            mix(&[1]);
                            mix(&m.to_bits().to_le_bytes());
                        }
                        PitchSpec::ChordDegree { degree, octave } => {
                            mix(&[2, degree as u8, octave as u8]);
                        }
                    }
                    mix(&t.velocity.to_bits().to_le_bytes());
                    if let Some(tie) = t.tie_from {
                        mix(&[3]);
                        mix(&tie.prev_tone.0.to_le_bytes());
                        mix(&tie.glide.0.to_bits().to_le_bytes());
                    }
                }
                if let Some((dir, s)) = strum {
                    mix(&[match dir {
                        StrumDirection::Down => 1,
                        StrumDirection::Up => 2,
                    }]);
                    mix(&s.0.to_bits().to_le_bytes());
                }
                mix(&gate.to_bits().to_le_bytes());
            }
        }
        SemanticHash(h)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartScore {
    pub part_id: String,
    pub events: Vec<ScoreEvent>,
    pub syllables: Vec<SyllableSpan>,
}

pub fn resolve_pitch(
    spec: &PitchSpec,
    part_id: &str,
    tick: ScoreTick,
    spine: &FormSpine,
) -> Result<f64, &'static str> {
    match *spec {
        PitchSpec::Midi(p) => Ok(p),
        PitchSpec::ChordDegree { degree, octave } => {
            let chord = spine
                .chord_at(part_id, tick)
                .ok_or("no active chord at tick")?;
            let pcs = chord.pitch_classes();
            if pcs.is_empty() {
                return Err("active chord has no intervals");
            }
            let idx = (degree as isize).rem_euclid(pcs.len() as isize) as usize;
            let oct_shift = (degree as isize).div_euclid(pcs.len() as isize) as i32;
            Ok(((octave as i32 + 1 + oct_shift) * 12 + pcs[idx] as i32) as f64)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScopedCell {
    pub occurrence: OccurrencePath,
    pub part_id: String,
    pub span: TickSpan,
    pub generator_expr: String,
    pub incoming_sustaining_tones: usize,
    pub scoped_override: Option<Vec<ScoreEvent>>,
}

pub fn put_cell_override(
    cell: &ScopedCell,
    events: Option<Vec<ScoreEvent>>,
    policy: BoundaryPolicy,
) -> Result<ScopedCell, LensError> {
    if events.is_some()
        && cell.incoming_sustaining_tones > 0
        && policy == BoundaryPolicy::ForbidCrossingSustains
    {
        return Err(LensError::CrossingSustainAmbiguity {
            count: cell.incoming_sustaining_tones,
        });
    }
    let mut next = cell.clone();
    next.scoped_override = events;
    Ok(next)
}

pub fn check_control_edit_scope(
    owner: &ControlOwner,
    requested_part: &str,
) -> Result<(), LensError> {
    match owner {
        ControlOwner::ExclusiveTrack { part_id } if part_id == requested_part => Ok(()),
        ControlOwner::ExclusiveTrack { part_id } => Err(LensError::SharedOwnerConflict {
            bus_id: part_id.clone(),
            affected_parts: vec![part_id.clone()],
        }),
        ControlOwner::SharedBus {
            bus_id,
            fed_by_parts,
        } => Err(LensError::SharedOwnerConflict {
            bus_id: bus_id.clone(),
            affected_parts: fed_by_parts.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{
        CANONICAL_PPQ, ChordSpec, LocalTonalScope, Meter, PitchClass, SectionSpine, TempoCurve,
    };
    use std::collections::BTreeMap;

    #[test]
    fn polymetric_and_polychordal_spine_plus_lens_laws() {
        let bar44 = Meter { beats: 4, unit: 4 }.bar_ticks();
        let mut overrides = BTreeMap::new();
        overrides.insert(
            ("chorus".into(), "ostinato".into()),
            LocalTonalScope {
                local_meter: Some(Meter { beats: 5, unit: 8 }),
                local_harmony: vec![(
                    ScoreTick(0),
                    ChordSpec {
                        symbol: "Bm7".into(),
                        root: PitchClass::B,
                        intervals_semitones: vec![0, 3, 7, 10],
                        bass: PitchClass::B,
                    },
                )],
            },
        );
        let spine = FormSpine {
            key: None,
            sections: vec![SectionSpine {
                id: "chorus".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(bar44.0 * 4),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.0),
                harmony: vec![(
                    ScoreTick(0),
                    ChordSpec {
                        symbol: "Em7".into(),
                        root: PitchClass::E,
                        intervals_semitones: vec![0, 3, 7, 10],
                        bass: PitchClass::E,
                    },
                )],
            }],
            part_overrides: overrides,
        };

        assert_eq!(
            resolve_pitch(
                &PitchSpec::ChordDegree {
                    degree: 0,
                    octave: 4
                },
                "guitar",
                ScoreTick(0),
                &spine
            )
            .unwrap(),
            64.0
        );
        assert_eq!(
            resolve_pitch(
                &PitchSpec::ChordDegree {
                    degree: 0,
                    octave: 4
                },
                "ostinato",
                ScoreTick(0),
                &spine
            )
            .unwrap(),
            71.0
        );

        let cell = ScopedCell {
            occurrence: OccurrencePath(vec!["chorus".into()]),
            part_id: "lead".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(CANONICAL_PPQ * 4),
            },
            generator_expr: "motif".into(),
            incoming_sustaining_tones: 2,
            scoped_override: None,
        };
        assert_eq!(
            put_cell_override(&cell, Some(vec![]), BoundaryPolicy::ForbidCrossingSustains),
            Err(LensError::CrossingSustainAmbiguity { count: 2 })
        );
        let updated = put_cell_override(
            &cell,
            Some(vec![]),
            BoundaryPolicy::ClipIncomingSustainsAtStart,
        )
        .unwrap();
        let restored =
            put_cell_override(&updated, None, BoundaryPolicy::ForbidCrossingSustains).unwrap();
        assert_eq!(restored, cell);
    }
}
