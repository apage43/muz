//! Dimensional unit, effect (`pure`, `asset`, `seed`), lexical `node` patch checker,
//! and declaration-level semantic checker with line-shift-invariant `SemanticHash` query memoization.

pub mod hash;
pub mod patch;
pub mod query;
pub mod types;

pub use hash::{combine_hashes, hash_item, item_identity, module_def_id, structural_def_id};
pub use patch::{CompiledPatch, compile_patch, expr_dotted_name};
pub use query::{DeclAnalysis, ModuleAnalysis, ModuleSummary, QueryDb};
pub use types::{
    DimType, EffectSet, builtin_device_specs, check_add_sub, check_div, check_mul,
    normalize_unit_value, resolve_builtin_type_id,
};

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::PatchOp;

    const CANONICAL_ARCH_SRC: &str = r#"piece centrifuge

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
bus band_bus = [comp(thresh = -14dB, ratio = 2.0, sidechain = vocal @ -6dB)] -> master @ -1.0dB

automate gtr.amp.gain in chorus#2 [bars 1..9]: 42% -> 68% smooth

gate vocal: prosody(max_phrase = 5.5s), range(G3..F5)
gate master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
"#;

    #[test]
    fn canonical_architecture_example_typechecks_and_lowers_patch() {
        let analysis = QueryDb::check_source_once("piece.mz", CANONICAL_ARCH_SRC);
        assert!(
            analysis.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            analysis.diagnostics
        );
        let patch = analysis.patches.get("glass_lead").expect("glass_lead lowered");
        assert_eq!(patch.program.name, "glass_lead");
        // lfo(1) + osc1(1) + osc2(1) + flt(2) + env.adsr(4) = 9 f32 state slots
        assert_eq!(patch.program.state_f32_slots, 9);
        assert!(patch.program.ops.iter().any(|op| matches!(op, PatchOp::OscSine { .. })));
        assert!(patch.program.ops.iter().any(|op| matches!(op, PatchOp::FilterSvfLp { .. })));
        assert!(patch.program.ops.iter().any(|op| matches!(op, PatchOp::EnvAdsr { .. })));
        assert_eq!(patch.device_spec.params.len(), 2);
        assert_eq!(patch.device_spec.params[0].id, "cutoff");
        assert_eq!(patch.device_spec.params[0].default_value, 1800.0);
        assert_eq!(patch.device_spec.params[1].id, "drive");
        assert!((patch.device_spec.params[1].default_value - 0.25).abs() < 1e-6);
    }

    #[test]
    fn dimensional_unit_checker_rejects_cross_dimension_coercion() {
        let bad = r#"
let bad_add = 440Hz + 10ms
let bad_annot: Freq = 500ms
let bad_scalar = 440Hz + 5
automate gtr.cutoff in verse [bars 1..4]: 440Hz -> 100ms smooth
"#;
        let analysis = QueryDb::check_source_once("bad_units.mz", bad);
        assert!(
            analysis.diagnostics.len() >= 4,
            "expected >= 4 unit diagnostics, got {:?}",
            analysis.diagnostics
        );
        assert!(analysis.diagnostics.iter().any(|d| d.code == "E0201"));
        assert!(analysis.diagnostics.iter().any(|d| d.code == "E0202"));
    }

    #[test]
    fn patch_enforces_lexical_node_for_stateful_operators() {
        let inline_osc = r#"
patch illegal() : Instrument {
  out stereo(osc.saw(note.freq) * env.adsr(5ms, 100ms, 50%, 100ms))
}
"#;
        let analysis = QueryDb::check_source_once("bad_patch.mz", inline_osc);
        assert!(
            analysis.diagnostics.iter().any(|d| d.code == "E0210"),
            "expected E0210 lexical node error, got {:?}",
            analysis.diagnostics
        );

        let explicit_env = r#"
patch explicit_ok(cutoff: Freq = 1.2kHz) : Instrument {
  node osc1 = osc.saw(note.freq)
  node env1 = env.adsr(5ms, 100ms, 60%, 180ms)
  node flt = filter.svf_lp(osc1, cutoff, q = 0.7)
  out stereo(flt * env1)
}
"#;
        let ok = QueryDb::check_source_once("good_patch.mz", explicit_env);
        assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);
    }

    #[test]
    fn static_effect_checker_tracks_pure_asset_and_seed() {
        let src = r#"
asset piano_sfz = "packs/sonatina/piano.sfz"
let base_cut: Freq = 1.5kHz
fn load_piano() : Instrument { sampler.sfz(piano_sfz) }
fn human_groove() { humanize(12ms) }
fn pure_scale(x: Freq) : Freq { x * 2 }
"#;
        let analysis = QueryDb::check_source_once("effects.mz", src);
        assert!(analysis.diagnostics.is_empty(), "{:?}", analysis.diagnostics);
        assert!(analysis.fn_effects["pure_scale"].is_pure());
        assert!(analysis.fn_effects["load_piano"].uses_asset);
        assert!(!analysis.fn_effects["load_piano"].uses_seed);
        assert!(analysis.fn_effects["human_groove"].uses_seed);
        assert!(!analysis.fn_effects["human_groove"].uses_asset);
    }

    #[test]
    fn query_db_is_line_shift_invariant_with_zero_re_evaluations_on_comment_edits() {
        let mut db = QueryDb::new();
        let initial = db.set_source("piece.mz", CANONICAL_ARCH_SRC).clone();
        let evals_after_initial = db.re_eval_count();
        assert!(evals_after_initial > 0);
        let initial_hash = initial.summary.semantic_hash;
        let initial_span_count = initial.summary.spans.spans.len();

        // Prepend comments and blank lines shifting every byte offset in the file!
        let shifted_src = format!(
            "// Inserted header comment 1\n// Inserted header comment 2\n\n\n/* block */\n{}",
            CANONICAL_ARCH_SRC.replace(
                "patch glass_lead",
                "// comment above patch\n\npatch glass_lead"
            )
        );
        let after_comment = db.set_source("piece.mz", shifted_src).clone();

        // Exact same SemanticHash, updated spans, and STRICTLY ZERO semantic re-evaluations!
        assert_eq!(after_comment.summary.semantic_hash, initial_hash);
        assert_eq!(after_comment.summary.spans.spans.len(), initial_span_count);
        assert_eq!(
            db.re_eval_count(),
            evals_after_initial,
            "comment/whitespace edits MUST trigger 0 semantic re-evaluations"
        );
        // Verify spans actually shifted in SourceSpanTable
        let (&first_def, &old_span) = initial.summary.spans.spans.iter().next().unwrap();
        let new_span = after_comment.summary.spans.spans[&first_def];
        assert!(new_span.start > old_span.start);

        // Now modify an actual semantic value -> must trigger re-evaluation!
        let edited_src = CANONICAL_ARCH_SRC.replace("1.8kHz", "2.4kHz");
        let after_edit = db.set_source("piece.mz", edited_src).clone();
        assert_ne!(after_edit.summary.semantic_hash, initial_hash);
        assert!(db.re_eval_count() > evals_after_initial);
    }
}
