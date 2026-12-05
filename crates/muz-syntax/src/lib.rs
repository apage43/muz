//! Lossless concrete syntax tree (CST), modal `score` / `drums` / `harmony`
//! lexer & parser, `.mz` v1-file guard, and canonical `mz fmt` formatter.

pub mod ast;
pub mod chord;
pub mod cst;
pub mod fmt;
pub mod parser;

pub use ast::*;
pub use chord::{parse_chord_spec, parse_key_mode, parse_pitch_class, parse_scientific_pitch};
pub use cst::{
    SpliceError, SpliceErrorKind, SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken,
    splice_cst_span, splice_token_span,
};
pub use fmt::{format_cst, format_source};
pub use parser::{
    ParseOutput, check_extension_and_legacy_guard, parse, parse_expression, parse_number_with_unit,
};

pub const MZ_EXTENSION: &str = "mz";

#[cfg(test)]
#[allow(non_snake_case)]
mod D_store_lens_splice;

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::DiagCode;
    use muz_types::{KeyMode, PitchClass};

    const ARCHITECTURE_EXAMPLE: &str = r#"piece centrifuge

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
bus band_bus = [comp(thresh = -14dB, ratio = 2.0, sidechain = vocal @ -6dB)] -> master @ -1.0dB

automate gtr.amp.gain in chorus#2 [bars 1..9]: 42% -> 68% smooth

check vocal: prosody(max_phrase = 5.5s), range(G3..G5)
check master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
"#;

    #[test]
    fn architecture_example_parses_losslessly_and_getput_holds() {
        let parsed = parse("piece.mz", ARCHITECTURE_EXAMPLE);
        assert!(
            parsed.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            parsed.diagnostics
        );
        // Exact CST lossless round-trip
        assert_eq!(parsed.cst.text(), ARCHITECTURE_EXAMPLE);
        // Canonical GetPut formatting identity
        let formatted = format_cst(&parsed.cst);
        assert_eq!(formatted, ARCHITECTURE_EXAMPLE);
        // Strictly idempotent
        assert_eq!(format_source("piece.mz", &formatted).unwrap(), formatted);
        // Verify key parsed items
        assert!(parsed.file.items.len() >= 15);
    }

    #[test]
    fn formatter_normalizes_whitespace_and_preserves_every_comment() {
        let messy = r#"// Top file header comment
piece   demo   // inline piece comment

/* block comment explaining meter */
meter    4/4 ,   bridge#1:   7/8


// Harmony comment
harmony   verse  =  |  Em7  |  Cmaj7  |  G  |  D/F#  |  *   2

part kit in verse : Drums {
  // groove lane comment
  drums {
    | kick: x . . . x . . . | snare: . . x . . . x . | hat: x x x x x x x x | * 4
  }
}
"#;
        let parsed = parse("demo.mz", messy);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.cst.text(), messy);

        let formatted = format_source("demo.mz", messy).unwrap();
        assert!(formatted.contains("// Top file header comment"));
        assert!(formatted.contains("// inline piece comment"));
        assert!(formatted.contains("/* block comment explaining meter */"));
        assert!(formatted.contains("// Harmony comment"));
        assert!(formatted.contains("// groove lane comment"));
        // Idempotent
        let formatted2 = format_source("demo.mz", &formatted).unwrap();
        assert_eq!(formatted, formatted2);
    }

    #[test]
    fn chord_parser_covers_all_qualities_and_slash_bass() {
        let em7 = parse_chord_spec("Em7").unwrap();
        assert_eq!(em7.root, PitchClass::E);
        assert_eq!(em7.intervals_semitones, vec![0, 3, 7, 10]);
        assert_eq!(em7.bass, PitchClass::E);

        let df = parse_chord_spec("D/F#").unwrap();
        assert_eq!(df.root, PitchClass::D);
        assert_eq!(df.intervals_semitones, vec![0, 4, 7]);
        assert_eq!(df.bass, PitchClass::Fs);

        for sym in [
            "C", "Cm", "C6", "C7", "Cmaj7", "Cm7", "Cm9", "C9", "C11", "C13", "Cdim", "Cdim7",
            "Caug", "Csus2", "Csus4", "Cadd9", "Bm7b5", "F#m9/C#",
        ] {
            assert!(parse_chord_spec(sym).is_ok(), "failed to parse {sym}");
        }
        assert_eq!(parse_key_mode("dorian"), Some(KeyMode::Dorian));
        assert_eq!(parse_key_mode("Locrian"), Some(KeyMode::Locrian));
    }

    #[test]
    fn legacy_v1_guards_emit_e0001_and_e0002() {
        let diags = check_extension_and_legacy_guard(
            "old.muz",
            "let a = phrase(\"e4 q\")\nlet b = drum_grid(\"x...\")\n",
        );
        assert_eq!(diags.len(), 3);
        assert_eq!(diags[0].code, DiagCode::E0001);
        assert_eq!(diags[1].code, DiagCode::E0002);
        assert_eq!(diags[2].code, DiagCode::E0002);
    }

    #[test]
    fn drums_interpolations_tuplets_and_iso_splice() {
        let src = r#"use "std/perform.mz"
asset kick_wav = "packs/virtuosity/kick.sfz"
let density: Int = 4

part groove in verse : Drums {
  drums {
    | kick: x . . . X . . . | snare: . . x . . . g . | hat: x x o x x x o x | * 2
  }
}

part lead in verse : MonoLegato {
  score {
    | e4:q/3 f#4:q/3 g4:q/3 #{density} e5:e.@mf@vel(80%) |
  }
}
"#;
        let parsed = parse("groove.mz", src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.cst.text(), src);
        let spliced = splice_token_span(
            src,
            muz_types::ByteSpan {
                start: src.find("80%").unwrap() as u32,
                end: (src.find("80%").unwrap() + 3) as u32,
            },
            "92%",
        )
        .unwrap();
        assert!(spliced.contains("@vel(92%)"));
    }

    #[test]
    fn option_a_check_migration_and_programmable_expressions() {
        let old = "gate vocal: prosody(max_phrase = 5.5s)\n";
        let parsed_old = parse("old.mz", old);
        assert_eq!(parsed_old.cst.text(), old);
        assert!(
            parsed_old
                .diagnostics
                .iter()
                .any(|d| d.code == DiagCode::E0120
                    && d.message
                        .contains("verification declarations use `check`, not `gate`")),
            "expected E0120 migration diagnostic, got {:?}",
            parsed_old.diagnostics
        );

        let modern = r#"use "std/mix.mz" as mix
pickup 1beats
meter 4/4, verse#1 [bar 3]: 7/8, bridge#1 @ 8beats: 5/8
tempo curve([[0beats, 120bpm], [16beats, 132bpm]], "linear")

let cfg = { cutoff: 1.2kHz, "q": 0.8, ...base }
let xs = [1, 2, ...more]
let first = xs[0]
let sub = xs[1..3]
let f = fn(x, y = 1) => x + y
let g = |n| n.pitch + 12
let pat = score { | c4:q@palm_mute@ks(24)@cc(64, 1.0)@bend(-2st) | }
let kit_pat = drums { | kick: x . . . | }
let prog_drums = drums({ kick: "x..." }, span = 4beats)

part bass : Mono = pat.transpose(-12).gate(0.85)
track trk = bass -> my_inst -> my_chain -> master @ -2dB, pan = -0.3, sends = { aux1: -9dB }
automate trk.flt.cutoff = curve([[0beats, 400Hz], [16beats, 4kHz]], "smooth")

check bass: monophonic(1/32beats), range(Eb1..Eb2)
check disjoint(bass, pat)
check span(bass) == 4beats, "bass span check"
"#;
        let parsed = parse("modern.mz", modern);
        assert!(
            parsed.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            parsed.diagnostics
        );
        assert_eq!(parsed.cst.text(), modern);
    }

    #[test]
    fn newline_before_lparen_does_not_parse_as_call_suffix() {
        let src = r#"
fn hash_noise(n) {
  let x = sin(n) * 43758.5453
  (x - floor(x)) * 2.0 - 1.0
}
"#;
        let parsed = parse("newline_call.mz", src);
        assert!(
            parsed.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            parsed.diagnostics
        );
        assert_eq!(parsed.cst.text(), src);
        let Item::Fn(f) = &parsed.file.items[0] else {
            panic!("expected fn item");
        };
        assert_eq!(f.body.len(), 1, "let statement must not swallow next line");
        assert!(
            f.tail.is_some(),
            "parenthesized expression on next line must parse as block tail"
        );
    }

    #[test]
    fn multiline_harmony_bars_parse_cleanly() {
        let src = r#"
harmony verse =
  | Em7 | Cmaj7 |
  // second system
  | G   | D/F#  | * 2

part lead = score { | E4:q | }
"#;
        let parsed = parse("multiline_harmony.mz", src);
        assert!(
            parsed.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            parsed.diagnostics
        );
        assert_eq!(parsed.cst.text(), src);
        let Item::Harmony(h) = &parsed.file.items[0] else {
            panic!("expected harmony item");
        };
        assert_eq!(h.bars.len(), 4);
        assert_eq!(h.repeat, 2);
        assert!(matches!(parsed.file.items.get(1), Some(Item::Part(_))));
    }

    #[test]
    fn mute_blackout_declarations_and_tuple_windows_parse_losslessly() {
        let src = r#"
mute [bus_a, bus_b, drums.hat_o] during (16beats, 17beats)
mute [bus_a, bus_b] during window(32beats, 33beats, ramp = 0.08beats, floor_db = -76dB)
mute bass_bus during (48beats, 49beats)
"#;
        let parsed = parse("mute_test.mz", src);
        assert!(
            parsed.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            parsed.diagnostics
        );
        assert_eq!(parsed.cst.text(), src);
        assert_eq!(parsed.file.items.len(), 3);
        let Item::Mute(m0) = &parsed.file.items[0] else {
            panic!("expected Item::Mute");
        };
        assert_eq!(m0.targets.len(), 3);
        assert_eq!(m0.targets[2].len(), 2);
        assert_eq!(m0.targets[2][0].name, "drums");
        assert_eq!(m0.targets[2][1].name, "hat_o");
        assert!(matches!(m0.window.kind, ExprKind::List(ref xs) if xs.len() == 2));
        let Item::Mute(m1) = &parsed.file.items[1] else {
            panic!("expected second Item::Mute");
        };
        assert!(matches!(m1.window.kind, ExprKind::Call { .. }));
        let Item::Mute(m2) = &parsed.file.items[2] else {
            panic!("expected third Item::Mute");
        };
        assert_eq!(m2.targets.len(), 1);
        assert_eq!(m2.targets[0][0].name, "bass_bus");
    }
}
