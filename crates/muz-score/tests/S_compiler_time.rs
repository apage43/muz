#![allow(non_snake_case)]
//! The timeline: each section's bar table, tempo ramps, the pickup bar,
//! duplicate and per-section spine declarations, part-local scopes in JSON,
//! and lyrics on that timeline.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str, compile_target};
use muz_types::{CANONICAL_PPQ, Diagnostic, FormSpine, ScoreTick};
use std::path::Path;

const BEAT: i64 = CANONICAL_PPQ;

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

fn beats(t: ScoreTick) -> f64 {
    t.0 as f64 / BEAT as f64
}

/// (onset in beats, MIDI pitches) of every voicing of a part.
fn notes(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, Vec<i32>)> {
    ws.parts[part]
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, tones, .. }| {
            let pitches = tones
                .iter()
                .map(|t| match &t.pitch {
                    PitchSpec::Midi(m) => *m as i32,
                    other => panic!("unexpected pitch {other:?}"),
                })
                .collect();
            (beats(*at), pitches)
        })
        .collect()
}

fn spine(ws: &CompiledWorkspace) -> &FormSpine {
    &ws.topology.spine
}

/// (id, start beat, end beat) of every section.
fn sections(ws: &CompiledWorkspace) -> Vec<(String, f64, f64)> {
    spine(ws)
        .sections
        .iter()
        .map(|s| (s.id.clone(), beats(s.span.start), beats(s.span.end)))
        .collect()
}

// ------------------------------------------------- part-local scopes in JSON

#[test]
fn a_spine_with_part_local_meter_and_harmony_serialises_to_json() {
    let ws = ok("piece p\nform a:2\nharmony a = | C | G |\n\
         part poly in a : Poly { meter 5/8\n harmony | Am | F |\n score { | c4:q. e4:q | d4:q. f4:q | } }\n");
    let json = serde_json::to_value(&ws.topology).expect("topology serialises");
    let overrides = &json["spine"]["part_overrides"];
    assert_eq!(overrides[0]["section"], "a#1");
    assert_eq!(overrides[0]["part"], "poly");
    assert_eq!(overrides[0]["scope"]["local_meter"]["beats"], 5);
    let back: FormSpine = serde_json::from_value(json["spine"].clone()).expect("spine reads back");
    assert_eq!(&back, spine(&ws));
}

#[test]
fn the_shipped_multi_file_example_serialises_to_json() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/polyrhythm_etude");
    let ws = compile_target(&root).unwrap_or_else(|d| panic!("{d:#?}"));
    assert!(!spine(&ws).part_overrides.is_empty());
    serde_json::to_string(&ws.topology).expect("topology serialises");
}
