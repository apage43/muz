#![allow(non_snake_case)]
//! Variations on the lane's fixes, written while verifying them.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str};
use muz_types::CANONICAL_PPQ;

const BEAT: f64 = CANONICAL_PPQ as f64;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<muz_types::Diagnostic>> {
    compile_source_str("probe.mz", src)
}

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile(src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

#[track_caller]
fn errs(src: &str) -> Vec<muz_types::Diagnostic> {
    match compile(src) {
        Ok(_) => panic!("expected an error:\n{src}"),
        Err(d) => d,
    }
}

#[track_caller]
fn all_pass(ws: &CompiledWorkspace) {
    assert!(!ws.check_assertions.is_empty());
    for c in &ws.check_assertions {
        assert!(c.passed, "line {}: {:?}", c.line, c.comparison);
    }
}

fn tones(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, f64, f64, f32)> {
    let mut out = Vec::new();
    for ScoreEvent::Voicing { at, dur, tones, .. } in &ws.parts[part].score.events {
        for t in tones {
            let PitchSpec::Midi(m) = t.pitch else {
                panic!("unresolved pitch")
            };
            out.push((at.0 as f64 / BEAT, dur.0 as f64 / BEAT, m, t.velocity));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.2.total_cmp(&b.2)));
    out
}

const HEAD: &str = "piece n\nmeter 4/4\ntempo 120bpm\n";

#[test]
fn v_pitch_plus_number_is_plain_and_scales_in_beats() {
    let ws = ok(&format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:w | }} }}\n\
         let x = {{ p: A4 }}\nlet d = (x.p + 2 - 69) * 1beats\n\
         check d == 2beats\ncheck A4 - 45 < 25\n"
    ));
    all_pass(&ws);
}

#[test]
fn v_lyrics_names() {
    let ok_ws = ok(&format!(
        "{HEAD}form a:1\nlet words = \"la la\"\npart v : Vocal(voice = \"alto\", mode = Melody) {{\n score {{ | c4:h d4:h | }}\n lyrics words + \"\" }}\n"
    ));
    assert_eq!(ok_ws.parts["v"].score.syllables.len(), 2);
    let d = errs(&format!(
        "{HEAD}form a:1\npart q {{ score {{ | c4:w | }} }}\npart v : Vocal(voice = \"alto\", mode = Melody) {{\n score {{ | c4:h d4:h | }}\n lyrics \"la \" + q }}\n"
    ));
    // A part is a pattern value, which `+` cannot join to text.
    assert!(d.iter().any(|d| d.code == "E0333"), "{d:#?}");
    for name in ["nosuch", "t"] {
        let d = errs(&format!(
            "{HEAD}form a:1\npart q {{ score {{ | c4:w | }} }}\ntrack t = q -> synth.studio() -> master\n\
             part v : Vocal(voice = \"alto\", mode = Melody) {{\n score {{ | c4:h d4:h | }}\n lyrics \"la \" + {name} }}\n"
        ));
        assert!(d.iter().any(|d| d.code == "E0320"), "{name}: {d:#?}");
    }
}

#[test]
fn v_recursion_in_a_check() {
    let ws = ok(&format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:w | }} }}\n\
         fn count(n) = if n <= 0 {{ 0 }} else {{ 1 + count(n - 1) }}\n\
         check count(3000) == 3000\n"
    ));
    all_pass(&ws);
    let d = errs(&format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:w | }} }}\n\
         fn forever(n) = forever(n + 1)\n\
         let z = forever(0)\n"
    ));
    assert!(d.iter().any(|d| d.code == "E0357"), "{d:#?}");
    // Inside a `check` assertion the failure keeps the evaluator's code.
    let d = errs(&format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:w | }} }}\n\
         fn forever(n) = forever(n + 1)\n\
         check forever(0) == 1\n"
    ));
    assert!(d.iter().any(|d| d.code == "E0357"), "{d:#?}");
    assert!(d.iter().all(|d| d.code != "E0401"), "{d:#?}");
}

#[test]
fn v_transpose_degree_round_trip_and_read() {
    let ws = ok(&format!(
        "{HEAD}key A minor\nform a:1\nharmony a = | Am |\n\
         let m = score {{ | ^1:w | }}\n\
         let up = m.transpose(12st).transpose(-12st)\n\
         part p = up\n\
         check notes(m)[0].pitch == A4\n\
         check notes(m.transpose(2st))[0].pitch == B4\n"
    ));
    all_pass(&ws);
    assert_eq!(tones(&ws, "p")[0].2, 69.0);
}

#[test]
fn v_pitch_shaped_names_in_more_binding_positions() {
    let ws = ok(&format!(
        "{HEAD}form a:1\nlet F1 = score {{ | c4:w | }}\n\
         fn G2(B1) = B1.transpose(2st)\n\
         part p {{ score {{ | #{{G2(F1)}} | }} }}\n\
         check notes(p)[0].pitch == D4\n"
    ));
    all_pass(&ws);
    let ws = ok(&format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:w | }} }}\n\
         check map([1, 2], fn(A1) => A1 + 1)[1] == 3\n"
    ));
    all_pass(&ws);
}

#[test]
fn v_chord_groups() {
    for chord in ["Cmaj7(#11)", "G7(b9, #11)", "Am(add9)", "C(add9)/E"] {
        let src =
            format!("{HEAD}form a:1\nharmony a = | {chord} |\npart p {{ score {{ | ^1:w | }} }}\n");
        let r = compile(&src);
        assert!(r.is_ok(), "{chord}: {:#?}", r.err());
    }
}

#[test]
fn v_drums_value_annotations_survive_relayout_in_another_meter() {
    let src = "piece n\nmeter 4/4, b: 3/4\ntempo 120bpm\nform a:1 b:1\n\
               let g = drums { | kick: x@pp . x@flam | }\npart d in b = g\n";
    let ws = ok(src);
    let t = tones(&ws, "d");
    assert_eq!(t.len(), 3, "{t:?}");
    assert!((t[0].0 - 4.0).abs() < 1e-9, "{t:?}");
    assert!(t[0].3 < 0.4, "{t:?}");
    assert!((t[2].0 - 6.0).abs() < 1e-9, "{t:?}");
}

#[test]
fn v_drums_value_spanning_two_meters() {
    let src = "piece n\nmeter 4/4, b: 3/4\ntempo 120bpm\nform a:1 b:1\n\
               let g = drums { | kick: x x x x | * 2 }\npart d = g\n";
    let ws = ok(src);
    let on: Vec<f64> = tones(&ws, "d").into_iter().map(|t| t.0).collect();
    assert_eq!(on.len(), 8, "{on:?}");
    assert!(
        (on[4] - 4.0).abs() < 1e-9 && (on[5] - 4.75).abs() < 1e-9,
        "{on:?}"
    );
}

#[test]
fn v_ring_past_the_tail_is_still_reported() {
    let src = format!("{HEAD}tail 1s\nform a:1\npart p {{ score {{ | c4:64 | }} }}\n");
    let ws = ok(&src);
    assert!(
        !ws.warnings.is_empty(),
        "a note far past the tail must be pointed out"
    );
}

#[test]
fn v_override_clip_in_a_second_occurrence() {
    let src = "piece p\nmeter 4/4\nform a:1 b:1 a:1\n\
               part p in a { score { | c4:8 | } }\n\
               part p in b { score { | r:w | } }\n\
               override a#2 / p [incoming = clip] { score { | g4:w | } }\n";
    let ws = ok(src);
    let t = tones(&ws, "p");
    assert!(
        t.iter().any(|x| x.2 == 67.0 && (x.0 - 8.0).abs() < 1e-9),
        "{t:?}"
    );
}

#[test]
fn v_grace_in_a_repeated_segment_and_before_a_tie() {
    let ws = ok(&format!(
        "{HEAD}form a:2\npart p {{ score {{ | b3:g c4:w | * 2 }} }}\n"
    ));
    let t = tones(&ws, "p");
    assert_eq!(t.len(), 4, "{t:?}");
    assert!((t[2].0 - 4.0).abs() < 1e-9 && t[2].2 == 59.0, "{t:?}");
    let ws = ok(&format!(
        "{HEAD}form a:2\npart p {{ score {{ | b3:g c4~:w | c4:w | }} }}\n"
    ));
    // Tied notes stay two tones (the tie is a flag); the grace leads into the first.
    let t = tones(&ws, "p");
    assert_eq!(t.len(), 3, "{t:?}");
    assert!(
        t[0].2 == 59.0 && (t[1].0 - 0.125).abs() < 1e-9 && t[2].0 == 4.0,
        "{t:?}"
    );
}

#[test]
fn v_fermata_in_a_pattern_value_holds() {
    let ws = ok(&format!(
        "{HEAD}form a:1\nlet m = score {{ | c4:h d4:h@fermata | }}\npart p = m\n"
    ));
    let spine = &ws.topology.spine;
    let s = spine
        .ticks_to_seconds(muz_types::ScoreTick((4.0 * BEAT) as i64))
        .0;
    assert!((s - 3.0).abs() < 1e-6, "{s}");
}

#[test]
fn v_hairpin_over_a_barline_into_a_volta() {
    let ws = ok(&format!(
        "{HEAD}form a:6\npart p {{ score {{ | c4:h@p@< d4:h | e4:h f4:h@f |1 g4:w |2 a4:w | * 2 }} }}\n"
    ));
    let v: Vec<f32> = tones(&ws, "p").into_iter().map(|t| t.3).collect();
    assert!(v[0] < v[1] && v[1] < v[2] && v[2] < v[3], "{v:?}");
}

#[test]
fn v_volta_on_a_drum_free_segment_with_endings_counts_bars() {
    let ws = ok(&format!(
        "{HEAD}let m = score {{ | c4:w |1 d4:w |2 e4:w | * 2 }}\npart p = m\ncheck span(m) == 16beats\n"
    ));
    all_pass(&ws);
}

#[test]
fn v_drum_block_in_a_three_four_section() {
    let src = "piece n\nmeter 4/4, b: 3/4\ntempo 120bpm\nform a:1 b:2\n\
               part d in b : Drums { drums { | kick: x x x | hat: x x x x x x | * 2 } }\n";
    let ws = ok(src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    let kick: Vec<f64> = tones(&ws, "d")
        .into_iter()
        .filter(|t| t.2 == 36.0)
        .map(|t| t.0)
        .collect();
    assert_eq!(kick, [4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
}

#[test]
fn v_a_pitch_shaped_parameter_does_not_capture_the_pitch_elsewhere() {
    let ws = ok(&format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:w | }} }}\n\
         fn up(C4) = C4 + 1\n\
         check up(1) == 2\ncheck C4 < C5\ncheck p: range(C4..C5)\n"
    ));
    all_pass(&ws);
}
