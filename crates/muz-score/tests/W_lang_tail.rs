#![allow(non_snake_case)]
//! A last note may ring past the end of the form into the tail without
//! lengthening the part (friction report: no direct way to ring a last note
//! past the form).

use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str};
use muz_types::CANONICAL_PPQ;

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile_source_str("probe.mz", src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

/// (onset, duration) in beats of every voicing of a part.
fn notes(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, f64)> {
    let beat = CANONICAL_PPQ as f64;
    ws.parts[part]
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, dur, .. }| (at.0 as f64 / beat, dur.0 as f64 / beat))
        .collect()
}

#[track_caller]
fn all_checks_pass(ws: &CompiledWorkspace) {
    assert!(!ws.check_assertions.is_empty());
    for c in &ws.check_assertions {
        assert!(c.passed, "line {}: {:?}", c.line, c.comparison);
    }
}

const HEAD: &str = "piece ring\nmeter 4/4\ntempo 120bpm\ntail 4s\nform a:1 b:1\n";

#[test]
fn a_lengthened_last_downbeat_rings_into_the_tail_and_keeps_the_span() {
    // The reported shape: the final downbeat simply written longer.
    let src = format!(
        "{HEAD}part p {{ score {{ | c4:w | g4:8 | }} }}\n\
         check p.span == 8beats\ncheck span(p) == section(\"b\").end\n"
    );
    let ws = ok(&src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    all_checks_pass(&ws);
    // The note keeps its written length, four beats into the tail.
    assert_eq!(notes(&ws, "p"), vec![(0.0, 4.0), (4.0, 8.0)]);
}

#[test]
fn the_same_holds_for_a_pattern_value_and_a_part_in_the_last_section() {
    let src = format!(
        "{HEAD}let ending = score {{ | g4:8 | }}\n\
         part p in b = ending\npart q in b {{ score {{ | c4:h e4:6 | }} }}\n\
         check p.span == 8beats\ncheck q.span == 8beats\n"
    );
    let ws = ok(&src);
    // `q`'s bar holds more than a 4/4 bar, which is still pointed out, but
    // nothing is reported past the form.
    assert!(
        ws.warnings.iter().all(|w| w.code != "W0311"),
        "{:#?}",
        ws.warnings
    );
    all_checks_pass(&ws);
    assert_eq!(notes(&ws, "p"), vec![(4.0, 8.0)]);
    assert_eq!(notes(&ws, "q"), vec![(4.0, 2.0), (6.0, 6.0)]);
}

#[test]
fn rests_past_the_form_and_notes_held_into_the_next_section_are_still_reported() {
    // Rests written past the end are not a note ringing on.
    let src = format!("{HEAD}part p in b {{ score {{ | g4:w | r:w | }} }}\n");
    let ws = ok(&src);
    assert!(
        ws.warnings.iter().any(|w| w.code == "W0311"),
        "{:#?}",
        ws.warnings
    );
    // Held across into the next section is not the tail.
    let src = format!("{HEAD}part p in a {{ score {{ | g4:8 | }} }}\n");
    let ws = ok(&src);
    assert!(
        ws.warnings.iter().any(|w| w.code == "W0311"),
        "{:#?}",
        ws.warnings
    );
}
