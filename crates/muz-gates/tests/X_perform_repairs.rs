//! The prosody rule judges performed tones as well: a `with` modifier that joins two sung
//! phrases across their rest makes one breath too long.
#![allow(non_snake_case)]

use muz_gates::{StaticCheckInput, evaluate_static_checks, performed_parts};
use muz_score::compile_source_str;
use muz_types::{GateMetric, GateSeverity};

/// The `prosody.max_phrase` metric of a sung line of two phrases (each a bar of four
/// quarter notes, 2 s at 120 bpm, apart by a half-bar rest), played `with`.
fn max_phrase(with: &str) -> GateMetric {
    let src = format!(
        "piece breath\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:3\n\
         part vox in a : Vocal(voice = \"alto\", mode = Melody) {{\n  \
         score {{ | c4:q d4:q e4:q f4:q | r:h r:h | c4:q d4:q e4:q f4:q | }}\n  \
         lyrics \"one two three four five six se ven\"\n  with {with}\n}}\n\
         check vox: prosody(max_phrase = 2.5s)\n"
    );
    let ws = compile_source_str("breath.mz", &src).unwrap_or_else(|d| panic!("{d:#?}"));
    let plan = muz_perform::PerformancePlan::new(&ws, &ws.topology);
    let performed = performed_parts(&plan).unwrap();
    let metrics = evaluate_static_checks(&StaticCheckInput {
        topology: &ws.topology,
        parts: &ws.parts,
        performed: &performed,
        assertions: &[],
        root_dir: &ws.source.root_dir,
    });
    metrics
        .into_iter()
        .find(|m| m.gate_id == "prosody.max_phrase")
        .unwrap_or_else(|| panic!("no prosody.max_phrase"))
}

#[test]
fn X_perform_prosody_measures_phrases_as_performed() {
    let written = max_phrase("gate(100%)");
    assert_eq!(written.severity, GateSeverity::Pass, "{written:?}");
    // The last note of the first phrase now rings through the rest into the second.
    let joined = max_phrase("gate(100%), releases(0, 0.5, 2s)");
    assert_eq!(joined.severity, GateSeverity::Fail, "{joined:?}");
    assert!(joined.value > 5.9, "{joined:?}");
}
