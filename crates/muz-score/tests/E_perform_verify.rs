//! Verification probes for `with` clauses and `automate` placement: variations of the
//! original defects that the first fixes did not exercise.
#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, PerformModifier, compile_source_str};
use muz_types::Diagnostic;

const HEAD: &str = "piece verify\nmeter 4/4\ntempo 120bpm\nform a:1 a:1 b:1\n";

fn part_with(with: &str) -> String {
    format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with {with}\n}}\n"
    )
}

/// `(code, source text under the span)` of every diagnostic.
fn errors(src: &str) -> Vec<(String, String)> {
    let diagnostics: Vec<Diagnostic> = match compile_source_str("verify.mz", src) {
        Ok(_) => Vec::new(),
        Err(d) => d,
    };
    diagnostics
        .iter()
        .map(|d| {
            let at = &src[d.span.start as usize..d.span.end as usize];
            (d.code.to_string(), at.to_owned())
        })
        .collect()
}

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("verify.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

#[test]
fn a_non_modifier_inside_a_with_list_is_an_error() {
    assert_eq!(
        errors(&part_with("[swing(62%), 42]")),
        [("E0353".to_owned(), "[swing(62%), 42]".to_owned())]
    );
    assert_eq!(
        errors(&format!("fn tight() = 42\n{}", part_with("tight()"))),
        [("E0353".to_owned(), "tight()".to_owned())]
    );
}

#[test]
fn block_gate_and_ratio_ranges_are_errors() {
    // A gate has one range wherever it is written: 1% to 200% of the written length.
    for with in ["gate(120%)", "gate(3%)", "gate(200%)"] {
        assert_eq!(errors(&part_with(with)), [], "`{with}`");
    }
    for with in [
        "gate(300%)",
        "gate(0.5%)",
        "humanize(vel = 200%)",
        "flam(30ms, -10%)",
        "humanize(seed = 1.5)",
    ] {
        let found = errors(&part_with(with));
        assert_eq!(found, [("E0347".to_owned(), with.to_owned())], "`{with}`");
    }
}

#[test]
fn an_override_clause_error_is_reported_once() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n}}\noverride a / lead [bars 1..2] {{\n  score {{ | c5:h d5:h | }}\n  with swing(162%)\n}}\n"
    );
    assert_eq!(
        errors(&src),
        [("E0347".to_owned(), "swing(162%)".to_owned())]
    );
}

const TRACK: &str = "part lead in a : Poly {\n  score { | c4:w | }\n}\ntrack t = lead -> synth.studio() -> master\n";

fn automate(head: &str, line: &str) -> String {
    format!("{head}{TRACK}{line}\n")
}

#[test]
fn automation_in_an_unknown_section_or_occurrence_is_an_error() {
    for line in [
        "automate t.instrument.cutoff_hz in chorus: 200Hz -> 1kHz",
        "automate t.instrument.cutoff_hz in a#3: 200Hz -> 1kHz",
        "automate t.instrument.cutoff_hz in chorus = curve([[0beats, 200Hz], [2beats, 1kHz]])",
    ] {
        let found = errors(&automate(HEAD, line));
        assert_eq!(found.len(), 1, "`{line}`: {found:#?}");
        assert_eq!(found[0].0, "E0343", "`{line}`: {found:#?}");
        assert!(
            line.contains(&found[0].1),
            "`{line}`: span {:?}",
            found[0].1
        );
    }
}

#[test]
fn curve_positions_are_read_in_one_unit() {
    let beat = muz_types::CANONICAL_PPQ;
    // A bare position beside beat positions is beats, not a raw tick.
    let ws = compile(&automate(
        HEAD,
        "automate t.instrument.cutoff_hz = curve([[1, 200Hz], [2beats, 1kHz]])",
    ));
    let ticks: Vec<_> = ws.topology.automations[0]
        .waypoints
        .iter()
        .map(|w| w.0.0)
        .collect();
    assert_eq!(ticks, [beat, 2 * beat]);
    // Beats and seconds in one curve: the seconds would have been read as ticks.
    let line = "automate t.instrument.cutoff_hz = curve([[0beats, 200Hz], [2s, 1kHz]])";
    let found = errors(&automate(HEAD, line));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0342");
}

#[test]
fn a_list_valued_with_item_keeps_written_order() {
    let ws = compile(&part_with(
        "[displace(5ms), swing(60%)], humanize(time = 3ms, vel = 0%)",
    ));
    let names: Vec<_> = ws.parts["lead"].performance.scopes[0]
        .modifiers
        .iter()
        .map(PerformModifier::name)
        .collect();
    assert_eq!(names, ["displace", "swing", "humanize"]);
}
