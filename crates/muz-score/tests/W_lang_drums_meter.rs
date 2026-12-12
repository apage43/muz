#![allow(non_snake_case)]
//! A `drums { }` value placed in bars of a meter other than the default is laid
//! out in the meter of those bars, like the same lanes written in the part.

use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str};
use muz_types::CANONICAL_PPQ;

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile_source_str("probe.mz", src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

/// (onset in eighth notes, duration in eighth notes) of every voicing of a part.
fn hits(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, f64)> {
    let eighth = CANONICAL_PPQ as f64 / 2.0;
    ws.parts[part]
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, dur, .. }| (at.0 as f64 / eighth, dur.0 as f64 / eighth))
        .collect()
}

fn codes(ws: &CompiledWorkspace) -> Vec<&str> {
    ws.warnings.iter().map(|w| w.code.as_str()).collect()
}

const HEAD: &str = "piece d\nmeter 4/4, b: 7/8\nform a:1 b:2\n\
                    let groove = drums { | kick: x . . x . . . | }\n";

#[test]
fn a_drum_value_in_a_seven_eight_section_has_seven_eight_bars() {
    let src = format!("{HEAD}part k in b = groove * 2\n");
    let ws = ok(&src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    // Section `b` starts after one 4/4 bar (8 eighths); each 7/8 bar has seven
    // steps of an eighth, hits on steps 1 and 4.
    assert_eq!(
        hits(&ws, "k"),
        vec![(8.0, 1.0), (11.0, 1.0), (15.0, 1.0), (18.0, 1.0)]
    );
}

#[test]
fn the_value_matches_the_same_lanes_written_in_the_part() {
    let value = ok(&format!("{HEAD}part k in b = groove.repeat(2)\n"));
    let block = ok(&format!(
        "{HEAD}part k in b {{ drums {{ | kick: x . . x . . . | * 2 }} }}\n"
    ));
    assert_eq!(hits(&value, "k"), hits(&block, "k"));
    let perf = &value.parts["k"].performance;
    assert_eq!(perf.tone_calls.len(), 4);
    assert!(perf.tone_calls.values().all(|sites| sites.len() == 2));
}

#[test]
fn sequences_and_modifiers_keep_the_meter_of_the_place() {
    let src = format!(
        "{HEAD}let fill = drums {{ | snare: x x x x x x x | }}\n\
         part k in b = seq([groove, fill]).with(humanize(timing = 2ms))\n"
    );
    let ws = ok(&src);
    let onsets: Vec<f64> = hits(&ws, "k").into_iter().map(|(at, _)| at).collect();
    assert_eq!(
        onsets,
        vec![8.0, 11.0, 15.0, 16.0, 17.0, 18.0, 19.0, 20.0, 21.0]
    );
    assert_eq!(ws.parts["k"].performance.scopes.len(), 1);
}

#[test]
fn a_whole_form_drum_value_follows_each_bar_of_the_form() {
    let src = "piece d\nmeter 4/4, b: 7/8\nform a:1 b:1\n\
               let beat = drums { | hat: x x x x x x x x | * 1 | hat: x x x x x x x | * 1 }\n\
               part h = beat\n";
    let ws = ok(src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    let onsets: Vec<f64> = hits(&ws, "h").into_iter().map(|(at, _)| at).collect();
    // Eight steps fill the 4/4 bar in eighths, then
    // seven steps fill the 7/8 bar in eighths.
    assert_eq!(onsets, (0..15).map(f64::from).collect::<Vec<_>>());
}

#[test]
fn steps_that_fit_no_bar_of_the_place_still_warn() {
    let src = "piece d\nmeter 4/4, b: 7/8\nform a:1 b:1\n\
               let odd = drums { | kick: x . . . . | }\npart k in b = odd\n";
    let ws = ok(src);
    let uneven: Vec<_> = ws.warnings.iter().filter(|w| w.code == "W0314").collect();
    assert!(
        uneven.iter().any(|w| w.message.contains("7/8")),
        "{:#?}",
        ws.warnings
    );
    // Seven steps fit the piece's 7/8 bars, so the value itself is not warned.
    let ws = ok(&format!("{HEAD}part k in b = groove\n"));
    assert!(!codes(&ws).contains(&"W0314"), "{:#?}", ws.warnings);
}

#[test]
fn a_value_whose_notes_were_changed_keeps_its_default_meter_layout() {
    // Only an unchanged value is laid out again; a changed one is placed as
    // written and its overrun is reported.
    let src = format!("{HEAD}part k in b = groove.tag(\"x\") * 2\n");
    let ws = ok(&src);
    assert!(codes(&ws).contains(&"W0311"), "{:#?}", ws.warnings);
}
