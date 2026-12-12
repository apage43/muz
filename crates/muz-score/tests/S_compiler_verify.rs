#![allow(non_snake_case)]
//! Repairs found while verifying the compiler lane: automation values that
//! were dropped, and diagnostics whose wording did not match the case.

use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::Diagnostic;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

#[track_caller]
fn errors(src: &str) -> Vec<Diagnostic> {
    match compile(src) {
        Ok(_) => panic!("expected errors for:\n{src}"),
        Err(diags) => diags,
    }
}

/// The diagnostic whose span covers exactly `text` in `src`.
#[track_caller]
fn at<'a>(diags: &'a [Diagnostic], src: &str, text: &str) -> &'a Diagnostic {
    let start = src.find(text).expect("text in source") as u32;
    let end = start + text.len() as u32;
    diags
        .iter()
        .find(|d| d.span.start == start && d.span.end == end)
        .unwrap_or_else(|| panic!("no diagnostic at `{text}` ({start}..{end}): {diags:#?}"))
}

const AUTO_HEAD: &str = "piece auto\nmeter 4/4\nform a:2\n\
    fn boom(x) = \"s\".nosuch(x)\n\
    part p : Poly { score { | c4:w | c4:w | } }\n\
    track t = p -> synth.studio() -> fx(\"fx.gain\", { id: \"g\", gain_db: 0dB }) -> master\n";

#[test]
fn an_automation_curve_that_is_not_a_curve_is_an_error() {
    let src =
        format!("{AUTO_HEAD}automate t.g.gain_db = no_such_function([[0, 0.0], [4, -12.0]])\n");
    let diags = errors(&src);
    // Whether the evaluator rejects the unknown function or returns something
    // that is not a curve, the automation reports it at the expression.
    let d = at(&diags, &src, "no_such_function([[0, 0.0], [4, -12.0]])");
    assert!(
        d.code == "E0388" || d.code == "E0302" || d.code.as_str().starts_with("E032"),
        "{d:?}"
    );
}

#[test]
fn an_empty_automation_curve_is_an_error() {
    let src = format!("{AUTO_HEAD}automate t.g.gain_db = curve([])\n");
    let diags = errors(&src);
    let d = at(&diags, &src, "curve([])");
    assert_eq!(d.code, "E0339", "{d:?}");
    assert!(d.message.contains("no points"), "{}", d.message);
}

#[test]
fn an_automation_curve_that_fails_is_reported() {
    let src = format!("{AUTO_HEAD}automate t.g.gain_db = boom(1)\n");
    let diags = errors(&src);
    // The evaluator reports the innermost failure: the unknown method inside `boom`.
    assert!(
        diags
            .iter()
            .any(|d| d.code == "E0322" && d.message.contains("nosuch")),
        "{diags:#?}"
    );
}

#[test]
fn a_ramp_endpoint_that_fails_is_reported() {
    let src = format!("{AUTO_HEAD}automate t.g.gain_db in a [bars 1..2]: boom(1) -> -6dB\n");
    let diags = errors(&src);
    // Reported at the innermost failure, the unknown method inside `boom`.
    let d = at(&diags, &src, "\"s\".nosuch(x)");
    assert_eq!(d.code, "E0322", "{d:?}");
}

#[test]
fn valid_automation_still_compiles() {
    let src = format!(
        "{AUTO_HEAD}automate t.g.gain_db in a [bars 1..2]: -6dB -> 0dB smooth\n\
         automate t.g.gain_db = curve([[0beats, 0dB], [4beats, -12dB]], \"smooth\")\n"
    );
    let ws = compile(&src).unwrap_or_else(|d| panic!("{d:#?}"));
    assert_eq!(ws.topology.automations.len(), 2);
}

#[test]
fn a_part_declared_after_a_clashing_function_is_not_called_earlier() {
    let src = "piece clash\nmeter 4/4\nform a:1\n\
               fn bass(n) = score { | c2:w | }\n\
               part bass : Mono { score { | c3:w | } }\n";
    let diags = errors(src);
    let d = diags.iter().find(|d| d.code == "E0367").expect("E0367");
    assert!(!d.message.contains("earlier"), "{}", d.message);
}

#[test]
fn a_bar_range_reaching_past_the_section_says_so() {
    let src = "piece bars\nmeter 4/4\nform a:4 b:4\n\
               part lead : Poly { score { | c4:w | * 8 } }\n\
               override a / lead [bars 4..7] { score { | g5:w | g5:w | g5:w | } }\n";
    let diags = errors(src);
    let d = diags.iter().find(|d| d.code == "E0363").expect("E0363");
    assert!(!d.message.contains("selects no bars"), "{}", d.message);
    assert!(d.message.contains("`[bars 1..5]`"), "{}", d.message);
}

/// (onset in beats, first MIDI pitch) of every voicing of a part.
fn onsets(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, f64)> {
    ws.parts[part]
        .score
        .events
        .iter()
        .map(|muz_score::ScoreEvent::Voicing { at, tones, .. }| {
            let pitch = match tones[0].pitch {
                muz_score::PitchSpec::Midi(m) => m,
                ref other => panic!("unexpected pitch {other:?}"),
            };
            (at.0 as f64 / muz_types::CANONICAL_PPQ as f64, pitch)
        })
        .collect()
}

#[test]
fn a_pattern_value_in_another_meter_matches_the_part_block() {
    let src = "piece seven\nmeter 4/4, b: 7/8\nform a:1 b:2\n\
               let m = score { | c4:q. d4:q e4:q | e4:q. f4:q g4:q | }\n\
               part val in b : Poly = m\n\
               part blk in b : Poly { score { | c4:q. d4:q e4:q | e4:q. f4:q g4:q | } }\n\
               track t = val -> synth.studio() -> master\n\
               track u = blk -> synth.studio() -> master\n";
    let ws = compile(src).unwrap_or_else(|d| panic!("{d:#?}"));
    assert_eq!(onsets(&ws, "val"), onsets(&ws, "blk"));
    assert_eq!(onsets(&ws, "val")[3].0, 7.5);
    // Bars of a declared meter are not mistaken for short 4/4 bars.
    assert!(
        ws.warnings.iter().all(|w| w.code != "W0301"),
        "{:#?}",
        ws.warnings
    );
    // A short bar that fills no declared meter is still padded and reported.
    let src = "piece short\nmeter 4/4\nform a:1\n\
               let m = score { | c4:q. d4:q e4:q | }\npart val : Poly = m\n\
               track t = val -> synth.studio() -> master\n";
    let ws = compile(src).unwrap_or_else(|d| panic!("{d:#?}"));
    assert!(
        ws.warnings.iter().any(|w| w.code == "W0301"),
        "{:#?}",
        ws.warnings
    );
}

#[test]
fn two_declarations_of_a_part_for_one_section_warn() {
    let src = "piece twice\nmeter 4/4\nform a:1 b:1\n\
               part lead in a : Poly { score { | c4:w | } }\n\
               part lead in a : Poly { score { | e4:w | } }\n\
               part pad : Poly { score { | g4:w | g4:w | } }\n\
               part pad in b : Poly { score { | a4:w | } }\n\
               track t = lead -> synth.studio() -> master\n\
               track u = pad -> synth.studio() -> master\n";
    let ws = compile(src).unwrap_or_else(|d| panic!("{d:#?}"));
    let dup: Vec<_> = ws.warnings.iter().filter(|w| w.code == "W0316").collect();
    assert_eq!(dup.len(), 1, "{:#?}", ws.warnings);
    assert!(dup[0].message.contains("`lead`") && dup[0].message.contains("`a#1`"));
    // A declaration for one section under one for the whole form is not a repeat.
    assert!(!dup[0].message.contains("`pad`"));
}
