#![allow(non_snake_case)]
//! Repairs found while verifying the harmony, unit and score-structure fixes:
//! a part's own `NC` covers the section chord, every kit pad pan is checked,
//! lists and records never compare across dimensions, text and magnitudes
//! show score time in beats inside any value, a range error shows its bounds
//! as written, and a pattern value whose bar is too long for the place it
//! lands on says so.

#[path = "S_eval_common/mod.rs"]
mod common;

use muz_score::eval::Value;
use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::Diagnostic;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile(src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

#[track_caller]
fn expect_code(src: &str, code: &str) -> Diagnostic {
    let diags = match compile(src) {
        Ok(_) => panic!("expected {code} for:\n{src}"),
        Err(diags) => diags,
    };
    diags
        .iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("expected {code}, got {diags:#?}"))
        .clone()
}

/// The value of `expr` after `lets`, or `<code> <message>`.
fn eval(lets: &str, expr: &str) -> Result<Value, String> {
    let (result, error) = common::eval_src(&format!("{lets}\nlet probe_value = {expr}\n"));
    result.map_err(|message| {
        let code = error.and_then(|e| e.code()).unwrap_or("none");
        format!("{code} {message}")
    })
}

#[track_caller]
fn text(lets: &str, expr: &str) -> String {
    match eval(lets, expr) {
        Ok(Value::Str(s)) => s,
        other => panic!("{expr}: {other:?}"),
    }
}

// ------------------------------------------------------------------ harmony

#[test]
fn a_part_harmony_that_starts_with_nc_covers_the_section_chord() {
    // The section has Am; the part's own harmony starts chordless.
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:2\nharmony a = | Am | Am |\n\
               part x in a { harmony | NC | C |\n score { | ^1:w | ^1:w | } }\n";
    let d = expect_code(src, "E0383");
    assert!(d.message.contains("bar 1"), "{}", d.message);
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:1\nharmony a = | Am |\n\
               part x in a { harmony | NC |\n score { | ^1:w | } }\n";
    expect_code(src, "E0383");
    // Written pitches over the leading NC, and degrees from the next chord on.
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:2\nharmony a = | Am | Am |\n\
               part x in a { harmony | NC | C |\n score { | e4:w | ^1:w | } }\n";
    let ws = ok(src);
    let ov = ws
        .topology
        .spine
        .part_overrides
        .values()
        .next()
        .expect("the part's harmony");
    assert_eq!(ov.local_harmony.len(), 2);
    assert!(ov.local_harmony[0].1.is_none());
}

// -------------------------------------------------------------------- units

const ROUTED: &str = "piece r\nmeter 4/4\nform a:1\npart p { score { | c4:w | } }\n";

#[test]
fn a_kit_pad_pan_bias_is_checked_beside_its_pan() {
    let src = format!(
        "{ROUTED}track t = p -> kit({{ kick: {{ source: synth.studio(), pan: 0.5, pan_bias: 3 }} }}) -> master\n"
    );
    let d = expect_code(&src, "E0347");
    assert!(d.message.contains("pan_bias"), "{}", d.message);
}

#[test]
fn lists_and_records_never_compare_across_dimensions() {
    for expr in [
        "[1s] == [1]",
        "[1s, 2] != [1s, 2Hz]",
        "{a: 1beats} == {a: 1}",
        "[[1kHz]] == [[1000]]",
    ] {
        let e = eval("", expr).unwrap_err();
        assert!(e.starts_with("E0342"), "{expr}: {e}");
    }
    // One dimension at each place compares as before.
    for (expr, want) in [
        ("[1s, 2] == [1s, 2]", true),
        ("{a: 1beats} == {a: 2beats}", false),
        ("[c4, 50%] == [60, 0.5]", true),
        ("[1s] == [1s, 2s]", false),
    ] {
        let got = eval("", expr);
        assert!(
            matches!(got, Ok(Value::Bool(b)) if b == want),
            "{expr}: {got:?}"
        );
    }
}

#[test]
fn text_shows_beats_inside_lists_records_and_ranges() {
    let lets = "let m = score { | c4:w d4:w | }";
    for (expr, want) in [
        ("str([1beats, \"a\"])", "[1beats, \"a\"]"),
        ("str({a: 0.5beats, b: [2s]})", "{a: 0.5beats, b: [2s]}"),
        ("str(1beats .. 3beats)", "1beats .. 3beats"),
        ("format(\"{}\", [1beats])", "[1beats]"),
        ("join([[1beats], 2beats], \" \")", "[1beats] 2beats"),
        ("str(m)", "<pattern: 2 notes over 8beats>"),
        ("str(synth.studio())", "<device synth.studio>"),
    ] {
        assert_eq!(text(lets, expr), want, "{expr}");
    }
    // Lists still group by their text.
    let groups = eval(
        lets,
        "len(group_by([[1beats], [1beats], [2beats]], fn(x) => x))",
    );
    assert_eq!(groups.map(|v| v.as_f64()), Ok(Some(2.0)));
}

#[test]
fn a_magnitude_of_score_time_is_a_number_of_beats() {
    for (expr, want) in [
        ("float(1beats)", 1.0),
        ("num(0.5beats)", 0.5),
        ("int(2.75beats)", 2.0),
        ("float(250ms)", 0.25),
        ("int(3.5)", 3.0),
    ] {
        match eval("", expr) {
            Ok(Value::Num { value, dim }) => {
                assert_eq!(value, want, "{expr}");
                assert_eq!(dim, muz_score::eval::DimHint::None, "{expr}");
            }
            other => panic!("{expr}: {other:?}"),
        }
    }
}

#[test]
fn a_range_error_shows_its_bounds_as_written() {
    let src = format!(
        "{ROUTED}patch tone(dt: Time = 10ms) : Instrument {{\nnode o = osc.saw(note.freq)\nout stereo(o)\n}}\n\
         track t = p -> tone(dt = 20s) -> master\n"
    );
    let d = expect_code(&src, "E0347");
    assert!(d.message.contains("between 0.0005 and 10"), "{}", d.message);
}

// ------------------------------------------------- pattern values and meters

#[test]
fn a_pattern_value_bar_too_long_for_its_place_is_reported() {
    // Whole notes fit the 4/4 the value was written in but not the 3/4 bars
    // it lands on: the block form warns W0301 for the same text.
    for value in [
        "let m = score { | c4:w | }",
        "let m = score { | c4:w | d4:w | }",
        "let m = score { | c4:h. | d4:w | }",
    ] {
        let src = format!(
            "piece m\nmeter 4/4, a: 3/4\ntempo 120bpm\nform a:3\n{value}\npart val in a : Poly = m\n"
        );
        let ws = ok(&src);
        let w = ws
            .warnings
            .iter()
            .find(|w| w.code == "W0301" && w.message.contains("part `val`"))
            .unwrap_or_else(|| panic!("{value}: {:#?}", ws.warnings));
        assert!(
            w.message.contains("lasts 4") && w.message.contains("3/4 bar"),
            "{}",
            w.message
        );
        assert_eq!(&src[w.span.start as usize..w.span.end as usize], "m");
    }
    // Bars that fit the place say nothing.
    let src = "piece m\nmeter 4/4, a: 3/4\ntempo 120bpm\nform a:2\n\
               let m = score { | c4:h. | d4:h. | }\npart val in a : Poly = m\n";
    let ws = ok(src);
    assert!(
        !ws.warnings.iter().any(|w| w.code == "W0301"),
        "{:#?}",
        ws.warnings
    );
}
