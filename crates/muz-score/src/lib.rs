//! Layer `S` (`muz-score`): spine-first workspace compilation, `FormSpine` resolution,
//! orthogonal `Voicing` × `TieFrom` × `SyllableSpan` score events, and boundary-/ownership-checked
//! `Iso` / `Proj` / `Opaque` `put` lenses.

pub mod compiler;
pub mod lens;
pub mod lyrics;

pub use compiler::{CompiledWorkspace, compile_source_str, compile_target};
pub use lens::{
    LensPutResult, apply_change_to_source, apply_change_to_workspace, put_opaque_override,
    put_param_iso, put_score_proj,
};
pub use lyrics::{align_lyrics_to_events, split_syllable_phones};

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
    use muz_proto::{
        ChangeMutation, ChangeRecord, ParamOverrideOp, ScoreOverrideMode, ScoreOverrideOp,
        SketchCoordinateSpace, SketchNoteAtom,
    };
    use muz_types::{
        CANONICAL_PPQ, ChordSpec, LensKind, LocalTonalScope, Meter, ParamIdx, PitchClass,
        SectionSpine, TempoCurve,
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
                meter_changes: Vec::new(),
            }],
            part_overrides: overrides,
            pickup_ticks: ScoreTick::ZERO,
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

    #[test]
    fn spine_first_isolated_part_compiles_beside_broken_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let spine_path = dir.path().join("spine.mz");
        let bass_path = dir.path().join("bass.mz");
        let broken_path = dir.path().join("broken.mz");

        std::fs::write(
            &spine_path,
            r#"piece iso_demo
meter 4/4
tempo 120bpm
key E minor
form verse:4 chorus:4
harmony verse = | Em7 | Cmaj7 | G | D/F# |
harmony chorus = | Cmaj7 | D6 | Em9 | Bm7 |
"#,
        )
        .unwrap();
        std::fs::write(
            &bass_path,
            r#"part bass in verse : Mono {
  score {
    | e2:h g2:h | c2:w | g2:h b2:h | f#2:w |
  }
}
track bass_trk = bass -> synth.studio(cutoff = 900Hz) -> master @ -3.0dB
"#,
        )
        .unwrap();
        // Deliberately broken sibling with both legacy v1 error and bad syntax!
        std::fs::write(&broken_path, "let bad = phrase(\"broken\") {{{ !!!\n").unwrap();

        // Isolated single-part compile MUST succeed and NEVER read `broken.mz`!
        let ws = compile_target(&bass_path).expect("isolated bass.mz should compile cleanly");
        assert_eq!(ws.loaded_files.len(), 2);
        assert!(ws.loaded_files.iter().all(|p| p != &broken_path));
        assert_eq!(ws.topology.piece_name, "iso_demo");
        assert_eq!(ws.topology.spine.sections.len(), 2);
        assert!(ws.parts.contains_key("bass"));
        assert_eq!(ws.parts["bass"].events.len(), 6);

        // Standalone spine check also succeeds cleanly
        let spine_ws = compile_target(&spine_path).expect("spine.mz should compile cleanly");
        assert_eq!(spine_ws.loaded_files.len(), 1);
    }

    #[test]
    fn canonical_piece_lowers_voicings_ties_syllables_drums_and_topology() {
        let src = r#"piece centrifuge

meter 4/4, bridge#1: 7/8
tempo 124bpm, outro#1: ramp(124bpm -> 98bpm)
key E minor
form intro:4 verse:8 chorus:8 verse:8 chorus:8 bridge:4 chorus:8 outro:4

harmony verse = | Em7 | Cmaj7 | G | D/F# | * 2
harmony chorus = | Cmaj7 | D6 | Em9 | Bm7 | * 2

patch glass_lead(cutoff: Freq = 1.8kHz, drive: Ratio = 25%) : Instrument {
  node lfo = osc.sine(5.2Hz)
  node osc1 = osc.saw(note.freq * detune(+4c))
  node osc2 = osc.saw(note.freq * detune(-4c))
  node flt = filter.svf_lp((osc1 + osc2) * 0.5, cutoff + lfo * 180Hz, q = 0.8)
  out stereo(tanh(flt * (1 + drive * 3)) * env.adsr(8ms, 180ms, 65%, 240ms))
}

part kit in verse#1 : Drums {
  drums {
    | kick: x . . . x . . . | snare: . . x . . . x . | hat: x x x x x x x x | * 2
  }
}

part gtr_rhythm in chorus : Poly {
  score {
    | [^1 ^3 ^5 ^7]:e. [:x]:s r:e [^1 ^3 ^5]:q | * 8
  }
  with strum(down 4ms), gate(78%)
}

part lead_vox in chorus#1 : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | r:q e5:q( g5:q f#5:e e5:e) | d5:h. r:q |
  }
  lyrics "hold lied ~ ~ ~ | home"
  with vibrato(rate = 5.4Hz, depth = 32c, delay = 220ms)
}

override chorus#2 / gtr_rhythm [bars 7..9] {
  score {
    | [e4~>f#4 g4~>a4 b4~>c#5]:h@glide(38ms) [f#4 a4 c#5]:h | [g4 b4 d5]:w |
  }
}

track gtr = gtr_rhythm -> sampler.clean_strat(voice_mode = PolyLegato)
  -> [hp(85Hz), amp.crunch(gain = 42%)] -> band_bus @ -4.5dB
track vocal = lead_vox -> vocal.synth()
  -> [hp(110Hz), comp(thresh = -18dB, ratio = 3.5)] -> master @ -2.0dB
track drums_trk = kit -> synth.drums() -> band_bus @ -1.5dB
bus band_bus = [comp(thresh = -14dB, ratio = 2.0, sidechain = vocal @ -6dB)] -> master @ -1.0dB

automate gtr.amp.gain in chorus#2 [bars 1..9]: 42% -> 68% smooth

gate vocal: prosody(max_phrase = 5.5s), range(G3..F5)
gate master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
"#;
        let ws = compile_source_str("centrifuge.mz", src).expect("canonical piece compiles");
        assert_eq!(ws.topology.piece_name, "centrifuge");
        assert_eq!(ws.topology.spine.sections.len(), 8);
        assert_eq!(ws.topology.tracks.len(), 3);
        assert!(ws.topology.edges.iter().any(|e| e.is_sidechain));
        assert_eq!(ws.topology.automations.len(), 1);
        assert_eq!(ws.topology.gates.len(), 2);

        // Verify drums lowered to Voicings
        assert!(!ws.parts["kit"].events.is_empty());

        // Verify vocal melisma SyllableSpan (`hold`, `lied ~ ~ ~` covering 3 notes, `home`)
        let vox = &ws.parts["lead_vox"];
        assert_eq!(vox.syllables.len(), 3);
        assert_eq!(vox.syllables[0].nucleus_vowel, "AO");
        assert_eq!(vox.syllables[1].onset_consonants, vec!["L"]);
        assert_eq!(vox.syllables[1].coda_consonants, vec!["D"]);
        assert!(vox.syllables[1].span.end.0 > vox.syllables[1].span.start.0 + CANONICAL_PPQ);

        // Verify chord-to-chord glide override produced explicit `TieFrom` edges
        let gtr = &ws.parts["gtr_rhythm"];
        let has_glide_tie = gtr.events.iter().any(|ev| match ev {
            ScoreEvent::Voicing { tones, .. } => tones
                .iter()
                .any(|t| t.tie_from.is_some_and(|tf| (tf.glide.0 - 0.038).abs() < 1e-6)),
        });
        assert!(has_glide_tie, "expected 38ms chord-to-chord TieFrom glide in chorus#2 override");
    }

    #[test]
    fn put_lenses_iso_proj_opaque_and_change_record_application() {
        let src = r#"// Keep this header comment intact!
piece lens_demo
meter 4/4
tempo 120bpm
form verse:4

part lead in verse#1 : Poly {
  score {
    | e4:q g4:q b4:h |
  }
}

track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> [amp.crunch(gain = 42%)] -> master @ -3.0dB
"#;
        let mut ws = compile_source_str("lens_demo.mz", src).unwrap();

        // 1. Iso CST splice preserves comments and rejects SharedBus conflict
        let param_op = ParamOverrideOp {
            node_path: "lead_trk.amp".into(),
            param: ParamIdx(0),
            param_id: "gain".into(),
            from_value: 0.42,
            to_value: 0.65,
        };
        let shared = ControlOwner::SharedBus {
            bus_id: "band_bus".into(),
            fed_by_parts: vec!["lead".into(), "bass".into()],
        };
        assert!(matches!(
            put_param_iso(src, &param_op, &shared, Some("lead")),
            Err(LensError::SharedOwnerConflict { .. })
        ));
        let iso = put_param_iso(
            src,
            &param_op,
            &ControlOwner::ExclusiveTrack {
                part_id: "lead".into(),
            },
            Some("lead"),
        )
        .unwrap();
        assert_eq!(iso.grade, LensKind::Iso);
        assert!(iso.updated_source.contains("// Keep this header comment intact!"));
        assert!(iso.updated_source.contains("gain = 65%"));

        // 2. Proj lens guarded by BoundaryPolicy + inserts scoped override
        let score_op = ScoreOverrideOp {
            part_id: "lead".into(),
            occurrence: OccurrencePath(vec!["verse#1".into()]),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(CANONICAL_PPQ * 4),
            },
            space: SketchCoordinateSpace::Chromatic,
            mode: ScoreOverrideMode::QuantizedScore,
            boundary_policy: BoundaryPolicy::ForbidCrossingSustains,
            notes: vec![SketchNoteAtom {
                at: ScoreTick(0),
                dur: ScoreTick(CANONICAL_PPQ * 2),
                coordinate: 67,
                accidental_semitones: 0,
                octave: 4,
                velocity: 0.8,
                origin_hash: None,
            }],
            asset_rel_path: None,
        };
        assert_eq!(
            put_score_proj(src, &score_op, &ws.topology.spine, 1),
            Err(LensError::CrossingSustainAmbiguity { count: 1 })
        );
        let proj = put_score_proj(src, &score_op, &ws.topology.spine, 0).unwrap();
        assert_eq!(proj.grade, LensKind::Proj);
        assert!(proj.updated_source.contains("override verse#1 / lead [bars 1..2]"));

        // 3. Opaque lens pins SemanticHash & sets needs_generalize
        let hash = SemanticHash(0x1234_5678_9abc_def0);
        assert_eq!(
            put_opaque_override(src, &score_op, &ws.topology.spine, hash, SemanticHash(99), 0),
            Err(LensError::OpaqueTargetRequiresScopedOverride)
        );
        let opaque = put_opaque_override(src, &score_op, &ws.topology.spine, hash, hash, 0).unwrap();
        assert_eq!(opaque.grade, LensKind::Opaque);
        assert!(opaque.needs_generalize);
        assert_eq!(opaque.expected_semantic_hash, Some(hash));

        // 4. Unified `ChangeRecord` applied directly to `CompiledWorkspace`
        let change = ChangeRecord {
            ulid: "01J00000000000000000000001".into(),
            base_revision: 1,
            base_tree_digest: "sha256:demo".into(),
            summary: "raise crunch gain and override bar 1".into(),
            mutations: vec![
                ChangeMutation::Param(param_op),
                ChangeMutation::Score(score_op),
            ],
        };
        let results = apply_change_to_workspace(&mut ws, &change).unwrap();
        assert_eq!(results.len(), 2);
        let updated_src = &ws.sources[&ws.target_path];
        assert!(updated_src.contains("gain = 65%"));
        assert!(updated_src.contains("override verse#1 / lead [bars 1..2]"));
    }
}
