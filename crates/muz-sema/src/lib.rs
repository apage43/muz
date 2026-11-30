//! Dimensional unit, effect (`pure`, `asset`, `seed`), lexical `node` patch checker,
//! and declaration-level semantic checker with line-shift-invariant `SemanticHash` query memoization.

pub mod hash;
pub mod patch;
pub mod query;
pub mod types;

pub use hash::{combine_hashes, hash_item, item_identity, module_def_id, structural_def_id};
pub use patch::{
    CompiledPatch, PatchExternData, compile_patch, compile_patch_with_extern, expr_dotted_name,
};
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

check vocal: prosody(max_phrase = 5.5s), range(G3..F5)
check master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
"#;

    #[test]
    fn adsr_lowers_boolean_one_shot_argument() {
        for (args, expected) in [
            ("", false),
            ("one_shot = false", false),
            ("one_shot = true", true),
        ] {
            let src = format!(
                "patch shape() : Instrument {{ node env = env.adsr({args})\n out stereo(env) }}"
            );
            let analysis = QueryDb::check_source_once("shape.mz", &src);
            assert!(
                analysis.diagnostics.is_empty(),
                "{:?}",
                analysis.diagnostics
            );
            assert!(analysis.patches["shape"].program.ops.iter().any(|op| {
                matches!(op, PatchOp::EnvAdsr { one_shot, .. } if *one_shot == expected)
            }));
        }
    }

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

    #[test]
    fn canonical_40_builtin_device_specs_and_all_30_new_patch_ops() {
        let specs = builtin_device_specs();
        assert_eq!(specs.len(), 40, "expected exact 40 canonical device specs");
        let ids: Vec<&str> = specs.iter().map(|s| s.type_id.as_str()).collect();
        for expected in [
            "fx.gain",
            "fx.comp",
            "fx.limiter",
            "fx.chorus",
            "fx.allpass",
            "fx.pitch_shift",
            "fx.sympathetic",
            "fx.granular",
            "fx.stereo",
            "fx.drive",
            "fx.tape",
            "fx.spring",
            "fx.rotary",
            "fx.envelope_filter",
            "fx.bitcrusher",
            "fx.dynamic_eq",
            "fx.transient",
            "fx.morph_filter",
            "fx.freq_shift",
            "fx.stutter",
            "fx.gate",
            "sampler.zones",
            "synth.kit",
        ] {
            assert!(ids.contains(&expected), "missing canonical device {expected}");
        }
        assert_eq!(resolve_builtin_type_id("limiter"), Some("fx.limiter"));
        assert_eq!(resolve_builtin_type_id("fx.gate"), Some("fx.gate"));

        let src = r#"
patch phys_fx(amt: Ratio = 50%) : Fx {
  oversample(2)
  node dl = delay.read(1 / 220Hz, max_s = 0.05s, interp = "allpass")
  node hp = filter.one_pole_hp(audio.in_l + dl * 0.5, 40Hz)
  node ap = filter.allpass1(hp, 800Hz)
  node nt = filter.notch(ap, 1200Hz, q = 2.0)
  node sh = shape(nt, [[-1, -0.8], [0, 0], [1, 0.8]], quality = "adaa")
  node res = resonator(sh, 440Hz, 0.4s)
  node sl = slew(res, 2ms, 20ms)
  node hd = hold(sl, 4000Hz)
  delay.write(dl, hd, feedback = 0.9, damping = 0.2)
  let m = clamp(abs(hd), 0, 1) + sqrt(exp2(log2(recip(2))))
  out stereo(m * amt + audio.in_r * (1 - amt), audio.in_r)
}

patch full_inst() : Instrument {
  node o1 = osc("saw", note.target_freq, duty = 0.5, fm = 0, phase = 0)
  node wt = wavetable([[0, 1, 0, -1], [0, 0.5, 0, -0.5]], freq = note.freq, position = note.brightness, warp_mode = "bend", warp = note.pressure)
  node bj = bow_junction(o1, note.expression, note.vel, wt, 1.0, mu_s = 0.8, mu_d = 0.35, v0 = 0.02, noise = 0.01)
  node zr = zone_reader([{ path: "a.wav", root_midi: 60 }], channel = 0, speed = 1.0)
  node eg = env.mseg(attack = [[10ms, 1.0, "smooth"]], release = [[80ms, 0.0, "exp"]], sustain = 0.7, one_shot = false)
  let clk = song.beats + (song.seconds / 1s) + (tempo / 120bpm) + (sample_rate / 48kHz) + (note.age / 1s) + note.tuning + keys_held(gap = 40ms)
  out stereo((bj + zr + clk * 0) * eg)
}
"#;
        let analysis = QueryDb::check_source_once("ops.mz", src);
        assert!(
            analysis.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            analysis.diagnostics
        );
        let fx = &analysis.patches["phys_fx"].program;
        assert!(fx.is_fx);
        assert_eq!(fx.oversample, 2);
        assert_eq!(fx.feedback_edges.len(), 1);
        assert_eq!(fx.shape_tables.len(), 1);
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::AudioInL)));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::AudioInR)));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::DelayRead { interp: 2, .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::DelayWrite { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::OnePoleHp { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Allpass1 { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::FilterNotch { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Shape { adaa: true, .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Resonator { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Slew { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Hold { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Clamp { .. })));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Abs(_))));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Recip(_))));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Exp2(_))));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Log2(_))));
        assert!(fx.ops.iter().any(|op| matches!(op, PatchOp::Sqrt(_))));

        let inst = &analysis.patches["full_inst"].program;
        assert!(!inst.is_fx);
        assert_eq!(inst.wavetables.len(), 1);
        assert_eq!(inst.sample_zones.len(), 1);
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::TargetFreq)));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::NoteAge)));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::SongBeats)));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::SongSeconds)));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::Tempo)));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::SampleRate)));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::KeysHeld { .. })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::NoteExpr { slot: 6 })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::NoteExpr { slot: 7 })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::NoteExpr { slot: 2 })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::NoteExpr { slot: 3 })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::Osc { waveform: 1, .. })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::Wavetable { warp_mode: 1, .. })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::BowJunction { .. })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::Mseg { .. })));
        assert!(inst.ops.iter().any(|op| matches!(op, PatchOp::ZoneReader { .. })));
    }

    #[test]
    fn stereo_misuse_errors_osc_triangle_bandlimited_and_device_metadata() {
        // 1. `stereo(...)` outside top-level `out stereo(l, r)` must emit E0212
        let bad_scaled = QueryDb::check_source_once(
            "bad_stereo_scaled.mz",
            r#"
patch bad_scaled() : Instrument {
  node o1 = osc.sine(note.freq)
  node o2 = osc.sine(note.freq * 1.01)
  out stereo(o1, o2) * 0.5
}
"#,
        );
        assert!(
            bad_scaled.diagnostics.iter().any(|d| d.code == "E0212"),
            "expected E0212 for `out stereo(l, r) * g`, got {:?}",
            bad_scaled.diagnostics
        );

        let bad_bound = QueryDb::check_source_once(
            "bad_stereo_bound.mz",
            r#"
patch bad_bound() : Instrument {
  node o1 = osc.sine(note.freq)
  node o2 = osc.sine(note.freq * 1.01)
  node s = stereo(o1, o2)
  out s
}
"#,
        );
        assert!(
            bad_bound.diagnostics.iter().any(|d| d.code == "E0212"),
            "expected E0212 for `node s = stereo(l, r)`, got {:?}",
            bad_bound.diagnostics
        );

        // 2. `osc.triangle` lowers to band-limited `PatchOp::Osc { waveform: 3, .. }`
        let tri = QueryDb::check_source_once(
            "tri.mz",
            r#"
patch tri_synth() : Instrument {
  node t = osc.triangle(note.freq)
  out stereo(t * env.adsr(5ms, 50ms, 0.5, 50ms))
}
"#,
        );
        assert!(tri.diagnostics.is_empty(), "{:?}", tri.diagnostics);
        let prog = &tri.patches["tri_synth"].program;
        assert!(
            prog.ops
                .iter()
                .any(|op| matches!(op, PatchOp::Osc { waveform: 3, .. })),
            "osc.triangle must lower to band-limited PatchOp::Osc {{ waveform: 3 }}"
        );
        assert!(
            !prog
                .ops
                .iter()
                .any(|op| matches!(op, PatchOp::OscTriangle { .. })),
            "osc.triangle must not emit naive PatchOp::OscTriangle"
        );

        // 3. Canonical DeviceSpec metadata updates
        let specs = builtin_device_specs();
        let find_spec = |id: &str| specs.iter().find(|s| s.type_id == id).unwrap();

        let stutter = find_spec("fx.stutter");
        assert_eq!(
            stutter.params[2].scale,
            muz_types::ParamScale::Linear { min: -2.0, max: 4.0 }
        );

        let transient = find_spec("fx.transient");
        assert_eq!(
            transient.params[0].scale,
            muz_types::ParamScale::Decibel {
                min_db: -36.0,
                max_db: 36.0
            }
        );
        assert_eq!(
            transient.params[1].scale,
            muz_types::ParamScale::Decibel {
                min_db: -36.0,
                max_db: 36.0
            }
        );

        let delay = find_spec("fx.delay");
        assert_eq!(delay.params[4].id, "damping");
        assert_eq!(delay.params[4].default_value, 0.0);

        let zones = find_spec("sampler.zones");
        let zone_ids: Vec<&str> = zones.params.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            zone_ids,
            vec!["gain_db", "pan", "release_s", "velocity_track", "attack_ms"]
        );
        assert_eq!(zones.params[3].default_value, 1.0);
        assert_eq!(zones.params[4].default_value, 2.0);
    }

    #[test]
    fn patch_lfo_sync_and_sin_cos_exact_waveforms() {
        let src = r#"
patch trig_test(angle: Scalar = 0.0) : Fx {
  let s = sin(angle)
  let c = cos(angle)
  out stereo(s, c)
}

patch lfo_sine_test() : Fx {
  let l = lfo.sync(0.5)
  let r = lfo.sync(0.5, wave = "sine", phase = 0.25)
  out stereo(l, r)
}

patch lfo_tri_test() : Fx {
  let l = lfo.sync(1.0, wave = "triangle")
  let r = lfo.sync(1.0, wave = "saw")
  out stereo(l, r)
}
"#;
        let analysis = QueryDb::check_source_once("lfo_trig.mz", src);
        assert!(
            analysis.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            analysis.diagnostics
        );

        // Minimal exact PatchOp evaluator matching `muz-kernels/src/patch_interp.rs`
        // for verifying `Osc` (at freq=0Hz), `SongBeats`, `Param`, `Const`, `Add`/`Sub`/`Mul`/`Abs`.
        let eval_prog = |prog: &muz_types::PatchProgram, song_beats: f32, param0: f32| -> (f32, f32) {
            let mut regs = vec![0.0_f32; prog.ops.len()];
            for (i, op) in prog.ops.iter().enumerate() {
                regs[i] = match op {
                    PatchOp::Const(v) => *v,
                    PatchOp::Param(idx) => if idx.0 == 0 { param0 } else { 0.0 },
                    PatchOp::SongBeats => song_beats,
                    PatchOp::Add(a, b) => regs[*a as usize] + regs[*b as usize],
                    PatchOp::Sub(a, b) => regs[*a as usize] - regs[*b as usize],
                    PatchOp::Mul(a, b) => regs[*a as usize] * regs[*b as usize],
                    PatchOp::Abs(a) => regs[*a as usize].abs(),
                    PatchOp::Osc {
                        waveform,
                        freq,
                        duty,
                        fm,
                        phase,
                        ..
                    } => {
                        assert_eq!(regs[*freq as usize], 0.0);
                        assert_eq!(regs[*fm as usize], 0.0);
                        let u = regs[*phase as usize].rem_euclid(1.0);
                        match *waveform {
                            0 => (std::f32::consts::TAU * u).sin(),
                            1 => 2.0 * u - 1.0,
                            2 => if u < regs[*duty as usize] { 1.0 } else { -1.0 },
                            _ => panic!("unexpected waveform {waveform} at freq=0"),
                        }
                    }
                    other => panic!("unexpected op {other:?}"),
                };
            }
            (regs[prog.out_left as usize], regs[prog.out_right as usize])
        };

        // 1. Verify exact `sin(x)` and `cos(x)` over positive and negative angles
        let trig = &analysis.patches["trig_test"].program;
        for &angle in &[-2.5_f32, -1.0, 0.0, 0.5, std::f32::consts::FRAC_PI_2, std::f32::consts::PI, 5.2] {
            let (s, c) = eval_prog(trig, 0.0, angle);
            assert!(
                (s - angle.sin()).abs() < 1e-5,
                "sin({angle}) expected {}, got {s}",
                angle.sin()
            );
            assert!(
                (c - angle.cos()).abs() < 1e-5,
                "cos({angle}) expected {}, got {c}",
                angle.cos()
            );
        }

        // 2. Verify `lfo.sync(0.5)` completes 1 cycle every 2 beats (sin(2*pi*(0.5*beats)))
        let lfo_sine = &analysis.patches["lfo_sine_test"].program;
        for &(beats, exp_l, exp_r) in &[
            (0.0_f32, 0.0_f32, 1.0_f32),
            (0.5, 1.0, 0.0),
            (1.0, 0.0, -1.0),
            (1.5, -1.0, 0.0),
            (2.0, 0.0, 1.0),
        ] {
            let (l, r) = eval_prog(lfo_sine, beats, 0.0);
            assert!((l - exp_l).abs() < 1e-5, "lfo_sine({beats}) L={l} != {exp_l}");
            assert!((r - exp_r).abs() < 1e-5, "lfo_sine({beats}) R={r} != {exp_r}");
        }

        // 3. Verify `lfo.sync(1.0, wave = "triangle")` and `wave = "saw"` produce exact waveforms
        let lfo_tri = &analysis.patches["lfo_tri_test"].program;
        for &(beats, exp_tri, exp_saw) in &[
            (0.0_f32, 0.0_f32, -1.0_f32),
            (0.25, 1.0, -0.5),
            (0.5, 0.0, 0.0),
            (0.75, -1.0, 0.5),
        ] {
            let (tri, saw) = eval_prog(lfo_tri, beats, 0.0);
            assert!((tri - exp_tri).abs() < 1e-5, "lfo_tri({beats})={tri} != {exp_tri}");
            assert!((saw - exp_saw).abs() < 1e-5, "lfo_saw({beats})={saw} != {exp_saw}");
        }
    }
}
