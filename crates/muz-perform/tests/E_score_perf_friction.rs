//! Performance-layer tests for score/perform friction fixes:
//! 1. Simultaneous same-pitch notes in `Poly` parts preserve the longer sustain (and emit opt-outable W0371 when distinct voices stay independent).
//! 2. Part-wide default `with` clauses execute across sections.
//! 3. Modifier note-class exemptions (`except = ["mute", "ghost"]`, `exempt(...)`, `only(...)`).
//! 4. Stacked `vibrato` warning (`W0370`) on overlapping targets (and silence on disjoint targets).
//! 5. `swing` `anchor` (`bar` vs `section` vs `beat`) and `phase` in odd meter (`7/8`), plus onset-aligned `~>>` / `@glide(..., align = onset)` gesture lowering.
#![allow(non_snake_case)]

use muz_perform::{
    PerformWarning, StringFamilyId, StringPlanTarget, lower_part_performed,
    lower_part_performed_for, lower_performed_to_gestures, performance_diagnostics,
};
use muz_score::{compile_source_str, compile_target};
use muz_types::{GestureKind, ParamIdx, StringLaneTarget};

fn compile_ok(src: &str) -> muz_score::CompiledWorkspace {
    compile_source_str("test.mz", src).unwrap_or_else(|diags| panic!("compile failed: {diags:#?}"))
}

#[test]
fn poly_same_pitch_overlap_preserves_longer_sustain_and_handles_opt_out() {
    // Plain doubled unison: whole-note chord + quarter-note octave doubling sharing C4.
    let src = r#"
piece poly_sustain
meter 4/4
tempo 120bpm
form a:1
let pad = score { | [c4 e4 g4]:w@mf | }
let dbl = score { | [c4 c5]:q@ff r:q r:h | }
part keys in a : Poly = stack([dbl, pad])
"#;
    let ws = compile_ok(src);
    let perf = lower_part_performed(
        &ws.parts["keys"].score,
        Some(&ws.parts["keys"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    let c4s: Vec<_> = perf
        .tones
        .iter()
        .filter(|t| (t.pitch_midi - 60.0).abs() < 1e-6)
        .collect();
    assert_eq!(
        c4s.len(),
        1,
        "shorter duplicate C4 should be absorbed so no early NoteOff truncates the sustain: {c4s:#?}"
    );
    // Whole note at 120 BPM = 2.0 s * DEFAULT_GATE (0.92) = 1.84 s.
    assert!(
        c4s[0].release.0 > 1.5,
        "longer C4 sustain must be preserved, got release = {:.3}s",
        c4s[0].release.0
    );
    assert!(
        c4s[0].velocity > 0.85,
        "absorbed unison should keep the louder velocity, got {}",
        c4s[0].velocity
    );
    assert!(
        perf.warnings.is_empty(),
        "cleanly absorbed plain unison should emit no warnings: {:?}",
        perf.warnings
    );

    // Distinct articulations on same pitch with differing durations stay independent and warn W0371.
    let distinct = r#"
piece poly_distinct
meter 4/4
tempo 120bpm
form a:1
let a = score { | c4:w@tenuto | }
let b = score { | c4:q@staccato r:q r:h | }
part keys in a : Poly = stack([a, b])
"#;
    let ws_d = compile_ok(distinct);
    let perf_d = lower_part_performed(
        &ws_d.parts["keys"].score,
        Some(&ws_d.parts["keys"].performance),
        &ws_d.topology.spine,
    )
    .unwrap();
    assert_eq!(
        perf_d.tones.len(),
        2,
        "distinct articulations stay independent"
    );
    assert!(
        perf_d
            .warnings
            .iter()
            .any(|w| matches!(w.cause(), PerformWarning::SamePitchOverlap { .. })),
        "expected W0371 SamePitchOverlap warning: {:?}",
        perf_d.warnings
    );
    let diags = performance_diagnostics(&ws_d);
    assert!(diags.iter().any(|d| d.code == "W0371"));

    // Opt-out via `"allow_overlap"` keeps both voices independent with zero W0371 warning.
    let opted_out = r#"
piece poly_opt_out
meter 4/4
tempo 120bpm
form a:1
let a = score { | c4:w@tenuto | }
let b = score { | c4:q@staccato r:q r:h | }.tag("allow_overlap")
part keys in a : Poly = stack([a, b])
"#;
    let ws_o = compile_ok(opted_out);
    let perf_o = lower_part_performed(
        &ws_o.parts["keys"].score,
        Some(&ws_o.parts["keys"].performance),
        &ws_o.topology.spine,
    )
    .unwrap();
    assert_eq!(perf_o.tones.len(), 2);
    assert!(
        !perf_o
            .warnings
            .iter()
            .any(|w| matches!(w.cause(), PerformWarning::SamePitchOverlap { .. })),
        "allow_overlap tag must silence W0371: {:?}",
        perf_o.warnings
    );
}

#[test]
fn part_wide_default_with_and_note_class_exemptions_work_in_perform() {
    let src = r#"
piece exemptions
use "std/perform.mz" as perf
meter 4/4
tempo 120bpm
form verse:1 chorus:1
part gtr : Poly with perf.gate_pitched(50%)
part gtr in verse : Poly {
  score { | c4:q [:x]:q e4:q r:q | }
}
part gtr in chorus : Poly {
  score { | g4:q [:x]:q r:h | }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("exemptions.mz");
    std::fs::write(&file, src).unwrap();
    let ws = compile_target(&file).unwrap_or_else(|d| panic!("{d:#?}"));
    let performed = lower_part_performed(
        &ws.parts["gtr"].score,
        Some(&ws.parts["gtr"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    assert_eq!(performed.tones.len(), 5);
    for t in &performed.tones {
        let dur = t.release.0 - t.onset.0;
        let is_mute = performed
            .tone_meta
            .get(&t.tone_id)
            .is_some_and(|m| m.tags.iter().any(|tag| tag == "mute"));
        if is_mute {
            // Unscaled mute gate: 0.5 s * 0.15 = 0.075 s!
            assert!(
                (dur - 0.075).abs() < 1e-4,
                "mute note should be exempted from gate(50%), got dur = {dur:.4}s"
            );
        } else {
            // Pitched quarter note scaled by gate(50%): 0.5 s * 0.50 = 0.25 s!
            assert!(
                (dur - 0.25).abs() < 1e-4,
                "pitched note across both sections should inherit gate(50%), got dur = {dur:.4}s"
            );
        }
    }
}

#[test]
fn stacked_vibrato_warns_w0370_on_overlap_and_is_silent_on_disjoint_classes() {
    // 1. Two vibrato modifiers in the same clause.
    let dup_clause = r#"
piece vib_dup
meter 4/4
tempo 120bpm
form a:1
part lead in a : Poly {
  score { | c4:h d4:h | }
  with vibrato(rate = 5Hz, depth = 20c), vibrato(rate = 6Hz, depth = 30c)
}
"#;
    let ws = compile_ok(dup_clause);
    let diags = performance_diagnostics(&ws);
    assert!(
        diags.iter().any(|d| d.code == "W0370"),
        "expected W0370 for duplicate vibrato in same clause, got: {diags:#?}"
    );

    // 2. Part-wide default vibrato + section vibrato targeting the same notes.
    let inherited_dup = r#"
piece vib_inherit
meter 4/4
tempo 120bpm
form a:1 b:1
part lead : Poly with vibrato(rate = 5Hz, depth = 20c)
part lead in a : Poly {
  score { | c4:w | }
  with vibrato(rate = 6Hz, depth = 30c)
}
part lead in b : Poly {
  score { | d4:w | }
}
"#;
    let ws2 = compile_ok(inherited_dup);
    let diags2 = performance_diagnostics(&ws2);
    assert!(
        diags2.iter().any(|d| d.code == "W0370"),
        "expected W0370 when part-wide and section vibrato stack, got: {diags2:#?}"
    );

    // 3. Disjoint `only` filters -> zero overlap, zero W0370!
    let disjoint = r#"
piece vib_disjoint
meter 4/4
tempo 120bpm
form a:1
let lo = score { | c4:h r:h | }.tag("slow_vib")
let hi = score { | r:h g4:h | }.tag("fast_vib")
part lead : Poly with vibrato(rate = 4.5Hz, depth = 15c, only = "slow_vib"), vibrato(rate = 6.5Hz, depth = 35c, only = "fast_vib")
part lead in a : Poly = stack([lo, hi])
"#;
    let ws3 = compile_ok(disjoint);
    let diags3 = performance_diagnostics(&ws3);
    assert!(
        !diags3.iter().any(|d| d.code == "W0370"),
        "disjoint vibrato targets must not warn W0370: {diags3:#?}"
    );
}

#[test]
fn swing_anchor_and_phase_handle_odd_meter_7_8() {
    // Two bars of 7/8 (each bar = 7 eighth notes = 3.5 beats; at 120 BPM, 1 eighth = 0.25 s).
    // With swing(66%, grid = 0.5beats): swung eighth moves by (0.66 - 0.50) * 0.5 s = +0.08 s.
    let onsets_for = |swing_expr: &str| -> Vec<f64> {
        let src = format!(
            "piece odd_swing\nmeter 7/8\ntempo 120bpm\nform a:2\n\
             part lead in a : Poly {{\n\
               score {{ | c4:e d4:e e4:e f4:e g4:e a4:e b4:e | c4:e d4:e e4:e f4:e g4:e a4:e b4:e | }}\n\
               with {swing_expr}\n\
             }}\n"
        );
        let ws = compile_ok(&src);
        let perf = lower_part_performed(
            &ws.parts["lead"].score,
            Some(&ws.parts["lead"].performance),
            &ws.topology.spine,
        )
        .unwrap();
        perf.tones.iter().map(|t| t.onset.0).collect()
    };

    let bar_onsets = onsets_for("swing(66%, grid = 0.5beats, anchor = \"bar\")");
    let sec_onsets = onsets_for("swing(66%, grid = 0.5beats, anchor = \"section\")");
    let beat_onsets = onsets_for("swing(66%, grid = 0.5beats, anchor = \"beat\")");
    let phased_onsets =
        onsets_for("swing(66%, grid = 0.5beats, anchor = \"bar\", phase = 0.5beats)");

    assert_eq!(bar_onsets.len(), 14);
    // Bar 2 starts at eighth index 7 (written time = 7 * 0.25 = 1.75 s).
    // - `anchor = "bar"` resets at bar 2: index 7 is straight (1.75 s), index 8 is swung (2.08 s).
    assert!(
        (bar_onsets[7] - 1.75).abs() < 1e-4,
        "bar[7] = {}",
        bar_onsets[7]
    );
    assert!(
        (bar_onsets[8] - 2.08).abs() < 1e-4,
        "bar[8] = {}",
        bar_onsets[8]
    );

    // - `anchor = "section"` is continuous across the 7/8 barline:
    //   index 7 (odd eighth in section) IS swung (1.83 s), index 8 (even) is straight (2.00 s)!
    assert!(
        (sec_onsets[7] - 1.83).abs() < 1e-4,
        "sec[7] = {}",
        sec_onsets[7]
    );
    assert!(
        (sec_onsets[8] - 2.00).abs() < 1e-4,
        "sec[8] = {}",
        sec_onsets[8]
    );

    // - `anchor = "beat"` matches section on section starting at tick 0.
    assert!((beat_onsets[7] - 1.83).abs() < 1e-4);

    // - `phase = 0.5beats` flips which eighths are off-beat in bar 1:
    //   index 0 (0.00 s) is now swung (+0.08 s -> 0.08 s), index 1 (0.25 s) is straight (0.25 s)!
    assert!(
        (phased_onsets[0] - 0.08).abs() < 1e-4,
        "phased[0] = {}",
        phased_onsets[0]
    );
    assert!(
        (phased_onsets[1] - 0.25).abs() < 1e-4,
        "phased[1] = {}",
        phased_onsets[1]
    );
}

#[test]
fn onset_aligned_glide_emits_note_glide_at_written_onset_frame() {
    let src = r#"
piece onset_glide_perf
meter 4/4
tempo 120bpm
form a:1
part lead in a : Poly {
  score { | r:q e4~>>f#4:h@glide(40ms) r:q | }
}
"#;
    let ws = compile_ok(src);
    let perf = lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    let sr = 48_000u32;
    let gestures = lower_performed_to_gestures(&perf, &[], None, &ws.topology.spine, sr, 0, sr * 2);
    // Beat 1 at 120 BPM = 0.5 s = 24,000 samples.
    let on = gestures
        .iter()
        .find(|g| matches!(g.kind, GestureKind::NoteOn { pitch_midi, .. } if (pitch_midi - 64.0).abs() < 1e-6))
        .expect("NoteOn(e4)");
    let glide = gestures
        .iter()
        .find(|g| matches!(g.kind, GestureKind::NoteGlide { target_pitch_midi, .. } if (target_pitch_midi - 66.0).abs() < 1e-6))
        .expect("NoteGlide(f#4)");
    assert_eq!(on.sample_offset, 24_000);
    assert_eq!(
        glide.sample_offset, 24_000,
        "onset-aligned glide must start at exact written onset frame"
    );
    if let GestureKind::NoteGlide { glide_frames, .. } = glide.kind {
        assert_eq!(glide_frames, (0.040 * sr as f64).round() as u32);
    }
    let off = gestures
        .iter()
        .find(|g| matches!(g.kind, GestureKind::NoteOff { .. }))
        .expect("NoteOff");
    // Half note = 1.0 s * 0.92 gate -> release at ~1.42 s = ~68,160 samples.
    assert!(
        off.sample_offset > 65_000,
        "target note must sustain for full written half-note length, got off at {}",
        off.sample_offset
    );
}

#[test]
fn string_plan_respects_per_tone_filtered_vibrato_except_and_only() {
    use muz_types::devices::param::synth_string_instrument as p;
    let src = r#"
piece string_vib_filter
meter 4/4
tempo 120bpm
form a:1
let slow = score { | g4:q r:q r:h | }.tag("slow_vib")
let fast = score { | r:q a4:q r:h | }.tag("fast_vib")
let plain = score { | r:h b4:q r:q | }.tag("no_vib")
part vln : Poly with vibrato(rate = 4.5Hz, depth = 18c, delay = 100ms, only = "slow_vib"), vibrato(rate = 6.5Hz, depth = 30c, delay = 100ms, only = "fast_vib"), vibrato(rate = 5.0Hz, depth = 22c, delay = 100ms, except = ["slow_vib", "fast_vib", "no_vib"])
part vln in a : Poly = stack([slow, fast, plain])
"#;
    let ws = compile_ok(src);
    let target = StringPlanTarget {
        family: StringFamilyId::Violin,
        players: 1,
        low_extension: false,
    };
    let perf = lower_part_performed_for(
        &ws.parts["vln"].score,
        Some(&ws.parts["vln"].performance),
        &ws.topology.spine,
        Some(target),
    )
    .unwrap();
    assert!(
        !perf
            .warnings
            .iter()
            .any(|w| matches!(w.cause(), PerformWarning::StackedVibrato { .. })),
        "disjoint filtered vibratos on string part must not warn W0370: {:?}",
        perf.warnings
    );

    let rate_for_pitch = |midi: f64| -> Option<f32> {
        let tone = perf
            .tones
            .iter()
            .find(|t| (t.pitch_midi - midi).abs() < 1e-6)
            .expect("tone");
        perf.extra_gestures
            .iter()
            .find_map(|&(_, kind)| match kind {
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::Tone(tid),
                    param,
                    value,
                    ..
                } if tid == tone.tone_id && param == ParamIdx(p::VIBRATO_RATE as u16) => {
                    Some(value)
                }
                _ => None,
            })
    };
    assert_eq!(rate_for_pitch(67.0), Some(4.5), "slow_vib note gets 4.5 Hz");
    assert_eq!(rate_for_pitch(69.0), Some(6.5), "fast_vib note gets 6.5 Hz");
    assert_eq!(
        rate_for_pitch(71.0),
        None,
        "no_vib exempted note must emit zero vibrato rate ramps"
    );
}
