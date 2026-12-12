//! Integration tests covering score-level friction fixes:
//! 1. Simultaneous same-pitch notes with differing durations preserve both durations in `PartScore`.
//! 2. Chord-degree (`^n_o`) octave-window and closest-voicing folding across changing chords.
//! 3. Part-wide default `with` clauses, mute/ghost tags, and modifier `except`/`only` filters.
//! 4. Onset-aligned `~>` glides, non-linear `tempo ramp(...)` curve laws, and section `[spill]`/`[pickup]`.
//! 5. `perf_meta::articulation_effect` alignment for `pizz`/`pizzicato` and `marcato`.
#![allow(non_snake_case)]

use muz_score::{
    PerformModifier, PitchSpec, ScoreEvent, SwingAnchor, articulation_effect, compile_source_str,
    compile_target,
};
use muz_types::{CANONICAL_PPQ, DiagnosticSeverity};

fn compile_ok(src: &str) -> muz_score::CompiledWorkspace {
    compile_source_str("test.mz", src).unwrap_or_else(|diags| panic!("compile failed: {diags:#?}"))
}

fn part_midi_pitches_by_bar(ws: &muz_score::CompiledWorkspace, part_id: &str) -> Vec<Vec<i32>> {
    let bar_ticks = 4 * CANONICAL_PPQ;
    let mut by_bar: std::collections::BTreeMap<i64, Vec<i32>> = std::collections::BTreeMap::new();
    for ev in &ws.parts[part_id].score.events {
        let ScoreEvent::Voicing { at, tones, .. } = ev;
        let bar = at.0 / bar_ticks;
        for t in tones {
            if let PitchSpec::Midi(m) = t.pitch {
                by_bar.entry(bar).or_default().push(m.round() as i32);
            }
        }
    }
    by_bar
        .into_values()
        .map(|mut v| {
            v.sort();
            v
        })
        .collect()
}

#[test]
fn poly_same_pitch_different_durations_keep_distinct_voicing_durations() {
    // Stacking a chord with a derived octave doubling that shares voicing_group
    // must NOT merge different durations into one voicing and truncate the longer note.
    let src = r#"
piece poly_dur
meter 4/4
tempo 120bpm
form a:1
let base = score { | [c4 e4 g4]:w | }
let short_dbl = base.filter_notes(fn(n) => n.pitch == C4).map_notes(fn(n) => { dur: 1beats })
part keys in a : Poly = stack([short_dbl, base])
"#;
    let ws = compile_ok(src);
    let c4_durs: Vec<i64> = ws.parts["keys"]
        .score
        .events
        .iter()
        .flat_map(|ev| {
            let ScoreEvent::Voicing { dur, tones, .. } = ev;
            tones.iter().filter_map(move |t| match t.pitch {
                PitchSpec::Midi(m) if (m - 60.0).abs() < 1e-6 => Some(dur.0),
                _ => None,
            })
        })
        .collect();
    assert!(
        c4_durs.contains(&(4 * CANONICAL_PPQ)),
        "expected whole-note C4 sustain preserved in PartScore, got durations: {c4_durs:?}"
    );
    assert!(
        c4_durs.contains(&CANONICAL_PPQ),
        "expected quarter-note C4 preserved in PartScore, got durations: {c4_durs:?}"
    );
}

#[test]
fn degree_notation_octave_window_folds_across_changing_roots() {
    let src = r#"
piece deg_win
meter 4/4
tempo 120bpm
key C major
form a:4
harmony a { | Cmaj7 | Fmaj7 | Am7 | G7 | }
part pad_method in a : Poly = score { | [^1_4 ^3_4 ^5_4 ^7_4]:w | * 4 }.in_range(C4, B4)
part pad_clause in a : Poly {
  voicing window(C4, B4)
  score { | [^1_4 ^3_4 ^5_4 ^7_4]:w | * 4 }
}
"#;
    let ws = compile_ok(src);
    let expected = vec![
        vec![60, 64, 67, 71], // Cmaj7: C4 E4 G4 B4
        vec![60, 64, 65, 69], // Fmaj7 folded into [60, 71]: C4 E4 F4 A4
        vec![60, 64, 67, 69], // Am7 folded into [60, 71]: C4 E4 G4 A4
        vec![62, 65, 67, 71], // G7 folded into [60, 71]: D4 F4 G4 B4
    ];
    assert_eq!(part_midi_pitches_by_bar(&ws, "pad_method"), expected);
    assert_eq!(part_midi_pitches_by_bar(&ws, "pad_clause"), expected);
}

#[test]
fn degree_notation_closest_voicing_minimizes_leaps_and_std_helpers_work() {
    let src = r#"
piece deg_closest
use "std/voicings.mz" as v
meter 4/4
tempo 120bpm
key C major
form a:4
harmony a { | Cmaj7 | Am7 | Fmaj7 | G7 | }
let raw = score { | [^1_4 ^3_4 ^5_4]:w | * 4 }
part close_part in a : Poly = v.closest_voicing(raw, center = C4, low = G3, high = G4)
part win_part in a : Poly = v.fold_window(raw, low = C4, high = B4)
part clause_close in a : Poly {
  voicing closest(C4, G3, G4)
  score { | [^1_4 ^3_4 ^5_4]:w | * 4 }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("deg_closest.mz");
    std::fs::write(&file, src).unwrap();
    let ws = compile_target(&file).unwrap_or_else(|d| panic!("{d:#?}"));

    let close_bars = part_midi_pitches_by_bar(&ws, "close_part");
    assert_eq!(close_bars.len(), 4);
    for bar in &close_bars {
        for &p in bar {
            assert!(
                (55..=67).contains(&p),
                "closest voicing pitch {p} escaped [G3=55, G4=67]: {close_bars:?}"
            );
        }
    }
    assert_eq!(close_bars, part_midi_pitches_by_bar(&ws, "clause_close"));

    let win_bars = part_midi_pitches_by_bar(&ws, "win_part");
    for bar in &win_bars {
        for &p in bar {
            assert!(
                (60..=71).contains(&p),
                "fold_window pitch {p} escaped [60, 71]: {win_bars:?}"
            );
        }
    }
}

#[test]
fn part_wide_default_with_clause_inherits_across_sections_without_duplicate_warning() {
    let src = r#"
piece defaults
meter 4/4
tempo 120bpm
form verse:1 chorus:1
part gtr : Poly with gate(80%), humanize(time = 4ms)
part gtr in verse : Poly {
  score { | c4:q d4:q e4:q f4:q | }
}
part gtr in chorus : Poly {
  score { | g4:q a4:q b4:q c5:q | }
}
part keys : Poly {
  with gate(75%)
}
part keys in verse : Poly = score { | c4:w | }
part keys in chorus : Poly = score { | g4:w | }
track t1 = gtr -> synth.studio() -> master
track t2 = keys -> synth.studio() -> master
"#;
    let ws = compile_ok(src);
    let dup_warnings: Vec<_> = ws
        .warnings
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Warning && d.code == "W0316")
        .collect();
    assert!(
        dup_warnings.is_empty(),
        "part-wide default `with` must not emit W0316 duplicate placement: {dup_warnings:?}"
    );
    let gtr_mods: Vec<_> = ws.parts["gtr"].performance.all_modifiers().collect();
    assert!(
        gtr_mods
            .iter()
            .any(|m| matches!(m, PerformModifier::Gate { ratio } if (*ratio - 0.80).abs() < 1e-6)),
        "expected part-wide gate(80%) on gtr, got: {gtr_mods:?}"
    );
    let keys_mods: Vec<_> = ws.parts["keys"].performance.all_modifiers().collect();
    assert!(
        keys_mods
            .iter()
            .any(|m| matches!(m, PerformModifier::Gate { ratio } if (*ratio - 0.75).abs() < 1e-6)),
        "expected part-wide block `with gate(75%)` on keys, got: {keys_mods:?}"
    );
}

#[test]
fn mute_and_ghost_tags_and_modifier_filter_lowering() {
    let src = r#"
piece tags_and_filters
meter 4/4
tempo 120bpm
form a:1
part gtr in a : Poly {
  score { | c4:q [:x]:q e4:q [:x]:q | }
  with gate(50%, except = ["mute", "ghost"]), swing(62%, grid = 0.5beats, anchor = "section", phase = 0.5beats)
}
part kit in a : Drums {
  drums {
    snare: x g x g
  }
  with exempt(gate(60%), "ghost")
}
"#;
    let ws = compile_ok(src);
    let gtr_meta = &ws.parts["gtr"].performance.tone_meta;
    let mute_count = gtr_meta
        .values()
        .filter(|m| m.tags.iter().any(|t| t == "mute"))
        .count();
    assert_eq!(mute_count, 2, "expected both [:x] mutes tagged `mute`");

    let gtr_mods: Vec<_> = ws.parts["gtr"].performance.all_modifiers().collect();
    assert!(gtr_mods.iter().any(|m| matches!(
        m,
        PerformModifier::Filtered { modifier, except, .. }
            if matches!(modifier.as_ref(), PerformModifier::Gate { .. })
            && except == &vec!["mute".to_owned(), "ghost".to_owned()]
    )));
    assert!(gtr_mods.iter().any(|m| matches!(
        m,
        PerformModifier::Swing {
            anchor: SwingAnchor::Section,
            phase_beats,
            ..
        } if (*phase_beats - 0.5).abs() < 1e-9
    )));

    let kit_meta = &ws.parts["kit"].performance.tone_meta;
    let ghost_count = kit_meta
        .values()
        .filter(|m| m.tags.iter().any(|t| t == "ghost"))
        .count();
    assert_eq!(ghost_count, 2, "expected both `g` drum hits tagged `ghost`");
}

#[test]
fn onset_aligned_glide_keeps_target_at_written_onset() {
    let src = r#"
piece glide_align
meter 4/4
tempo 120bpm
form a:1
part split_p in a : Poly {
  score { | e4~>f#4:h@glide(38ms) r:h | }
}
part onset_op in a : Poly {
  score { | e4~>>f#4:h@glide(38ms) r:h | }
}
part onset_ann in a : Poly {
  score { | e4~>f#4:h@glide(38ms, align = onset) r:h | }
}
"#;
    let ws = compile_ok(src);

    // Default `~>` splits the half note in half (pre = 1 beat, target starts at beat 1).
    let split_events = &ws.parts["split_p"].score.events;
    assert_eq!(split_events.len(), 2);
    let ScoreEvent::Voicing { at: split_at, .. } = &split_events[1];
    assert_eq!(split_at.0, CANONICAL_PPQ);

    // Onset-aligned `~>>` and `@glide(38ms, align = onset)` start the glide immediately at
    // tick 0 (+1 tick tie anchor) and hold the target for the full written half note.
    for name in ["onset_op", "onset_ann"] {
        let evs = &ws.parts[name].score.events;
        assert_eq!(evs.len(), 2, "{name}");
        let ScoreEvent::Voicing {
            at: at0, dur: dur0, ..
        } = &evs[0];
        let ScoreEvent::Voicing {
            at: at1,
            dur: dur1,
            tones: tones1,
            ..
        } = &evs[1];
        assert_eq!(at0.0, 0, "{name}");
        assert_eq!(dur0.0, 1, "{name}");
        assert_eq!(at1.0, 1, "{name}");
        assert_eq!(dur1.0, 2 * CANONICAL_PPQ - 1, "{name}");
        let tf = tones1[0]
            .tie_from
            .expect("onset glide must tie from predecessor");
        assert!((tf.glide.0 - 0.038).abs() < 1e-6, "{name}");
    }
}

#[test]
fn tempo_ramp_curve_laws_shape_midpoint_timing() {
    let measure_half_s = |law: &str| -> f64 {
        let src = format!(
            "piece ramp_law\nmeter 4/4\ntempo ramp(120bpm -> 60bpm, {law})\nform a:2\n\
             part p in a : Poly {{ score {{ | c4:w | c4:w | }} }}\n"
        );
        let ws = compile_ok(&src);
        let mid = muz_types::ScoreTick(4 * CANONICAL_PPQ);
        ws.topology.spine.ticks_to_seconds(mid).0
    };
    let t_lin = measure_half_s("linear");
    let t_exp = measure_half_s("exp");
    let t_in = measure_half_s("ease_in");
    let t_out = measure_half_s("ease_out");
    let t_in_out = measure_half_s("ease_in_out");
    let t_log = measure_half_s("log");

    // In a decelerating ramp (120 -> 60 BPM):
    // - `ease_in` stays faster (closer to 120 BPM) during the first half -> SHORTER elapsed time!
    // - `ease_out` slows down early (closer to 60 BPM) -> LONGER elapsed time!
    // - `exp` is lower than arithmetic mean in the middle -> slightly LONGER than linear!
    assert!(
        t_in < t_lin,
        "ease_in ({t_in:.4}s) should reach midpoint faster than linear ({t_lin:.4}s)"
    );
    assert!(
        t_out > t_lin,
        "ease_out ({t_out:.4}s) should reach midpoint slower than linear ({t_lin:.4}s)"
    );
    assert!(
        t_exp > t_lin,
        "exp ({t_exp:.4}s) should be slower than linear ({t_lin:.4}s) on decelerating ramp"
    );
    assert!(
        t_log > t_lin,
        "log ({t_log:.4}s) should slow down earlier than linear ({t_lin:.4}s)"
    );
    assert!(
        (t_in_out - t_lin).abs() < 0.15,
        "ease_in_out ({t_in_out:.4}s) should stay symmetric near linear ({t_lin:.4}s)"
    );

    // Also verify keyword syntax `curve = "exp"` on a section override.
    let src_override = r#"
piece ramp_kw
meter 4/4
tempo 120bpm, b: ramp(120bpm -> 80bpm, curve = "exp")
form a:1 b:2
part p in a : Poly { score { | c4:w | } }
"#;
    let ws = compile_ok(src_override);
    let b_sec = &ws.topology.spine.sections[1];
    match &b_sec.tempo {
        muz_types::TempoCurve::PiecewisePoints(pts) => {
            assert!(pts.len() >= 33, "expected sampled exp ramp points");
            let mid_bpm = pts[pts.len() / 2].1;
            let geom = (120.0_f64 * 80.0).sqrt();
            assert!(
                (mid_bpm - geom).abs() < 0.2,
                "expected exp midpoint ~{geom:.2} bpm, got {mid_bpm:.2}"
            );
        }
        other => panic!("expected PiecewisePoints, got {other:?}"),
    }
}

#[test]
fn section_boundary_spill_and_pickup_cross_section_cleanly() {
    let src = r#"
piece spill_test
meter 4/4
tempo 120bpm
key C major
form verse:1 chorus:1
harmony verse { | C | }
harmony chorus { | G | }
let phrase = score { | ^1_4:w | ^1_4:q r:q r:h | }
part lead in verse [spill] : Poly = phrase
part reply in chorus [pickup = 1beats] : Poly = score { | c5:q d5:w | }
"#;
    let ws = compile_ok(src);
    let errors: Vec<_> = ws
        .warnings
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "expected zero errors with [spill]/[pickup]: {errors:#?}"
    );

    // `lead` placed in verse (0..4beats) spills its 2nd note to beat 4 (in chorus), where
    // `^1_4` resolves against chorus's `G` chord (G4 = 67)!
    let lead_evs = &ws.parts["lead"].score.events;
    assert_eq!(lead_evs.len(), 2);
    let ScoreEvent::Voicing {
        at: at0, tones: t0, ..
    } = &lead_evs[0];
    let ScoreEvent::Voicing {
        at: at1, tones: t1, ..
    } = &lead_evs[1];
    assert_eq!(at0.0, 0);
    assert_eq!(t0[0].pitch, PitchSpec::Midi(60.0)); // C4 in verse
    assert_eq!(at1.0, 4 * CANONICAL_PPQ);
    assert_eq!(t1[0].pitch, PitchSpec::Midi(67.0)); // G4 in chorus!

    // `reply` placed in chorus (4..8beats) with `[pickup = 1beats]` starts at beat 3!
    let reply_evs = &ws.parts["reply"].score.events;
    assert_eq!(reply_evs.len(), 2);
    let ScoreEvent::Voicing { at: r0, .. } = &reply_evs[0];
    let ScoreEvent::Voicing { at: r1, .. } = &reply_evs[1];
    assert_eq!(r0.0, 3 * CANONICAL_PPQ);
    assert_eq!(r1.0, 4 * CANONICAL_PPQ);

    // Bounded `[spill = 1beats]` rejects a note starting past beat 5 with E0365.
    let too_far = r#"
piece spill_bound
meter 4/4
tempo 120bpm
form verse:1 chorus:1
part lead in verse [spill = 1beats] : Poly = seq([note(C4, 4beats), note(D4, 1beats), note(E4, 1beats)])
"#;
    let diags = compile_source_str("spill_bound.mz", too_far).unwrap_err();
    assert!(
        diags.iter().any(|d| d.code == "E0365"),
        "expected E0365 when exceeding bounded spill, got: {diags:#?}"
    );
}

#[test]
fn articulation_effect_aligns_pizz_and_marcato_with_string_tuning() {
    let (pizz_gate, pizz_vel, _) = articulation_effect("pizz");
    assert!((pizz_gate - 0.90).abs() < 1e-6);
    assert!((pizz_vel - 0.95).abs() < 1e-6);
    assert_eq!(
        articulation_effect("pizzicato"),
        articulation_effect("pizz")
    );

    let (marc_gate, marc_vel, _) = articulation_effect("marcato");
    assert!((marc_gate - 0.84).abs() < 1e-6);
    assert!((marc_vel - 1.12).abs() < 1e-6);
}
