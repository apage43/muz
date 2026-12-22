//! Layer `S` (`muz-score`): spine-first workspace compilation, `FormSpine` resolution,
//! orthogonal `Voicing` × `TieFrom` × `SyllableSpan` score events, and boundary-/ownership-checked
//! `Iso` / `Proj` / `Opaque` `put` lenses.

pub mod audio_inspect;
pub mod binding;
pub mod check_rules;
pub mod compiler;
pub mod eval;
pub mod eval_probe;
pub mod lens;
mod library;
pub mod lyrics;
pub mod memo;
mod part_lanes;
pub mod perf_meta;
pub mod perform_fn;
pub mod pronunciation;
pub mod score_lower;
mod topology;

pub use binding::{BindIssue, PartRole};
pub use compiler::{
    CompiledPart, CompiledParts, CompiledWorkspace, DeclarationKind, LoadReport, LoadedSource,
    PartOrigin, SourceDeclaration, SourceFiles, SourceRole, SourceSnapshot, compile_source_str,
    compile_target, resolve_source_import, target_source_files,
};
pub use lens::{
    LensEditError, LensPutResult, OverrideWindow, apply_change_to_source,
    apply_change_to_workspace, apply_change_to_workspace_checked, apply_mutation_checked,
    bus_owner, incoming_sustaining_tones, outgoing_sustaining_tones, override_window,
    put_opaque_override, put_param_checked, put_param_iso, put_score_checked, put_score_proj,
    recompile_with_sources, render_score_bars, render_score_override, verify_param_written,
};
pub use lyrics::{align_lyrics_to_events, split_syllable_phones};
pub use memo::{CompileCosts, CompileSession, RecompileReport, RecomputedBody, RecomputedPatch};
pub use perf_meta::{
    ArgUnit, CheckAssertionResult, ExpressCurve, LaneShape, LaneUnit, ModifierError, ModifierScope,
    NoteSource, PartLane, PartPerformanceData, PerformModifier, ScoreGesture, SwingAnchor,
    TonePerformanceMeta, VocalControl, VocalNoteMeta, articulation_effect, expression_lane_slot,
    readable_number,
};
pub use score_lower::DegreeVoicing;

use muz_types::{
    ControlOwner, DefId, DeviceInstanceSpec, FormSpine, KitVoiceSource, LensError, ScoreTick,
    SemanticHash, TickSpan, TieFrom,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Resolve a relative file path against a project `root_dir` if it exists there,
/// leaving absolute paths and pack-vault paths (e.g. `pack-name/...`) untouched
/// for downstream sample vault resolution.
pub fn resolve_relative_asset(root_dir: &Path, raw: &str) -> String {
    let p = Path::new(raw);
    // A blank path would join to `root_dir` itself; keep it blank so the
    // kernel reports a missing asset or zone path instead of loading a directory.
    if p.is_relative() && !raw.trim().is_empty() {
        let candidate = root_dir.join(p);
        if candidate.exists() {
            // Absolute, so a relative root (a piece named relative to the
            // working directory) is not later read as a pack-vault path.
            let candidate = std::path::absolute(&candidate).unwrap_or(candidate);
            return candidate.to_string_lossy().into_owned();
        }
    }
    raw.to_owned()
}

/// Resolve all project-relative asset paths inside a `DeviceInstanceSpec`
/// (`asset_path`, external plugin bundle/state paths, `sampler.zones`, `synth.kit`
/// sample voices, and nested `fx.rack` branch devices recursively) against `root_dir`.
pub fn resolve_device_paths(dev: &DeviceInstanceSpec, root_dir: &Path) -> DeviceInstanceSpec {
    let mut cloned = dev.clone();
    if let Some(asset) = &cloned.asset_path {
        cloned.asset_path = Some(resolve_relative_asset(root_dir, asset));
    }
    if let Some(bundle) = &cloned.plugin_bundle_id
        && (bundle.contains('/') || bundle.ends_with(".clap") || bundle.ends_with(".vst3"))
    {
        cloned.plugin_bundle_id = Some(resolve_relative_asset(root_dir, bundle));
    }
    if let Some(extra) = cloned.extra.as_mut() {
        if let Some(state_path) = &extra.plugin_state_path {
            extra.plugin_state_path = Some(resolve_relative_asset(root_dir, state_path));
        }
        for zone in &mut extra.zones {
            zone.path = resolve_relative_asset(root_dir, &zone.path);
        }
        if let Some(kit) = extra.kit.as_mut() {
            for voice in &mut kit.voices {
                if let KitVoiceSource::Sample(zone) = &mut voice.source {
                    zone.path = resolve_relative_asset(root_dir, &zone.path);
                }
            }
        }
        if let Some(rack) = extra.rack.as_mut() {
            for branch in &mut rack.branches {
                for sub_dev in &mut branch.devices {
                    *sub_dev = resolve_device_paths(sub_dev, root_dir);
                }
            }
        }
    }
    cloned
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PitchSpec {
    Midi(f64),
    /// Zero-based index into the active chord's members (a sketch coordinate).
    ChordDegree {
        degree: i8,
        octave: i8,
    },
    /// A written `^n` degree note: `degree` is the `n` as written, resolved
    /// against the chord active where the note is placed (see
    /// [`score_lower::degree_midi`]). Compiled score events never hold it.
    Degree {
        degree: i8,
        accidental: i8,
        octave: i8,
        /// Semitones added to the resolved pitch: a `.transpose` applied to
        /// the pattern before it was placed.
        #[serde(default)]
        shift_st: f64,
        /// Optional octave-window or closest-voicing folding applied at placement time.
        #[serde(default)]
        voicing: Option<DegreeVoicing>,
    },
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
    /// The notes that sing the syllable, grace notes leading into it included.
    pub span: TickSpan,
    #[serde(default)]
    pub text: String,
    /// Onset of the note that takes `text` when grace notes lead into the
    /// syllable: they sing its first phones but never take its text. `None`
    /// when the note at `span.start` takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_at: Option<ScoreTick>,
    pub onset_consonants: Vec<String>,
    pub nucleus_vowel: String,
    /// Consonants closing this syllable.
    pub coda_consonants: Vec<String>,
    /// Further syllables of the same word sung within this span, when a word
    /// of several syllables has one note (`rhythm`: `R IH1`, then `DH AH0 M`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub following: Vec<SyllablePhones>,
}

impl SyllableSpan {
    /// Every phone after the nucleus, in order: the coda, then each following
    /// syllable's onset, nucleus and coda.
    pub fn release_phones(&self) -> Vec<String> {
        let mut out = self.coda_consonants.clone();
        for s in &self.following {
            out.extend(s.onset_consonants.iter().cloned());
            out.push(s.nucleus_vowel.clone());
            out.extend(s.coda_consonants.iter().cloned());
        }
        out
    }
}

/// The phones of one syllable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyllablePhones {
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
                        PitchSpec::Degree {
                            degree,
                            accidental,
                            octave,
                            shift_st,
                            voicing,
                        } => {
                            mix(&[4, degree as u8, accidental as u8, octave as u8]);
                            mix(&shift_st.to_bits().to_le_bytes());
                            match voicing {
                                None => mix(&[0]),
                                Some(DegreeVoicing::Window { low, high }) => {
                                    mix(&[1]);
                                    mix(&low.to_bits().to_le_bytes());
                                    mix(&high.to_bits().to_le_bytes());
                                }
                                Some(DegreeVoicing::Closest { center, low, high }) => {
                                    mix(&[2]);
                                    mix(&center.to_bits().to_le_bytes());
                                    mix(&low.unwrap_or(f64::NAN).to_bits().to_le_bytes());
                                    mix(&high.unwrap_or(f64::NAN).to_bits().to_le_bytes());
                                }
                            }
                        }
                    }
                    mix(&t.velocity.to_bits().to_le_bytes());
                    if let Some(tie) = t.tie_from {
                        mix(&[3]);
                        mix(&tie.prev_tone.0.to_le_bytes());
                        mix(&tie.glide.0.to_bits().to_le_bytes());
                    }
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
        PitchSpec::Degree {
            degree,
            accidental,
            octave,
            shift_st,
            voicing,
        } => {
            let chord = spine
                .chord_at(part_id, tick)
                .ok_or("no active chord at tick")?;
            let raw =
                score_lower::degree_midi(chord, spine.key_at(tick), degree, accidental, octave)
                    + shift_st;
            Ok(match voicing {
                Some(DegreeVoicing::Window { low, high }) => {
                    score_lower::fold_to_window(raw, low, high)
                }
                Some(DegreeVoicing::Closest { center, low, high }) => {
                    score_lower::fold_closest(raw, center, low, high)
                }
                None => raw,
            })
        }
    }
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
    use muz_types::DiagCode;
    use muz_types::{
        BoundaryPolicy, CANONICAL_PPQ, ChordSpec, LensKind, LocalTonalScope, Meter, OccurrencePath,
        ParamIdx, PitchClass, SectionSpine, TempoCurve,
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
                    Some(ChordSpec {
                        symbol: "Bm7".into(),
                        root: PitchClass::B,
                        intervals_semitones: vec![0, 3, 7, 10],
                        bass: PitchClass::B,
                    }),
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
                    Some(ChordSpec {
                        symbol: "Em7".into(),
                        root: PitchClass::E,
                        intervals_semitones: vec![0, 3, 7, 10],
                        bass: PitchClass::E,
                    }),
                )],
                meter_changes: Vec::new(),
            }],
            part_overrides: overrides,
            section_keys: BTreeMap::new(),
            pickup_ticks: ScoreTick::ZERO,
            tail_s: None,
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
        assert_eq!(ws.source.loaded_files.len(), 2);
        assert!(ws.source.loaded_files.iter().all(|p| p != &broken_path));
        assert_eq!(ws.topology.piece_name, "iso_demo");
        assert_eq!(ws.topology.spine.sections.len(), 2);
        assert!(ws.parts.contains_key("bass"));
        assert_eq!(ws.parts["bass"].score.events.len(), 6);

        // Standalone spine check also succeeds cleanly
        let spine_ws = compile_target(&spine_path).expect("spine.mz should compile cleanly");
        assert_eq!(spine_ws.source.loaded_files.len(), 1);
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
    | [^1 ^3 ^5 ^7]:e. [:x]:s r:e [^1 ^3 ^5]:q r:q. | * 8
  }
  with strum(down 4ms), gate(78%)
}

part lead_vox in chorus#1 : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | r:q e5:q( g5:q f#5:e e5:e) | d5:h. r:q |
  }
  lyrics "hold lied ~ ~ | home"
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

check vocal: prosody(max_phrase = 5.5s), range(G3..G5)
check master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
"#;
        let ws = compile_source_str("centrifuge.mz", src).expect("canonical piece compiles");
        assert_eq!(ws.topology.piece_name, "centrifuge");
        assert_eq!(ws.topology.spine.sections.len(), 8);
        assert_eq!(ws.topology.tracks.len(), 3);
        assert!(ws.topology.edges.iter().any(|e| e.is_sidechain));
        assert_eq!(ws.topology.automations.len(), 1);
        assert_eq!(ws.topology.gates.len(), 2);

        // Verify drums lowered to Voicings
        assert!(!ws.parts["kit"].score.events.is_empty());

        // Verify vocal melisma SyllableSpan (`hold`, `lied ~ ~` covering 3 notes, `home`)
        let vox = &ws.parts["lead_vox"].score;
        assert_eq!(vox.syllables.len(), 3);
        assert_eq!(vox.syllables[0].nucleus_vowel, "OW1");
        assert_eq!(vox.syllables[1].onset_consonants, vec!["L"]);
        assert_eq!(vox.syllables[1].coda_consonants, vec!["D"]);
        assert!(vox.syllables[1].span.end.0 > vox.syllables[1].span.start.0 + CANONICAL_PPQ);

        // Verify chord-to-chord glide override produced explicit `TieFrom` edges
        let gtr = &ws.parts["gtr_rhythm"].score;
        let has_glide_tie = gtr.events.iter().any(|ev| match ev {
            ScoreEvent::Voicing { tones, .. } => tones.iter().any(|t| {
                t.tie_from
                    .is_some_and(|tf| (tf.glide.0 - 0.038).abs() < 1e-6)
            }),
        });
        assert!(
            has_glide_tie,
            "expected 38ms chord-to-chord TieFrom glide in chorus#2 override"
        );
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
            scope: None,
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
        assert!(
            iso.updated_source
                .contains("// Keep this header comment intact!")
        );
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
        assert!(
            proj.updated_source
                .contains("override verse#1 / lead [bars 1..2]")
        );

        // 3. Opaque lens pins SemanticHash & sets needs_generalize
        let hash = SemanticHash(0x1234_5678_9abc_def0);
        assert_eq!(
            put_opaque_override(
                src,
                &score_op,
                &ws.topology.spine,
                hash,
                SemanticHash(99),
                0
            ),
            Err(LensError::OpaqueTargetRequiresScopedOverride)
        );
        let opaque =
            put_opaque_override(src, &score_op, &ws.topology.spine, hash, hash, 0).unwrap();
        assert_eq!(opaque.grade, LensKind::Opaque);
        assert!(opaque.needs_generalize);
        assert_eq!(opaque.expected_semantic_hash, Some(hash));

        // 4. Unified `ChangeRecord` applied directly to `CompiledWorkspace`
        let change = ChangeRecord {
            ulid: "01J00000000000000000000001".into(),
            base_revision: 1,
            base_tree_digest: "sha256:demo".into(),
            summary: "raise crunch gain and override bar 1".into(),
            target_file: None,
            acknowledged_shared_buses: Vec::new(),
            mutations: vec![
                ChangeMutation::Param(param_op),
                ChangeMutation::Score(score_op),
            ],
        };
        let results = apply_change_to_workspace(&mut ws, &change).unwrap();
        assert_eq!(results.len(), 2);
        let updated_src = &ws.source.files[&ws.source.target_path];
        assert!(updated_src.contains("gain = 65%"));
        assert!(updated_src.contains("override verse#1 / lead [bars 1..2]"));
    }

    #[test]
    fn qualified_imports_pure_eval_patterns_devices_curves_and_checks() {
        let dir = tempfile::tempdir().unwrap();
        let lib_a = dir.path().join("lib_a.mz");
        let lib_b = dir.path().join("lib_b.mz");
        let wav_path = dir.path().join("loop.wav");
        let piece_path = dir.path().join("piece.mz");

        // Write a tiny valid 48kHz mono 16-bit PCM WAV (0.5s with two loud impulses at 0.05s and 0.25s)
        {
            let sr: u32 = 48_000;
            let n: usize = 24_000;
            let mut pcm = vec![0i16; n];
            pcm[2400..2800].fill(24000);
            pcm[12000..12400].fill(24000);
            let data_len = (n * 2) as u32;
            let mut wav = Vec::with_capacity(44 + data_len as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_len).to_le_bytes());
            wav.extend_from_slice(b"WAVE");
            wav.extend_from_slice(b"fmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
            wav.extend_from_slice(&1u16.to_le_bytes()); // mono
            wav.extend_from_slice(&sr.to_le_bytes());
            wav.extend_from_slice(&(sr * 2).to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_len.to_le_bytes());
            for s in pcm {
                wav.extend_from_slice(&s.to_le_bytes());
            }
            std::fs::write(&wav_path, wav).unwrap();
        }

        std::fs::write(
            &lib_a,
            r#"
let scale = 2
fn make_chain(cut = 120Hz) = [hp(cut), fx("fx.limiter", { ceiling_db: -1dB, release_ms: 80ms })]
fn arp(pitches, step = 1/2beats) {
  let ns = map(pitches, fn(p) => note(p, step, velocity = 0.85))
  seq(ns)
}
patch sub_kick() : Instrument {
  node o = osc.sine(note.freq)
  out stereo(o * env.adsr(2ms, 80ms, 0%, 40ms))
}
"#,
        )
        .unwrap();

        std::fs::write(
            &lib_b,
            r#"
let scale = 10
fn make_rack() = rack(
  [
    { devices: [hp(90Hz), fx.comp(upward = true, upward_threshold_db = -30dB)], gain_db: -1dB, pan: -0.2 },
    [fx.gain(gain_db = 0dB, invert = true), fx.allpass(frequency_hz = 600Hz, stages = 4)]
  ],
  mods = [
    { source: "lfo_sine", target: "0.0.cutoff_hz", base: 900, rate_hz: 0.5, depth: 300 }
  ],
  mix = 0.8
)
"#,
        )
        .unwrap();

        let wav_str = wav_path.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &piece_path,
            format!(
                r#"piece parity_full
use "./lib_a.mz" as a
use "./lib_b.mz" as b

pickup 1beats
meter 4/4, verse#1 [bar 3]: 7/8
tempo curve([[0beats, 120bpm], [8beats, 132bpm]], "linear")
key E minor
form verse:4

let chord_sym = "Em7"
harmony verse = | #{{chord_sym}} | Cmaj7 | G | D/F# |

let info = audio_info("{wav_str}")
let onsets = audio_onsets("{wav_str}", 0.3, 0.05)
let total = fold(filter(map(range(1, 6), |x| x * a.scale), |v| v > 4), 0, |acc, v| acc + v)
let merged = merge({{ k1: 1 }}, {{ k2: b.scale }})

let body_ir = plate_body_ir({{ low_modes: [[120, 0.01, 1.0, 0.0]], taps: 512, seed: 7 }})
let base_motif = a.arp([E2, G2, B2, D3]).gate(0.8).express({{ brightness: [[0, 0.2], [1, 0.9]], pressure: 0.6 }}).tag("bassline")
let prog_drums = drums({{ kick: "x...x...", snare: "..x...x." }}, span = 4beats)

part bass : Mono = seq([base_motif, base_motif.transpose(2)]).map_notes(fn(n) => {{ ...n, velocity: clamp(n.velocity, 0.5, 0.95) }}).with(humanize(timing = 5ms, velocity = 0.04, seed = 42), swing(0.58))
part lead in verse#1 : Poly {{
  score {{
    | #{{a.arp([E4, G4])}} b4:h@palm_mute@ks(24)@cc(64, 1.0)@bend(-2st) |
  }}
  with vibrato(rate = 5.5Hz, depth = 25c, delay = 150ms), pedal(gap = 30ms)
}}
part kit_part : Drums = prog_drums

let my_kit = kit({{ kick: a.sub_kick, snare: {{ path: "{wav_str}", note: 38, choke_group: 1 }} }})
let my_zones = sampler.zones([{{ path: "{wav_str}", root: 60.15, keys: [48, 72], offset_seconds: 0.02, warp: "beats" }}])
let my_sfz = sampler.sfz("piano.sfz", {{ defines: {{ sample_dir: "../Samples" }}, max_voices: 256 }})
let my_plug = plugin("chowtape", {{ state: "tape.state", offline: true, params: {{ p95852938: 0.45 }} }})

track bass_trk = bass -> my_zones -> a.make_chain(80Hz) -> b.make_rack() -> master @ -2dB, pan = -0.1, sends = {{ aux_rev: -9dB }}
bus aux_rev = -> master
track lead_trk = lead -> my_sfz -> [convolution(body_ir, mix = 40%, gain_db = -1dB), my_plug] -> master @ -3dB
track drum_trk = kit_part -> my_kit -> master @ -1dB

automate bass_trk.hp.cutoff_hz = curve([[0beats, 60Hz], [8beats, 240Hz]], "smooth")

check bass: monophonic(1/32beats), range(E2..F#3)
check a.scale == 2 && b.scale == 10 && merged.k2 == 10
check total == 24
check info.sample_rate == 48000 && len(onsets) >= 2
check span(bass) == 4beats
check no_notes_in(bass, 8beats, 12beats)
check disjoint(base_motif, base_motif.shift(4beats))
"#
            ),
        )
        .unwrap();

        let ws = compile_target(&piece_path).expect("full parity piece should compile cleanly");
        assert_eq!(ws.topology.spine.pickup_ticks, ScoreTick(CANONICAL_PPQ));
        // The pickup bar has its own section before the form's first.
        assert_eq!(ws.topology.spine.sections[0].id, "pickup#1");
        let verse = &ws.topology.spine.sections[1];
        assert_eq!(verse.span.start, ScoreTick(CANONICAL_PPQ));
        assert!(matches!(
            verse.tempo,
            TempoCurve::PiecewisePoints(ref pts) if pts.len() == 2
        ));
        assert_eq!(verse.meter_changes.len(), 1);
        assert_eq!(verse.meter_changes[0].1, Meter { beats: 7, unit: 8 });
        // Check harmony interpolation produced Em7
        assert_eq!(verse.harmony[0].1.as_ref().unwrap().symbol, "Em7");
        // Check track pan, sends, flattened chain + rack
        let bass_trk = ws
            .topology
            .tracks
            .iter()
            .find(|t| t.track_id == "bass_trk")
            .unwrap();
        assert!((bass_trk.pan - (-0.1)).abs() < 1e-5);
        assert_eq!(bass_trk.extra_sends.len(), 1);
        assert_eq!(bass_trk.extra_sends[0].bus_id, "aux_rev");
        assert_eq!(bass_trk.insert_nodes.len(), 4); // hp, limiter, rack, bass_trk.out
        // Check rack, kit, sfz, zones, plugin, procedural IR extras
        assert!(
            ws.topology
                .devices
                .iter()
                .any(|d| d
                    .extra
                    .as_ref()
                    .is_some_and(|e| e
                        .rack
                        .as_ref()
                        .is_some_and(|r| r.branches.len() == 2 && r.modulations.len() == 1)))
        );
        assert!(ws.topology.devices.iter().any(|d| {
            d.extra
                .as_ref()
                .is_some_and(|e| e.kit.as_ref().is_some_and(|k| k.voices.len() == 2))
        }));
        assert!(ws.topology.devices.iter().any(|d| {
            d.extra
                .as_ref()
                .is_some_and(|e| !e.zones.is_empty() && (e.zones[0].root_midi - 60.15).abs() < 1e-6)
        }));
        assert!(ws.topology.devices.iter().any(|d| {
            d.extra
                .as_ref()
                .is_some_and(|e| e.sfz_options.as_ref().is_some_and(|s| s.max_voices == 256))
        }));
        assert!(
            ws.topology
                .devices
                .iter()
                .any(|d| d.plugin_bundle_id.as_deref() == Some("chowtape")
                    && d.extra.as_ref().is_some_and(|e| e.offline_render
                        && e.plugin_state_path.as_deref() == Some("tape.state")
                        && e.clap_param_values.len() == 1))
        );
        assert!(
            ws.topology
                .devices
                .iter()
                .any(|d| d.extra.as_ref().is_some_and(|e| e.procedural_ir.is_some()))
        );
        // Check multi-point automation waypoints
        assert_eq!(ws.topology.automations.len(), 1);
        assert_eq!(ws.topology.automations[0].waypoints.len(), 2);
        // Check monophonic rule & all 6 programmatic boolean check assertions passed
        assert!(ws.topology.gates[0].rules.iter().any(|r| matches!(
            r,
            muz_types::GateRule::Monophonic {
                max_overlap_ticks: 30_000
            }
        )));
        assert_eq!(ws.check_assertions.len(), 6);
        assert!(ws.check_assertions.iter().all(|c| c.passed));
        // Check part performance metadata (articulations, express, modifiers)
        let bass_perf = &ws.parts["bass"].performance;
        assert_eq!(bass_perf.all_modifiers().count(), 2);
        assert!(
            bass_perf
                .tone_meta
                .values()
                .any(|m| m.express.contains_key("brightness"))
        );
        let lead_perf = &ws.parts["lead"].performance;
        assert!(lead_perf.tone_meta.values().any(|m| m.keyswitch == Some(24)
            && m.bend_semitones == Some(-2.0)
            && !m.cc.is_empty()));

        // A failing `check <bool_expr>` is recorded as a failed assertion, not a compile error
        let fail =
            compile_source_str("fail.mz", "piece f\ncheck 1 == 2, \"math broken\"\n").unwrap();
        assert_eq!(fail.check_assertions.len(), 1);
        assert!(!fail.check_assertions[0].passed);
        assert_eq!(
            fail.check_assertions[0].message.as_deref(),
            Some("math broken")
        );
    }

    #[test]
    fn external_tempdir_imports_std_and_env_fallbacks_work() {
        // 1. Real isolated TempDir compiling `use "std/mix.mz" as mix` via current_exe() ancestors
        let tmp = tempfile::tempdir().unwrap();
        let piece_path = tmp.path().join("external_piece.mz");
        std::fs::write(
            &piece_path,
            r#"
piece external_demo
use "std/mix.mz" as mix
tempo 120bpm
meter 4/4
form main:2
part lead = score { | C4:q E4:q G4:q C5:q | }
track lead = lead -> synth.studio() -> mix.hp(80Hz) -> master @ -3dB
"#,
        )
        .unwrap();
        let ws = compile_target(&piece_path)
            .expect("isolated TempDir piece importing std/mix.mz must compile");
        assert_eq!(ws.topology.piece_name, "external_demo");
        assert!(
            ws.source
                .loaded_files
                .iter()
                .any(|p| p.ends_with("std/mix.mz"))
        );

        // 2. Unit-test every fallback search order stage (a)-(e) deterministically
        let env_tmp = tempfile::tempdir().unwrap();
        let proj_dir = env_tmp.path().join("proj");
        let std_env_dir = env_tmp.path().join("env_std");
        let exe_repo = env_tmp.path().join("exe_repo");
        let exe_bin = exe_repo.join("target").join("debug").join("mz");
        let cwd_dir = env_tmp.path().join("cwd_repo");
        let xdg_dir = env_tmp.path().join("xdg_mz");

        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(std_env_dir.join("std")).unwrap();
        std::fs::create_dir_all(exe_bin.parent().unwrap()).unwrap();
        std::fs::create_dir_all(exe_repo.join("packs")).unwrap();
        std::fs::create_dir_all(cwd_dir.join("std")).unwrap();
        std::fs::create_dir_all(xdg_dir.join("std")).unwrap();

        let f_std_env = std_env_dir.join("std").join("from_env.mz");
        let f_exe_pack = exe_repo.join("packs").join("from_exe.mz");
        let f_cwd = cwd_dir.join("std").join("from_cwd.mz");
        let f_xdg = xdg_dir.join("std").join("from_xdg.mz");
        std::fs::write(&f_std_env, "let a = 1\n").unwrap();
        std::fs::write(&f_exe_pack, "let b = 2\n").unwrap();
        std::fs::write(&f_cwd, "let c = 3\n").unwrap();
        std::fs::write(&f_xdg, "let d = 4\n").unwrap();

        // (b) $MZ_STD_DIR finds `$MZ_STD_DIR/std/<rel>` and `$MZ_STD_DIR/<rel>`
        let r_env = compiler::resolve_import_path_with_env(
            "std/from_env.mz",
            &proj_dir,
            &proj_dir,
            &compiler::ImportEnv {
                mz_std_dir: Some(&std_env_dir),
                current_exe: Some(&exe_bin),
                cwd: Some(&cwd_dir),
                xdg_data_root: Some(&xdg_dir),
                ..Default::default()
            },
        );
        assert_eq!(r_env.as_deref(), Some(f_std_env.as_path()));

        // (b2) $MZ_STD_DIR pointing directly at `std/` resolves `std/from_env.mz`
        let r_env_direct = compiler::resolve_import_path_with_env(
            "std/from_env.mz",
            &proj_dir,
            &proj_dir,
            &compiler::ImportEnv {
                mz_std_dir: Some(&std_env_dir.join("std")),
                ..Default::default()
            },
        );
        assert_eq!(r_env_direct.as_deref(), Some(f_std_env.as_path()));

        // (c) current_exe() parent ancestors find `packs/` from unrelated CWD
        let r_exe = compiler::resolve_import_path_with_env(
            "packs/from_exe.mz",
            &proj_dir,
            &proj_dir,
            &compiler::ImportEnv {
                mz_std_dir: Some(&std_env_dir),
                current_exe: Some(&exe_bin),
                cwd: Some(&cwd_dir),
                xdg_data_root: Some(&xdg_dir),
                ..Default::default()
            },
        );
        assert_eq!(r_exe.as_deref(), Some(f_exe_pack.as_path()));

        // (d) cwd fallback
        let r_cwd = compiler::resolve_import_path_with_env(
            "std/from_cwd.mz",
            &proj_dir,
            &proj_dir,
            &compiler::ImportEnv {
                mz_std_dir: Some(&std_env_dir),
                current_exe: Some(&exe_bin),
                cwd: Some(&cwd_dir),
                xdg_data_root: Some(&xdg_dir),
                ..Default::default()
            },
        );
        assert_eq!(r_cwd.as_deref(), Some(f_cwd.as_path()));

        // (e) $XDG_DATA_HOME/mz fallback
        let r_xdg = compiler::resolve_import_path_with_env(
            "std/from_xdg.mz",
            &proj_dir,
            &proj_dir,
            &compiler::ImportEnv {
                mz_std_dir: Some(&std_env_dir),
                current_exe: Some(&exe_bin),
                cwd: Some(&cwd_dir),
                xdg_data_root: Some(&xdg_dir),
                ..Default::default()
            },
        );
        assert_eq!(r_xdg.as_deref(), Some(f_xdg.as_path()));

        // A project copy of a library module never replaces an installed one;
        // it is reported as a shadow instead.
        std::fs::create_dir_all(proj_dir.join("std")).unwrap();
        let f_local = proj_dir.join("std").join("from_xdg.mz");
        std::fs::write(&f_local, "let d = 40\n").unwrap();
        let r_shadow = compiler::resolve_import_with_env(
            "std/from_xdg.mz",
            &proj_dir,
            &proj_dir,
            &compiler::ImportEnv {
                cwd: Some(&cwd_dir),
                xdg_data_root: Some(&xdg_dir),
                ..Default::default()
            },
        )
        .expect("library cache")
        .expect("resolves");
        assert_eq!(r_shadow.path, f_xdg);
        assert_eq!(r_shadow.shadowed_by.as_deref(), Some(f_local.as_path()));
    }

    #[test]
    fn perform_humanize_and_dim_hint_preservation_avoid_tick_inflation() {
        let tmp = tempfile::tempdir().unwrap();
        let piece_path = tmp.path().join("perf_test.mz");
        std::fs::write(
            &piece_path,
            r#"
piece perf_regression
use "std/perform.mz" as perf
tempo 120bpm
meter 4/4
form main:2

let base = seq([note(C4, 1beats), note(E4, 1beats), note(G4, 1beats), rest(1beats)])
let humanized = base.with(humanize(time = 7ms, vel = 5%, seed = 7))
let clamped = base.map_notes(fn(n) => {
  at: max(0beats, n.at + 0.01beats),
  dur: min(1beats, clamp(n.dur, 0.25beats, 1beats))
})
let filtered = base.filter_notes(fn(n) => n.pitch < 64)

check span(base) == 4beats, "base span is 4 beats"
check span(humanized) == 4beats, "a humanize modifier preserves trailing rest span"
check span(clamped) == 4beats, "map_notes preserves trailing rest span"
check span(filtered) == 4beats, "filter_notes preserves trailing rest span"
check abs(-0.5beats) == 0.5beats, "abs preserves ticks dimension"

part p_hum = humanized
part p_clamped = clamped
"#,
        )
        .unwrap();

        let ws = compile_target(&piece_path)
            .expect("a humanize modifier and DimHint math must compile cleanly");
        assert!(ws.check_assertions.iter().all(|c| c.passed));

        // Ensure no onset tick was double-multiplied by CANONICAL_PPQ (960_000)!
        let max_expected = ScoreTick(4 * CANONICAL_PPQ);
        for part_name in ["p_hum", "p_clamped"] {
            let part = &ws.parts[part_name].score;
            assert_eq!(part.events.len(), 3);
            for ev in &part.events {
                let ScoreEvent::Voicing { at, dur, .. } = ev;
                assert!(
                    *at <= max_expected,
                    "part `{part_name}` onset tick {at:?} was inflated past 4 beats!"
                );
                assert!(
                    *dur <= ScoreTick(2 * CANONICAL_PPQ),
                    "part `{part_name}` dur tick {dur:?} was inflated!"
                );
            }
        }
    }

    #[test]
    fn custom_fx_id_fader_send_automation_and_piano_pedal_pattern() {
        let tmp = tempfile::tempdir().unwrap();
        let piece_path = tmp.path().join("ergonomics.mz");
        std::fs::write(
            &piece_path,
            r#"
piece ergonomics_demo
use "std/mix.mz" as mix
use "std/piano.mz" as piano

tempo 120bpm
meter 4/4
form main:4

harmony main =
  | Am7 | Fmaj7 |
  | C   | G     |

let chords = seq([
  chord([C4, E4, G4], 2beats),
  chord([F3, A3, C4], 2beats)
])
let ped = piano.pedal(chords)
let soft = piano.soft_pedal(0beats, 4beats, 0.6)

part pno = stack([chords, ped, soft])

bus verb = [mix.space()] -> master @ -6dB
bus master = [fx("fx.gain", { id: "level", gain_db: 0dB })]

track pno = pno
  -> synth.studio()
  -> [
    fx("fx.gain", { id: "trim", gain_db: -3dB }),
    mix.gain(0dB).id("fade")
  ]
  -> master @ -2dB, sends = { verb: -10dB }

automate pno.trim.gain_db in main [bars 1..3]: -6dB -> 0dB smooth
automate pno.fade.gain_db in main [bars 3..5]: 0dB -> -12dB smooth
automate pno.gain in main [bars 1..5]: -4dB -> -1dB smooth
automate pno.out.gain_db in main [bars 2..4]: -2dB -> 0dB smooth
automate pno.send.verb in main [bars 1..5]: -18dB -> -6dB smooth
automate pno.send.verb.gain_db in main [bars 2..4]: -12dB -> -4dB smooth
automate master.level.gain_db in main [bars 3..5]: 0dB -> -24dB smooth
automate master.gain in main [bars 1..5]: 0dB -> -3dB smooth
"#,
        )
        .unwrap();

        let ws = compile_target(&piece_path).expect("ergonomics piece must compile cleanly");
        let topo = &ws.topology;

        // 1. Multi-line harmony parsed all 4 bars
        assert_eq!(topo.spine.sections[0].harmony.len(), 4);

        // 2. Piano pedal & soft_pedal emitted real CC64 & CC67 ScoreGestures
        let perf = &ws.parts["pno"].performance;
        assert!(
            perf.gestures
                .iter()
                .any(|g| matches!(g, ScoreGesture::ControlChange { cc: 64, .. })),
            "expected CC64 sustain pedal gestures on piano part"
        );
        assert!(
            perf.gestures
                .iter()
                .any(|g| matches!(g, ScoreGesture::ControlChange { cc: 67, .. })),
            "expected CC67 soft pedal gestures on piano part"
        );

        // 3. Custom FX IDs, track fader, send gain, and bus fader all resolve to exact distinct nodes
        let dev_id = |path: &str| {
            topo.devices
                .iter()
                .find(|d| d.path == path)
                .unwrap_or_else(|| panic!("expected device `{path}` in topology"))
                .node_id
        };
        let trim_id = dev_id("pno.trim");
        let fade_id = dev_id("pno.fade");
        let out_id = dev_id("pno.out");
        let send_id = dev_id("pno.send.verb");
        let master_level_id = dev_id("master.level");
        let master_bus_id = dev_id("master");
        assert_ne!(trim_id, fade_id);
        assert_ne!(out_id, trim_id);
        assert_ne!(master_level_id, master_bus_id);

        let auto_target = |np: &str| {
            topo.automations
                .iter()
                .find(|a| a.node_path == np)
                .unwrap_or_else(|| panic!("expected automation `{np}`"))
                .target_node
        };
        assert_eq!(auto_target("pno.trim.gain_db"), trim_id);
        assert_eq!(auto_target("pno.fade.gain_db"), fade_id);
        assert_eq!(auto_target("pno.gain"), out_id);
        assert_eq!(auto_target("pno.out.gain_db"), out_id);
        assert_eq!(auto_target("pno.send.verb"), send_id);
        assert_eq!(auto_target("pno.send.verb.gain_db"), send_id);
        assert_eq!(auto_target("master.level.gain_db"), master_level_id);
        assert_eq!(auto_target("master.gain"), master_bus_id);
    }

    #[test]
    fn resolve_device_paths_handles_zones_kit_rack_and_leaves_vault_paths() {
        use muz_types::{
            DeviceCategory, DeviceExtraSpec, DeviceSpec, KitSpec, KitVoiceSpec, NodeId,
            RackBranchSpec, RackSpec, SampleZoneSpec, VoiceMode,
        };

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("assets")).unwrap();
        let wav_local = tmp.path().join("assets").join("loop.wav");
        let ir_local = tmp.path().join("assets").join("room.wav");
        let kit_local = tmp.path().join("assets").join("snare.wav");
        std::fs::write(&wav_local, b"RIFF").unwrap();
        std::fs::write(&ir_local, b"RIFF").unwrap();
        std::fs::write(&kit_local, b"RIFF").unwrap();

        let dummy_spec = |tid: &str| DeviceSpec {
            type_id: tid.to_owned(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: Vec::new(),
            supports_exact_checkpoint: true,
        };
        let nested_ir = DeviceInstanceSpec {
            node_id: NodeId(2),
            path: "rack.b0.d0".to_owned(),
            spec: dummy_spec("fx.convolution"),
            param_values: Vec::new(),
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: Some("assets/room.wav".to_owned()),
            plugin_bundle_id: None,
            extra: None,
        };
        let root_dev = DeviceInstanceSpec {
            node_id: NodeId(1),
            path: "drums.inst".to_owned(),
            spec: dummy_spec("sampler.zones"),
            param_values: Vec::new(),
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: Some("pack-vault/untouched.sfz".to_owned()),
            plugin_bundle_id: None,
            extra: Some(Box::new(DeviceExtraSpec {
                zones: vec![
                    SampleZoneSpec {
                        path: "assets/loop.wav".to_owned(),
                        ..SampleZoneSpec::default()
                    },
                    SampleZoneSpec {
                        path: "pack-vault/kick.wav".to_owned(),
                        ..SampleZoneSpec::default()
                    },
                ],
                kit: Some(KitSpec {
                    voices: vec![KitVoiceSpec {
                        name: "snare".to_owned(),
                        midi_note: 38,
                        source: KitVoiceSource::Sample(Box::new(SampleZoneSpec {
                            path: "assets/snare.wav".to_owned(),
                            ..SampleZoneSpec::default()
                        })),
                        gain_db: 0.0,
                        pan_bias: 0.0,
                        choke_group: None,
                    }],
                }),
                rack: Some(RackSpec {
                    branches: vec![RackBranchSpec {
                        devices: vec![nested_ir],
                        gain_db: 0.0,
                        pan: 0.0,
                    }],
                    modulations: Vec::new(),
                }),
                ..DeviceExtraSpec::default()
            })),
        };

        let resolved = resolve_device_paths(&root_dev, tmp.path());
        assert_eq!(
            resolved.asset_path.as_deref(),
            Some("pack-vault/untouched.sfz")
        );
        let extra = resolved.extra.as_ref().unwrap();
        assert_eq!(extra.zones[0].path, wav_local.to_string_lossy());
        assert_eq!(extra.zones[1].path, "pack-vault/kick.wav");
        let KitVoiceSource::Sample(ref kit_zone) = extra.kit.as_ref().unwrap().voices[0].source
        else {
            panic!("expected sample kit voice");
        };
        assert_eq!(kit_zone.path, kit_local.to_string_lossy());
        assert_eq!(
            extra.rack.as_ref().unwrap().branches[0].devices[0]
                .asset_path
                .as_deref(),
            Some(ir_local.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn bus_post_insert_fader_single_gain_sends_drums_fx_names_wavetables_and_unmatched_auto() {
        let tmp = tempfile::tempdir().unwrap();
        let piece_path = tmp.path().join("bonus_checks.mz");
        std::fs::write(
            &piece_path,
            r#"
piece bonus_checks
use "std/mix.mz" as mix
use "std/wavetables.mz" as wt

tempo 128bpm
meter 4/4
form main:2

let bell_frames = wt.metallic_bell(4, 32)
let sync_frames = wt.sync_bank(4.0, 4, 32)
check len(bell_frames) == 4, "metallic_bell evaluates cleanly"
check len(sync_frames) == 4, "sync_bank evaluates cleanly"

let drum_pat = drums(
  { hat_closed: "x o x o", hat: "x o" },
  span = 4beats,
  voices = { hat_closed: 42 }
)
part dr = drum_pat
part syn = score { | C4:w | }

bus aux_room = [mix.space()] -> master @ -6dB
bus drum_bus = [fx("fx.comp", { threshold_db: -18dB }), fx("fx.freq_shift", { shift_hz: 0Hz })]
  -> master @ -4.5dB, sends = { aux_room: -9dB }
bus wide_bus = [mix.wide_above(250Hz, 1.4)] -> master @ 0dB

track dr = dr -> synth.drums() -> drum_bus @ 0dB
track syn = syn -> synth.studio() -> wide_bus @ -2dB

automate drum_bus.gain_db in main [bars 1..3]: -4.5dB -> -24dB smooth
automate drum_bus.freq_shift.shift_hz in main [bars 1..3]: 0Hz -> 40Hz smooth
automate drum_bus.send.aux_room in main [bars 1..3]: -12dB -> -3dB smooth
"#,
        )
        .unwrap();

        let ws = compile_target(&piece_path).expect("bonus checks piece must compile cleanly");
        assert!(ws.check_assertions.iter().all(|c| c.passed));
        let topo = &ws.topology;

        // 1. `drums(...)` did NOT hijack `'o'` to 46 on explicitly mapped `hat_closed: 42`,
        //    while unmapped `hat` lane still maps `'o'` -> 46.
        let dr_pitches: Vec<i32> = ws.parts["dr"]
            .score
            .events
            .iter()
            .flat_map(|ScoreEvent::Voicing { tones, .. }| tones.iter())
            .map(|t| match t.pitch {
                PitchSpec::Midi(m) => m.round() as i32,
                _ => -1,
            })
            .collect();
        assert_eq!(dr_pitches.iter().filter(|&&p| p == 42).count(), 5); // 4 from hat_closed + 1 'x' from hat
        assert_eq!(dr_pitches.iter().filter(|&&p| p == 46).count(), 1); // only 'o' from unmapped hat

        // 2. Explicit `drum_bus` has pre-insert unity `drum_bus.in`, inserts (`comp`, `freq_shift`),
        //    and post-insert `drum_bus` fader carrying `-4.5dB` ONCE (outgoing edge to master is `0dB`).
        let bus_in = topo
            .devices
            .iter()
            .find(|d| d.path == "drum_bus.in")
            .unwrap();
        let bus_out = topo.devices.iter().find(|d| d.path == "drum_bus").unwrap();
        let master_in = topo
            .devices
            .iter()
            .find(|d| d.path == "master" || d.path == "master.in")
            .unwrap();
        assert!(
            bus_in
                .param_values
                .iter()
                .any(|&(idx, v)| idx == ParamIdx(0) && v.abs() < 1e-6),
            "bus input summing node must stay at 0dB"
        );
        assert!(
            bus_out
                .param_values
                .iter()
                .any(|&(idx, v)| idx == ParamIdx(0) && (v - (-4.5)).abs() < 1e-4),
            "post-insert bus fader must hold -4.5dB"
        );
        let out_edge = topo
            .edges
            .iter()
            .find(|e| !e.is_sidechain && e.from == bus_out.node_id && e.to == master_in.node_id)
            .expect("post-insert bus fader must route to master");
        assert!(
            out_edge.gain_db.abs() < 1e-6,
            "bus->master edge must be 0dB so gain_db is never applied twice, got {}",
            out_edge.gain_db
        );

        // 3. `drum_bus.freq_shift` kept full name after `fx.`, and `BusDecl.sends` wired `drum_bus.send.aux_room`
        let freq_shift = topo
            .devices
            .iter()
            .find(|d| d.path == "drum_bus.freq_shift")
            .expect("fx.freq_shift must not truncate at `_`");
        let bus_send = topo
            .devices
            .iter()
            .find(|d| d.path == "drum_bus.send.aux_room")
            .expect("BusDecl.sends automated send node must exist");
        assert_eq!(
            topo.automations
                .iter()
                .find(|a| a.node_path == "drum_bus.gain_db")
                .unwrap()
                .target_node,
            bus_out.node_id
        );
        assert_eq!(
            topo.automations
                .iter()
                .find(|a| a.node_path == "drum_bus.freq_shift.shift_hz")
                .unwrap()
                .target_node,
            freq_shift.node_id
        );
        assert_eq!(
            topo.automations
                .iter()
                .find(|a| a.node_path == "drum_bus.send.aux_room")
                .unwrap()
                .target_node,
            bus_send.node_id
        );

        // 4. `std/mix.mz::wide_above` has LR2 high-band polarity invert (`fx.gain` with invert=1.0)
        let wide_rack = topo
            .devices
            .iter()
            .find(|d| d.path == "wide_bus.rack")
            .unwrap()
            .extra
            .as_ref()
            .unwrap()
            .rack
            .as_ref()
            .unwrap();
        assert!(
            wide_rack.branches[1]
                .devices
                .iter()
                .any(|d| d.spec.type_id == "fx.gain"
                    && d.param_values
                        .iter()
                        .any(|&(idx, v)| idx == ParamIdx(1) && v > 0.5)),
            "wide_above LR2 high band must include polarity invert"
        );

        // 5. Unmatched automation target emits E0305 diagnostic instead of silently targeting NodeId(1)
        let bad_auto = compile_source_str(
            "bad_auto.mz",
            r#"
piece bad_auto
tempo 120bpm
meter 4/4
form main:1
part lead = score { | C4:w | }
track lead = lead -> synth.studio() -> master @ 0dB
automate lead.nonexistent_fx.cutoff_hz in main [bars 1..2]: 200Hz -> 2000Hz smooth
"#,
        );
        let errs = bad_auto.expect_err("unmatched automation target must fail compilation");
        assert!(
            errs.iter().any(|d| d.code == DiagCode::E0305
                && d.message.contains("lead.nonexistent_fx.cutoff_hz")),
            "expected E0305 unmatched automation error, got {errs:?}"
        );
    }

    #[test]
    fn track_out_preserves_pan_post_fader_sends_and_sidechains_uniformly() {
        let base_src = r#"
piece routing_check
tempo 120bpm
meter 4/4
form main:2

part kick_p = score { | C2:q r:q C2:q r:q | }
part lead_p = score { | C4:h E4:h | }

bus aux_rev = [fx("fx.reverb", { mix: 1.0 })] -> master @ -6dB
bus duck_bus = [fx("fx.comp", { threshold_db: -18dB, ratio: 4.0, sidechain: kick })] -> master @ 0dB

track kick = kick_p -> synth.studio() -> master @ +3.0dB
track lead = lead_p
  -> synth.studio()
  -> [fx("fx.hp", { cutoff_hz: 120Hz })]
  -> duck_bus @ -4.5dB, pan = 0.4, sends = { aux_rev: -8.0dB, master: { gain_db: -12.0dB, pre_fader: true } }
"#;
        let auto_src = format!(
            "{base_src}\nautomate lead.gain_db in main [bars 1..2]: -4.5dB -> -2.0dB smooth\n"
        );

        let ws_no_auto = compile_source_str("routing_no_auto.mz", base_src)
            .expect("non-automated panned track compiles cleanly");
        let ws_with_auto = compile_source_str("routing_with_auto.mz", &auto_src)
            .expect("automated panned track compiles cleanly");

        let verify_routing = |topo: &muz_types::SessionTopology| {
            let lead_out = topo
                .devices
                .iter()
                .find(|d| d.path == "lead.out" && d.spec.type_id == "bus.stereo")
                .expect("expected dedicated lead.out bus.stereo fader node");
            let gain_param = lead_out
                .param_values
                .iter()
                .find(|(idx, _)| *idx == ParamIdx(0))
                .map(|(_, v)| *v)
                .unwrap();
            let pan_param = lead_out
                .param_values
                .iter()
                .find(|(idx, _)| *idx == ParamIdx(1))
                .map(|(_, v)| *v)
                .unwrap();
            assert!(
                (gain_param - (-4.5)).abs() < 1e-5,
                "expected gain_db=-4.5, got {gain_param}"
            );
            assert!(
                (pan_param - 0.4).abs() < 1e-5,
                "expected pan=0.4, got {pan_param}"
            );

            // Edge lead.out -> duck_bus must carry 0 dB (never double-apply track gain_db!)
            let duck_in = topo
                .buses
                .iter()
                .find(|b| b.bus_id == "duck_bus")
                .unwrap()
                .node_id;
            let main_edge = topo
                .edges
                .iter()
                .find(|e| !e.is_sidechain && e.from == lead_out.node_id && e.to == duck_in)
                .expect("expected lead.out -> duck_bus edge");
            assert!(
                main_edge.gain_db.abs() < 1e-6,
                "track output edge must be 0 dB so gain_db is applied once inside lead.out"
            );

            // Post-fader send to aux_rev MUST tap lead.out (after track gain_db & pan)
            let aux_rev_in = topo
                .buses
                .iter()
                .find(|b| b.bus_id == "aux_rev")
                .unwrap()
                .node_id;
            let post_send = topo
                .edges
                .iter()
                .find(|e| !e.is_sidechain && e.from == lead_out.node_id && e.to == aux_rev_in)
                .expect("post-fader send must tap lead.out");
            assert!((post_send.gain_db - (-8.0)).abs() < 1e-5);

            // Pre-fader send to master MUST tap pre-fader (lead.hp, before lead.out)
            let lead_hp = topo
                .devices
                .iter()
                .find(|d| d.path == "lead.hp")
                .expect("expected lead.hp insert");
            let master_in = topo
                .buses
                .iter()
                .find(|b| b.bus_id == "master")
                .unwrap()
                .node_id;
            let pre_send = topo
                .edges
                .iter()
                .find(|e| !e.is_sidechain && e.from == lead_hp.node_id && e.to == master_in)
                .expect("pre-fader send must tap pre-fader node (lead.hp)");
            assert!((pre_send.gain_db - (-12.0)).abs() < 1e-5);

            // Sidechain tap from kick MUST tap kick.out (after kick's +3.0 dB track fader!)
            let kick_out = topo
                .devices
                .iter()
                .find(|d| d.path == "kick.out" && d.spec.type_id == "bus.stereo")
                .expect("expected kick.out bus.stereo node");
            let duck_comp = topo
                .devices
                .iter()
                .find(|d| d.path == "duck_bus.comp")
                .expect("expected duck_bus.comp");
            assert!(
                topo.edges.iter().any(|e| e.is_sidechain
                    && e.from == kick_out.node_id
                    && e.to == duck_comp.node_id),
                "sidechain tap must come from kick.out (post-fader)"
            );
            post_send.gain_db
        };

        let send_db_without_auto = verify_routing(&ws_no_auto.topology);
        let send_db_with_auto = verify_routing(&ws_with_auto.topology);
        assert!(
            (send_db_without_auto - send_db_with_auto).abs() < 1e-6,
            "adding automate lead.gain_db must not shift send levels"
        );
    }

    #[test]
    fn track_and_bus_fader_expressions_are_evaluated() {
        let src = r#"
piece fader_expr
tempo 120bpm
meter 4/4
form main:1

part p = score { c4:w }
let levels = { lead: -6dB, bed: -9 }
let trim = -4dB
fn deeper() = trim - 8dB

bus verb = [fx("fx.reverb", { mix: 1.0 })] -> master @ levels.bed
bus group = @ trim + 1dB
track a = p -> synth.studio() -> master @ levels.lead
track b = p -> synth.studio() -> group @ trim, pan = 0.2
track c = p -> synth.studio() -> master @ deeper() with pan = -0.2
track d = p -> synth.studio() -> master @ -trim
track e = p -> synth.studio() -> master @ trim * 0.5
track f = p -> synth.studio() -> master
"#;
        let ws = compile_source_str("fader_expr.mz", src).expect("fader expressions compile");
        let gain_of = |path: &str| {
            ws.topology
                .devices
                .iter()
                .find(|d| d.path == path)
                .and_then(|d| d.param_values.iter().find(|(idx, _)| *idx == ParamIdx(0)))
                .map(|(_, v)| *v)
                .unwrap_or_else(|| panic!("no fader stage at `{path}`"))
        };
        for (path, expected) in [
            ("a.out", -6.0),
            ("b.out", -4.0),
            ("c.out", -12.0),
            ("d.out", 4.0),
            ("e.out", -2.0),
            ("f.out", 0.0),
            ("verb", -9.0),
            ("group", -3.0),
        ] {
            let got = gain_of(path);
            assert!(
                (got - expected).abs() < 1e-5,
                "{path}: expected {expected} dB, got {got}"
            );
        }
    }

    #[test]
    fn parameter_override_edits_the_literal_a_fader_reference_names() {
        let src = "let levels = { lead: -6dB }\ntrack a = p -> synth.studio() -> master @ levels.lead, pan = 0.2\n";
        let op = ParamOverrideOp {
            scope: None,
            node_path: "a".into(),
            param: ParamIdx(0),
            param_id: "gain".into(),
            from_value: -6.0,
            to_value: -3.5,
        };
        let owner = muz_types::ControlOwner::ExclusiveTrack {
            part_id: "a".into(),
        };
        let out = put_param_iso(src, &op, &owner, None).expect("fader override applies");
        assert_eq!(
            out.updated_source,
            src.replace("lead: -6dB", "lead: -3.5dB")
        );
    }

    #[test]
    fn fader_expressions_that_are_not_a_level_are_diagnosed_at_their_span() {
        for (target, fader) in [
            ("track", "levels.missing"),
            ("track", "nowhere"),
            ("track", "\"loud\""),
            ("track", "250ms"),
            ("track", "1.0 / zero * 0.0 + big * big"),
            ("bus", "levels"),
            ("bus", "nowhere()"),
        ] {
            let decl = match target {
                "track" => format!("track t = p -> synth.studio() -> master @ {fader}"),
                _ => format!("bus b = -> master @ {fader}"),
            };
            let src = format!(
                "piece bad_fader\ntempo 120bpm\nform main:1\npart p = score {{ c4:w }}\n\
                 let levels = {{ lead: -6dB }}\nlet zero = 0\n\
                 let big = 100000000000000000000000000000000000000.0\n{decl}\n"
            );
            let diags = match compile_source_str("bad_fader.mz", &src) {
                Ok(_) => panic!("fader `{fader}` on a {target} must not compile"),
                Err(d) => d,
            };
            // The span is the failing expression inside the fader (`1.0 / zero`),
            // or the whole fader when its value is not a level.
            let at = src.find(&format!("@ {fader}")).expect("fader in source") + 2;
            let within = at..at + fader.len();
            assert!(
                diags.iter().any(|d| d.span.start < d.span.end
                    && within.contains(&(d.span.start as usize))
                    && d.span.end as usize <= within.end),
                "no diagnostic spans `{fader}`: {diags:?}"
            );
        }
    }

    #[test]
    fn strict_diagnostics_catch_typos_and_accept_transient_and_zones_params() {
        // 1. Misspelled automate parameter fails with E0306 listing valid params
        let bad_auto_param = compile_source_str(
            "bad_auto_param.mz",
            r#"
piece bad_auto_param
tempo 120bpm
meter 4/4
form main:1
part p = score { | C4:w | }
track t = p -> synth.studio() -> [fx("fx.lp", { cutoff_hz: 1200Hz })] -> master
automate t.lp.cutof_hz in main [bars 1..2]: 500Hz -> 2000Hz smooth
"#,
        );
        let errs = bad_auto_param.expect_err("misspelled automate param must fail");
        assert!(
            errs.iter().any(|d| d.code == DiagCode::E0306
                && d.message.contains("cutof_hz")
                && d.message.contains("cutoff_hz")),
            "expected E0306 with valid param list, got {errs:?}"
        );

        // 2. Unresolved sidechain target fails with E0307 listing available tracks/buses
        let bad_sc = compile_source_str(
            "bad_sc.mz",
            r#"
piece bad_sc
tempo 120bpm
meter 4/4
form main:1
part p = score { | C4:w | }
bus duck = [fx("fx.comp", { threshold_db: -18dB, sidechain: "nonexistent_kick" })] -> master
track t = p -> synth.studio() -> duck
"#,
        );
        let errs = bad_sc.expect_err("unresolved sidechain target must fail");
        assert!(
            errs.iter().any(|d| d.code == DiagCode::E0307
                && d.message.contains("nonexistent_kick")
                && d.message.contains("available tracks")),
            "expected E0307 unresolved sidechain error, got {errs:?}"
        );

        // 3. Unknown fx(...) parameter key fails with E0341 listing valid params
        let bad_fx_key = compile_source_str(
            "bad_fx_key.mz",
            r#"
piece bad_fx_key
tempo 120bpm
meter 4/4
form main:1
part p = score { | C4:w | }
let c = fx("fx.comp", { threshhold_db: -12dB })
track t = p -> synth.studio() -> [c] -> master
"#,
        );
        let errs = bad_fx_key.expect_err("unknown fx parameter key must fail");
        assert!(
            errs.iter().any(|d| d.code == DiagCode::E0341
                && d.message.contains("threshhold_db")
                && d.message.contains("threshold_db")),
            "expected E0341 unknown fx key error, got {errs:?}"
        );

        // 4. Valid fx.transient (attack_db/sustain_db) & sampler.zones (velocity_track, attack_ms, release_s)
        let valid_src = r#"
piece valid_devices
tempo 120bpm
meter 4/4
form main:1
part p = score { | C4:w | }
let z = sampler.zones([{ path: "a.wav", root_midi: 60 }], { gain_db: -3dB, pan: -0.25, release_s: 0.04, velocity_track: 0.2, attack_ms: 0.3 })
track t = p -> z -> [fx("fx.transient", { attack_db: 3.5dB, sustain_db: -2.0dB })] -> master
automate t.transient.attack_db in main [bars 1..2]: 0dB -> 6dB smooth
"#;
        let ws = compile_source_str("valid_devices.mz", valid_src)
            .expect("valid transient aliases and sampler.zones params must compile");
        let z_dev = ws
            .topology
            .devices
            .iter()
            .find(|d| d.spec.type_id == "sampler.zones")
            .unwrap();
        assert!(z_dev.param_values.contains(&(ParamIdx(2), 0.04)));
        assert!(z_dev.param_values.contains(&(ParamIdx(3), 0.2)));
        assert!(z_dev.param_values.contains(&(ParamIdx(4), 0.3)));
        let tr_dev = ws
            .topology
            .devices
            .iter()
            .find(|d| d.spec.type_id == "fx.transient")
            .unwrap();
        assert!(tr_dev.param_values.contains(&(ParamIdx(0), 3.5)));
        assert!(tr_dev.param_values.contains(&(ParamIdx(1), -2.0)));
    }

    #[test]
    fn kit_per_pad_fx_sends_zones_sidechain_automation_choke_and_fast_path() {
        let src = r#"
piece kit_ergonomics
tempo 124bpm
meter 4/4
form main:2

patch kick_synth() : Instrument {
  node osc1 = osc.sine(55Hz)
  out stereo(osc1 * env.adsr(1ms, 120ms, 0%, 40ms))
}

patch hat_synth() : Instrument {
  node n = noise.white()
  node hp = filter.svf_hp(n, 7000Hz, q = 0.8)
  out stereo(hp * env.adsr(1ms, 60ms, 10%, 80ms))
}

let snare_zones = sampler.zones([
  { path: "snare_hit.wav", root_midi: 38, velocity: [0, 127] }
])
let snare_chain = [fx("fx.hp", { cutoff_hz: 140Hz }), fx("fx.eq", { frequency_hz: 220Hz, gain_db: 2.5dB })]
let hat_chain = [fx("fx.hp", { cutoff_hz: 400Hz })]

let drums_kit = kit({
  kick:  { source: kick_synth(), midi_note: 36, fx: [fx("fx.eq", { frequency_hz: 60Hz, gain_db: 3dB })], sends: { smash: -8.9dB } },
  snare: { source: snare_zones,  midi_note: 38, fx: snare_chain, sends: { room: -6dB } },
  hat_c: { source: hat_synth(),  midi_note: 42, pan: 0.34, choke_group: 1, fx: hat_chain },
  hat_o: { source: hat_synth(),  midi_note: 46, pan: -0.30, choke_group: 1, fx: hat_chain },
})

part drums_part : Drums = stack([
  note(36, 1beats, velocity = 1.0).shift(0beats),
  note(38, 1beats, velocity = 0.9).shift(1beats),
  note(46, 2beats, velocity = 0.8).shift(0beats),
  note(42, 0.5beats, velocity = 0.75).shift(0.5beats),
])
part bass_part : Mono = score { | E1:h E1:h | }

bus smash = [fx("fx.comp", { threshold_db: -24dB, ratio: 8.0 })] -> master @ -6dB
bus room  = [fx("fx.reverb", { size: 0.7, mix: 1.0 })] -> master @ -9dB
bus drum_bus = [fx("fx.comp", { threshold_db: -12dB, ratio: 2.5 })] -> master @ -1dB
bus bass_bus = [fx("fx.comp", { threshold_db: -20dB, ratio: 6.0, sidechain: drums.kick })] -> master @ 0dB

track drums = drums_part -> drums_kit -> drum_bus @ 0.4dB
track bass  = bass_part  -> synth.studio() -> bass_bus @ -3dB

automate drums.kick.eq.gain_db in main [bars 1..2]: 1dB -> 4dB smooth
automate drums.kick.gain_db in main [bars 1..2]: -1dB -> 0dB smooth
automate drums.snare.send.room in main [bars 1..2]: -12dB -> -4dB smooth
"#;
        let ws = compile_source_str("kit_ergonomics.mz", src)
            .expect("per-pad kit piece must compile cleanly");
        let topo = &ws.topology;

        // 1. Verify cycle-free DAG via Kahn's topological sort
        let mut in_deg: std::collections::BTreeMap<muz_types::NodeId, usize> =
            topo.devices.iter().map(|d| (d.node_id, 0usize)).collect();
        let mut adj: std::collections::BTreeMap<muz_types::NodeId, Vec<muz_types::NodeId>> =
            std::collections::BTreeMap::new();
        for e in &topo.edges {
            *in_deg.entry(e.to).or_insert(0) += 1;
            adj.entry(e.from).or_default().push(e.to);
        }
        let mut queue: std::collections::VecDeque<_> = in_deg
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut visited = 0usize;
        while let Some(u) = queue.pop_front() {
            visited += 1;
            if let Some(nbrs) = adj.get(&u) {
                for &v in nbrs {
                    let deg = in_deg.get_mut(&v).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(v);
                    }
                }
            }
        }
        assert_eq!(
            visited,
            topo.devices.len(),
            "desugared per-pad kit topology must be a cycle-free DAG"
        );

        // 2. Per-pad devices, sampler.zones source, pan, kit_sum, and sends exist
        let kick_out = topo
            .devices
            .iter()
            .find(|d| d.path == "drums.kick.out")
            .expect("drums.kick.out must exist");
        let drums_out = topo
            .devices
            .iter()
            .find(|d| d.path == "drums.out")
            .expect("drums.out must exist");
        let kit_sum = topo
            .devices
            .iter()
            .find(|d| d.path == "drums.kit_sum")
            .expect("drums.kit_sum must exist");
        let snare_inst = topo
            .devices
            .iter()
            .find(|d| d.path == "drums.snare.instrument")
            .expect("drums.snare.instrument must exist");
        assert_eq!(snare_inst.spec.type_id, "sampler.zones");
        let hat_c_out = topo
            .devices
            .iter()
            .find(|d| d.path == "drums.hat_c.out")
            .expect("drums.hat_c.out must exist");
        assert!(
            hat_c_out
                .param_values
                .iter()
                .any(|&(idx, v)| idx == ParamIdx(1) && (v - 0.34).abs() < 1e-4),
            "hat_c pan=0.34 must be applied on drums.hat_c.out"
        );
        assert!(
            topo.edges
                .iter()
                .any(|e| !e.is_sidechain && e.from == kick_out.node_id && e.to == kit_sum.node_id),
            "kick.out must sum into drums.kit_sum"
        );
        let smash_in = topo
            .devices
            .iter()
            .find(|d| d.path == "smash.in" || d.path == "smash")
            .unwrap();
        assert!(
            topo.edges.iter().any(|e| !e.is_sidechain
                && e.from == kick_out.node_id
                && e.to == smash_in.node_id
                && (e.gain_db - (-8.9)).abs() < 1e-3),
            "kick per-pad send to smash @ -8.9dB must be wired from drums.kick.out"
        );

        // 3. `sidechain: drums.kick` resolves to `drums.kick.out`, NOT `drums.out`!
        let bass_comp = topo
            .devices
            .iter()
            .find(|d| d.path == "bass_bus.comp")
            .expect("bass_bus.comp must exist");
        assert!(
            topo.edges
                .iter()
                .any(|e| e.is_sidechain && e.from == kick_out.node_id && e.to == bass_comp.node_id),
            "sidechain: drums.kick must tap drums.kick.out"
        );
        assert!(
            !topo.edges.iter().any(|e| e.is_sidechain
                && e.from == drums_out.node_id
                && e.to == bass_comp.node_id),
            "sidechain: drums.kick must NOT tap full drums.out"
        );

        // 4. Per-pad automations resolve cleanly to pad FX, pad fader, and pad send
        let kick_eq = topo
            .devices
            .iter()
            .find(|d| d.path == "drums.kick.eq")
            .expect("drums.kick.eq must exist");
        let snare_room_send = topo
            .devices
            .iter()
            .find(|d| d.path == "drums.snare.send.room")
            .expect("drums.snare.send.room must exist for automated pad send");
        assert!(
            topo.automations
                .iter()
                .any(|a| a.target_node == kick_eq.node_id && a.param == ParamIdx(2))
        );
        assert!(
            topo.automations
                .iter()
                .any(|a| a.target_node == kick_out.node_id && a.param == ParamIdx(0))
        );
        assert!(
            topo.automations
                .iter()
                .any(|a| a.target_node == snare_room_send.node_id && a.param == ParamIdx(0))
        );

        // 5. Cross-pad choke_group deterministically truncates hat_o (at 0beats, dur 2beats)
        //    when hat_c fires at 0.5beats -> hat_o dur clamped to 0.5beats!
        let hat_o_part = ws
            .parts
            .get("drums.hat_o")
            .expect("desugared drums.hat_o part must exist");
        assert_eq!(hat_o_part.score.events.len(), 1);
        match &hat_o_part.score.events[0] {
            ScoreEvent::Voicing { at, dur, .. } => {
                assert_eq!(*at, ScoreTick(0));
                assert_eq!(
                    *dur,
                    ScoreTick(CANONICAL_PPQ / 2),
                    "hat_o must be choked from 2beats down to 0.5beats when hat_c fires"
                );
            }
        }

        // 6. Simple `kit(...)` with no per-pad fx/sends/zones/taps stays on fast KitKernel path!
        let simple_src = r#"
piece simple_kit
tempo 120bpm
meter 4/4
form main:1
patch k() : Instrument { node o = osc.sine(60Hz); out stereo(o * env.adsr(1ms, 60ms, 0%, 20ms)) }
let simple = kit({ kick: k(), snare: { path: "snare.wav", midi_note: 38, choke_group: 1 } })
part p : Drums = drums { | kick: x . . . | }
track drums = p -> simple -> master @ 0dB
"#;
        let simple_ws = compile_source_str("simple_kit.mz", simple_src)
            .expect("simple kit must compile on fast path");
        assert!(
            simple_ws
                .topology
                .devices
                .iter()
                .any(|d| d.path == "drums.instrument" && d.spec.type_id == "synth.kit"),
            "simple kit must keep single synth.kit fast path"
        );
        assert!(
            !simple_ws
                .topology
                .devices
                .iter()
                .any(|d| d.path == "drums.kit_sum"),
            "simple kit must not emit drums.kit_sum"
        );

        // 7. Unknown kit pad key fails with clear diagnostic listing valid pad keys
        let bad_pad_src = r#"
piece bad_kit_pad
tempo 120bpm
meter 4/4
form main:1
patch k() : Instrument { node o = osc.sine(60Hz); out stereo(o) }
let bad = kit({ kick: { source: k(), midi_note: 36, bogus_key: 1 } })
part p : Drums = drums { | kick: x . . . | }
track drums = p -> bad -> master
"#;
        let errs = compile_source_str("bad_kit_pad.mz", bad_pad_src)
            .expect_err("unknown kit pad key must fail");
        assert!(
            errs.iter()
                .any(|d| d.message.contains("bogus_key") && d.message.contains("valid pad keys")),
            "expected clear unknown kit pad key diagnostic, got {errs:?}"
        );
    }

    #[test]
    fn form_spine_reflection_mute_blackout_and_std_automation_multifile() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("spine.mz"),
            r#"
piece reflection_multifile
meter 4/4
tempo 128bpm
key A minor
form intro:2 drop:4 outro:2

harmony intro = | Am7 | G6 |
harmony drop  = | Am7 | Fmaj7 | C | G |
harmony outro = | Am7 | Am7 |
"#,
        )
        .unwrap();

        std::fs::write(
            tmp.path().join("arrangement.mz"),
            r#"
use "std/mix.mz" as mix
use "std/automation.mz" as auto

let all_secs = sections()
let drop_sec = section("drop")
let hit_pos  = at("drop", 2, 3)
let hit_named = at("drop", bar = 2, beat = 3)
let drop_chords = harmony("drop")

// Build chord pad directly from FormSpine harmony reflection!
part pad_part : Poly = seq(map(drop_chords, fn(c) => chord(c.tones, c.dur, velocity = 0.72))).shift(drop_sec.start)
part kick_part : Drums = drums { | kick: x . . . | }

bus pad_bus = [
  mix.duck(key = kick_trk, thresh = -20dB, ratio = 5.0),
  mix.dyn_eq(key = kick_trk, freq = 120Hz, max_cut = -4dB)
] -> master @ -2dB

track kick_trk = kick_part -> synth.drums() -> master @ 0dB
track pad_trk  = pad_part  -> synth.studio() -> pad_bus @ -4dB

// Existing gain automation + declarative `mute` blackout + composable `auto.blackout`!
let base_fade = curve([[0beats, -4.0dB], [32beats, -1.0dB]], "linear")
let notched = auto.blackout(base_fade, [auto.window(at("drop", 4, 4), at("outro", 1, 1))])
automate pad_trk.gain_db = notched
mute [pad_bus, pad_trk] during (at("drop", 2, 4), at("drop", 3, 1))
mute [pad_bus] during window(at("drop", 4, 4), at("outro", 1, 1), ramp = 0.08beats, floor_db = -80dB)

check len(all_secs) == 3
check drop_sec.name == "drop"
check drop_sec.start == 8beats && drop_sec.end == 24beats && drop_sec.span == 16beats
check drop_sec.bars == 4 && drop_sec.start_bar == 3 && drop_sec.end_bar == 7
check hit_pos == 14beats && hit_named == 14beats
check len(drop_chords) == 4
check drop_chords[0].symbol == "Am7" && drop_chords[0].at == 8beats && drop_chords[0].dur == 4beats
check drop_chords[0].root == 69 && len(drop_chords[0].tones) == 4
check drop_chords[1].symbol == "Fmaj7" && drop_chords[1].at == 12beats
"#,
        )
        .unwrap();

        let ws = compile_target(tmp.path())
            .expect("multi-file FormSpine reflection + mute blackout must compile");

        // All programmatic `check` assertions passed
        assert!(
            ws.check_assertions.iter().all(|a| a.passed) && ws.check_assertions.len() >= 9,
            "all FormSpine reflection check assertions must pass"
        );

        // Pad part generated from `harmony("drop")` has 4 chords starting at 8beats (drop start)
        let pad_part = ws.parts.get("pad_part").expect("pad_part exists");
        assert_eq!(pad_part.score.events.len(), 4);
        match &pad_part.score.events[0] {
            ScoreEvent::Voicing { at, dur, tones, .. } => {
                assert_eq!(*at, ScoreTick(8 * CANONICAL_PPQ));
                assert_eq!(*dur, ScoreTick(4 * CANONICAL_PPQ));
                assert_eq!(tones.len(), 4);
            }
        }

        // `mix.duck(key = kick_trk)` and `mix.dyn_eq(key = kick_trk)` both wired sidechain edges!
        let kick_out = ws
            .topology
            .devices
            .iter()
            .find(|d| d.path == "kick_trk.out")
            .unwrap();
        let sc_count = ws
            .topology
            .edges
            .iter()
            .filter(|e| e.is_sidechain && e.from == kick_out.node_id)
            .count();
        assert_eq!(
            sc_count, 2,
            "both mix.duck and mix.dyn_eq must wire sidechain edges from kick_trk.out"
        );

        // `mute` spliced `pad_bus.mute` and `pad_trk.mute` gain stages + automation curves
        let pad_bus_mute = ws
            .topology
            .devices
            .iter()
            .find(|d| d.path == "pad_bus.mute" && d.spec.type_id == "fx.gain")
            .expect("pad_bus.mute fx.gain stage must exist");
        let pad_trk_mute = ws
            .topology
            .devices
            .iter()
            .find(|d| d.path == "pad_trk.mute" && d.spec.type_id == "fx.gain")
            .expect("pad_trk.mute fx.gain stage must exist");
        let bus_mute_auto = ws
            .topology
            .automations
            .iter()
            .find(|a| a.target_node == pad_bus_mute.node_id && a.param == ParamIdx(0))
            .expect("pad_bus.mute automation segment must exist");
        // Two blackout windows on pad_bus: one at -76dB and one at -80dB
        assert!(
            bus_mute_auto
                .waypoints
                .iter()
                .any(|w| (w.1 - (-76.0)).abs() < 1e-3)
        );
        assert!(
            bus_mute_auto
                .waypoints
                .iter()
                .any(|w| (w.1 - (-80.0)).abs() < 1e-3)
        );
        assert!(
            ws.topology
                .automations
                .iter()
                .any(|a| a.target_node == pad_trk_mute.node_id && a.param == ParamIdx(0))
        );
        // Existing `automate pad_trk.gain_db = notched` still preserved on `pad_trk.out`!
        let pad_trk_out = ws
            .topology
            .devices
            .iter()
            .find(|d| d.path == "pad_trk.out")
            .unwrap();
        let pad_fader_auto = ws
            .topology
            .automations
            .iter()
            .find(|a| a.target_node == pad_trk_out.node_id && a.param == ParamIdx(0))
            .expect("composed auto.blackout curve must exist on pad_trk.out");
        assert!(
            pad_fader_auto
                .waypoints
                .iter()
                .any(|w| (w.1 - (-76.0)).abs() < 1e-3),
            "std/automation.mz blackout() must notch curve to -76dB"
        );

        // Unknown section name produces a clear compile error listing valid sections
        let bad_sec = compile_source_str(
            "bad_sec.mz",
            r#"
piece bad_sec
meter 4/4
tempo 120bpm
form intro:2 verse:4
let x = section("nonexistent")
"#,
        );
        let errs = bad_sec.expect_err("unknown section name must fail");
        assert!(
            errs.iter().any(|d| d.message.contains("nonexistent")
                && d.message.contains("intro")
                && d.message.contains("verse")),
            "expected clear unknown section error listing valid sections, got {errs:?}"
        );
    }

    #[test]
    fn delay_and_stutter_keep_the_authored_clock_through_automation() {
        let src_120 = r#"
piece beat_sync_120
tempo 120bpm
meter 4/4
form main:2
part p = score { | C4:w | C4:w | }
track t = p -> synth.studio() -> [
  fx("fx.delay",   { id: "dly_beat", time: 0.5beats, feedback: 0.3, mix: 0.4 }),
  fx("fx.delay",   { id: "dly_sec",  time: 0.35s,    feedback: 0.2, mix: 0.2 }),
  fx("fx.delay",   { id: "dly_ms",   time: 250ms,    feedback: 0.2, mix: 0.2 }),
  fx("fx.stutter", { id: "stut_beat", slice: 0.25beats, active: 1.0 }),
  fx("fx.stutter", { id: "stut_sec",  slice: 0.2s,     active: 1.0 })
] -> master @ 0dB
automate t.dly_beat.time_s in main [bars 1..2]: 0.5beats -> 0.25beats smooth
"#;
        let ws = compile_source_str("beat_sync_120.mz", src_120)
            .expect("beat-synced delay & stutter at 120bpm must compile");
        let get_param = |path: &str, pidx: ParamIdx| -> f32 {
            ws.topology
                .devices
                .iter()
                .find(|d| d.path == path)
                .unwrap_or_else(|| panic!("missing device {path}"))
                .param_values
                .iter()
                .find(|&&(p, _)| p == pidx)
                .unwrap()
                .1
        };
        for dev in &ws.topology.devices {
            if let Some(slot) = dev
                .spec
                .params
                .iter()
                .find(|p| p.domain.time == muz_types::TimePolicy::Tempo)
            {
                let expected = if dev.path.ends_with("_beat") {
                    muz_types::ParamUnit::Beats
                } else {
                    muz_types::ParamUnit::Seconds
                };
                assert_eq!(slot.domain.storage, expected);
            }
        }
        assert!((get_param("t.dly_beat", ParamIdx(0)) - 0.5).abs() < 1e-5);
        assert!((get_param("t.dly_sec", ParamIdx(0)) - 0.35).abs() < 1e-5);
        assert!((get_param("t.dly_ms", ParamIdx(0)) - 0.25).abs() < 1e-5);
        assert!((get_param("t.stut_beat", ParamIdx(1)) - 0.25).abs() < 1e-5);
        assert!((get_param("t.stut_sec", ParamIdx(1)) - 0.20).abs() < 1e-5);

        let dly_auto = ws
            .topology
            .automations
            .iter()
            .find(|a| a.node_path == "t.dly_beat.time_s")
            .expect("beat-synced delay automation must exist");
        assert!((dly_auto.from_value - 0.5).abs() < 1e-5);
        assert!((dly_auto.to_value - 0.25).abs() < 1e-5);

        // Tempo changes leave beat values alone.
        let src_128 = r#"
piece beat_sync_128
tempo 128bpm
meter 4/4
form main:1
part p = score { | C4:w | }
let dly = fx("fx.delay", { time: 0.75beats })
track t = p -> synth.studio() -> [dly] -> master
"#;
        let ws128 = compile_source_str("beat_sync_128.mz", src_128)
            .expect("beat-synced delay at 128bpm must compile");
        let beats = ws128
            .topology
            .devices
            .iter()
            .find(|d| d.spec.type_id == "fx.delay")
            .unwrap()
            .param_values
            .iter()
            .find(|&&(p, _)| p == ParamIdx(0))
            .unwrap()
            .1;
        assert_eq!(beats, 0.75);
    }

    #[test]
    fn tail_declaration_parses_seconds_millis_beats_and_preserves_tail_identifier() {
        let src_s = r#"
piece tail_sec_test
tempo 120bpm
meter 4/4
tail 3.5s
form main:1
let tail = 0.65s
part p = score { | C4:w | }
track t = p -> synth.studio({ release: tail }) -> master
"#;
        let ws = compile_source_str("tail_sec_test.mz", src_s)
            .expect("top-level `tail 3.5s` plus local `let tail` must compile");
        assert!(
            (ws.topology.spine.tail_s.expect("tail_s set") - 3.5).abs() < 1e-6,
            "got {:?}",
            ws.topology.spine.tail_s
        );

        let src_ms = r#"
piece tail_ms_test
tempo 120bpm
meter 4/4
tail 4500ms
form main:1
part p = score { | C4:w | }
track t = p -> synth.studio() -> master
"#;
        let ws_ms =
            compile_source_str("tail_ms_test.mz", src_ms).expect("`tail 4500ms` must compile");
        assert!((ws_ms.topology.spine.tail_s.unwrap() - 4.5).abs() < 1e-6);

        let src_beats = r#"
piece tail_beats_test
tempo 120bpm
meter 4/4
tail 4beats
form main:1
part p = score { | C4:w | }
track t = p -> synth.studio() -> master
"#;
        let ws_b = compile_source_str("tail_beats_test.mz", src_beats)
            .expect("`tail 4beats` must compile");
        // 4 beats at 120bpm = 2.0s
        assert!((ws_b.topology.spine.tail_s.unwrap() - 2.0).abs() < 1e-6);
    }

    const RC_EVAL_SRC: &str = r#"
piece eval_perf_test
tempo 120bpm
meter 4/4
form main:4
let big_table = map(range(200), fn(i) => { idx: i, pitch: 48 + (i % 24), vel: 0.7 })
let chords = map(range(60), fn(i) => { at: i * 0.5, frets: [0, 2, 2, 0, 0, 0] })
let resolved = map(range(len(big_table)), fn(i) => {
  let cur = big_table[i]
  let limit = fold(chords, 999.0, fn(acc, ch) => if ch.at > cur.idx * 0.1 { min(acc, ch.at) } else { acc })
  { at: i * 0.05beats, dur: 0.05beats, pitch: cur.pitch, velocity: cur.vel, tag: if limit < 500.0 { "c" } else { "o" } }
})
part p : Poly = from_notes(resolved, 16beats)
track t = p -> synth.studio() -> master
"#;

    #[test]
    fn rc_value_eval_handles_nested_map_fold_over_large_lists_without_quadratic_cloning() {
        let ws = compile_source_str("eval_perf_test.mz", RC_EVAL_SRC)
            .expect("nested map/fold over large captured lists must compile");
        assert_eq!(ws.parts["p"].score.events.len(), 200);
    }

    /// Wall-clock bounds. They depend on the machine and its load, so they run only when
    /// asked for: `cargo test -p muz-score -- --ignored`, on an idle machine.
    #[allow(non_snake_case)]
    mod X_cli_timing {
        use super::*;

        #[test]
        #[ignore = "wall-clock bound: run with --ignored on an idle machine"]
        fn X_cli_rc_value_eval_of_nested_map_fold_takes_under_3_s() {
            let t0 = std::time::Instant::now();
            compile_source_str("eval_perf_test.mz", RC_EVAL_SRC).expect("compiles");
            let elapsed = t0.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(3),
                "Rc-backed Value evaluation must stay fast (took {elapsed:?})"
            );
        }
    }

    #[test]
    fn json_encode_part_lyrics_and_plugin_options_compile_cleanly() {
        let src = r#"
piece clap_vocal_test
tempo 120bpm
meter 4/4
form verse:2

part lead in verse : Vocal(voice = "singer", mode = Melody) {
  score {
    | d4:q e4:q f#4:q( g4:q) | a4:h r:h |
  }
  lyrics "o- pen sky ~ | home"
}

part drum_key in verse : Drums {
  drums {
    kick: x... .... .... ....
  }
}

let extracted = part_lyrics(lead)
check extracted == "open sky ~ home"

let payload = json_encode({
  version: 1,
  lyrics: extracted,
  body: { female: 0.25, child: 0.0 },
  flag: true,
  items: [1, 2, 3],
  nothing: null
})

track kick = drum_key -> synth.drums() -> master
track vox = lead -> clap("synth_alias", {
  state_nih_json: payload,
  offline: true,
  bend_range: { up: 2, down: 2 },
  keyswitch_mode: "latched",
  legato_notes: true,
  sidechain: kick @ -6dB,
  params: {
    p100: 0.42,
    Breath: 0.65,
    Restart: true
  }
}) -> master

automate vox.synth_alias.Bright in verse [bars 1..2]: 0.2 -> 0.8 smooth
"#;
        let ws = compile_source_str("clap_vocal_test.mz", src).expect(
            "json_encode, part_lyrics, extended plugin options, and external automate must compile",
        );
        let vox_dev = ws
            .topology
            .devices
            .iter()
            .find(|d| d.plugin_bundle_id.as_deref() == Some("synth_alias"))
            .expect("hosted plugin device present");
        assert_eq!(vox_dev.spec.sidechain_in_channels, 2);
        let extra = vox_dev.extra.as_ref().expect("extra present");
        assert!(extra.offline_render);
        assert!(extra.plugin_legato_notes);
        assert_eq!(extra.plugin_bend_range, Some((2.0, 2.0)));
        assert_eq!(extra.plugin_keyswitch_mode.as_deref(), Some("latched"));
        assert_eq!(extra.clap_param_values, vec![(100, 0.42)]);
        assert!(
            extra
                .plugin_named_params
                .contains(&("Breath".to_owned(), 0.65))
        );
        assert!(
            extra
                .plugin_named_params
                .contains(&("Restart".to_owned(), 1.0))
        );
        let json_str = extra
            .plugin_state_nih_json
            .as_deref()
            .expect("state_nih_json set");
        let parsed: serde_json::Value = serde_json::from_str(json_str).expect("valid JSON");
        assert_eq!(parsed["lyrics"], "open sky ~ home");
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["body"]["female"], 0.25);
        assert_eq!(parsed["flag"], true);
        assert!(parsed["nothing"].is_null());

        let auto = ws
            .topology
            .automations
            .iter()
            .find(|a| a.target_node == vox_dev.node_id)
            .expect("external automation recorded");
        assert_eq!(auto.param, muz_types::UNRESOLVED_EXTERNAL_PARAM);
        assert_eq!(auto.node_path, "vox.synth_alias.Bright");
    }

    #[test]
    fn extract_part_lyrics_handles_hyphens_melismas_punctuation_and_non_sung() {
        use crate::eval::{PatternNote, PatternVal, extract_part_lyrics};
        use muz_types::CANONICAL_PPQ;
        let mk = |at: i64, lyric: &str, slur: bool, ks: Option<u8>| PatternNote {
            calls: Default::default(),
            source: None,
            at_ticks: at * CANONICAL_PPQ,
            dur_ticks: CANONICAL_PPQ,
            pitch: PitchSpec::Midi(60.0),
            velocity: 0.8,
            gate: 0.9,
            vocal: crate::VocalNoteMeta {
                lyric: (!lyric.is_empty()).then(|| lyric.to_owned()),
                ..Default::default()
            },
            tags: Vec::new(),
            articulation: String::new(),
            articulation_span: None,
            glide_s: 0.0,
            slur,
            tie: false,
            express: BTreeMap::new(),
            meta: BTreeMap::new(),
            cc: Vec::new(),
            bend: None,
            ks,
            voicing_group: (at + 1) as u64,
            scope: None,
        };
        let pat = PatternVal {
            notes: vec![
                mk(0, "don't,", false, None),
                mk(1, "ev-", false, None),
                mk(2, "er-", false, None),
                mk(3, "y!", false, None),
                mk(4, "", true, None),
                mk(5, "~", false, None),
                mk(6, "", false, Some(24)),
                mk(7, "", false, None),
                mk(8, "far-", false, None),
                mk(9, "-ther", false, None),
                mk(10, "a-way.", false, None),
            ],
            span_ticks: 11 * CANONICAL_PPQ,
            gestures: Vec::new(),
            modifiers: Vec::new(),
            scopes: Vec::new(),
            notation: Default::default(),
        };
        assert_eq!(extract_part_lyrics(&pat), "don't every ~ ~ farther away");
    }
}
