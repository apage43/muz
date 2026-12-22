//! The score rules (`range`, `monophonic`, `prosody`) judge the performed tones, after
//! every `with` modifier, and `monophonic` measures overlap in performed seconds.
#![allow(non_snake_case)]

use muz_gates::{StaticCheckInput, evaluate_static_checks, performed_parts};
use muz_score::compile_source_str;
use muz_types::{GateDetail, GateMetric, GateSeverity};

const HEAD: &str = "piece rules\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n";

/// The `range` and `monophonic` metrics of a mono lead playing four quarter notes (or
/// `score`) with `with`, checked against `monophonic(1/32beats), range(C4..C5)`.
fn rules(score: &str, with: &str) -> (GateMetric, GateMetric) {
    let src = format!(
        "{HEAD}part lead in a : MonoLegato {{\n  score {{ {score} }}\n  with {with}\n}}\n\
         check lead: monophonic(1/32beats), range(C4..C5)\n"
    );
    let ws = compile_source_str("rules.mz", &src).unwrap_or_else(|d| panic!("{d:#?}"));
    let plan = muz_perform::PerformancePlan::new(&ws, &ws.topology);
    let performed = performed_parts(&plan).unwrap();
    let metrics = evaluate_static_checks(&StaticCheckInput {
        topology: &ws.topology,
        parts: &ws.parts,
        performed: &performed,
        assertions: &[],
        root_dir: &ws.source.root_dir,
    });
    let find = |id: &str| {
        metrics
            .iter()
            .find(|m| m.gate_id == id)
            .unwrap_or_else(|| panic!("no {id}: {metrics:#?}"))
            .clone()
    };
    (find("range"), find("monophonic"))
}

const LINE: &str = "| c4:q d4:q e4:q f4:q |";

#[test]
fn X_perform_legato_notes_pass_both_rules() {
    let (range, mono) = rules(LINE, "gate(100%)");
    assert_eq!(range.severity, GateSeverity::Pass, "{range:?}");
    assert_eq!(mono.severity, GateSeverity::Pass, "{mono:?}");
    assert_eq!(mono.value, 0.0);
    // The tolerance is 1/32 beat in seconds at 120 bpm.
    assert!(
        (mono.threshold.unwrap() - 0.5 / 32.0).abs() < 1e-9,
        "{mono:?}"
    );
}

#[test]
fn X_perform_release_tones_overlap_and_leave_the_range() {
    // Each release tone, two octaves up, sounds for 400 ms from its note's note-off,
    // which is where the next note starts.
    let (range, mono) = rules(LINE, "gate(100%), releases(24, 0.5, 400ms)");
    assert_eq!(range.severity, GateSeverity::Fail, "{range:?}");
    assert_eq!(range.value, 89.0, "the release tone of F4 is F6");
    assert_eq!(mono.severity, GateSeverity::Fail, "{mono:?}");
    assert!((mono.value - 0.4).abs() < 1e-9, "{mono:?}");
    assert!(matches!(mono.detail, Some(GateDetail::Notes(ref n)) if n.len() == 1));
}

#[test]
fn X_perform_a_groove_push_overlaps_the_next_note() {
    // The first beat of every pair is pushed 200 ms into the second.
    let (range, mono) = rules(LINE, "gate(100%), groove([200ms, 0ms], [], 1)");
    assert_eq!(range.severity, GateSeverity::Pass, "{range:?}");
    assert_eq!(mono.severity, GateSeverity::Fail, "{mono:?}");
    assert!((mono.value - 0.2).abs() < 1e-12, "{mono:?}");
}

#[test]
fn X_perform_a_tied_note_continues_the_one_it_is_tied_from() {
    use muz_perform::PerformedTone;
    use muz_types::{DefId, FormSpine, ScoreTick, Seconds, TickSpan, TieFrom};
    let tone = |id: u64, onset: f64, release: f64, tie_from: Option<TieFrom>| PerformedTone {
        tone_id: DefId(id),
        voicing_id: DefId(id),
        tick_span: TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick::ZERO,
        },
        onset: Seconds(onset),
        release: Seconds(release),
        pitch_midi: 60.0,
        velocity: 0.8,
        tie_from,
        phones: Vec::new(),
        lyric: String::new(),
    };
    let spine = FormSpine::default();
    let tie = Some(TieFrom {
        prev_tone: DefId(1),
        glide: Seconds(0.05),
    });
    // The second note glides on from the first, which rings 100 ms into it.
    let tied = [tone(1, 0.0, 0.6, None), tone(2, 0.5, 1.0, tie)];
    let m = muz_gates::check_monophonic("lead", &tied, &spine, 0);
    assert_eq!(m.severity, GateSeverity::Pass, "{m:?}");
    let apart = [tone(1, 0.0, 0.6, None), tone(2, 0.5, 1.0, None)];
    let m = muz_gates::check_monophonic("lead", &apart, &spine, 0);
    assert_eq!(m.severity, GateSeverity::Fail, "{m:?}");
    assert!((m.value - 0.1).abs() < 1e-9, "{m:?}");
}

#[test]
fn X_perform_a_written_pitch_outside_the_range_still_fails() {
    let (range, _) = rules("| c4:q d4:q e6:q f4:q |", "gate(100%)");
    assert_eq!(range.severity, GateSeverity::Fail, "{range:?}");
}

/// A track named like a part it does not play is still the track.
#[test]
fn a_target_that_names_a_track_and_another_part_means_the_track() {
    let src = format!(
        "{HEAD}part bass in a : Poly {{ score {{ | c2:w | }} }}\n\
         part solo in a : Poly {{ score {{ | c6:w | }} }}\n\
         track bass = solo -> synth.studio() -> master\n\
         track low = bass -> synth.studio() -> master\n\
         check bass: range(C6..C6)\ncheck solo: range(C6..C6)\ncheck low: range(C2..C2)\n"
    );
    let ws = compile_source_str("rules.mz", &src).unwrap_or_else(|d| panic!("{d:#?}"));
    let plan = muz_perform::PerformancePlan::new(&ws, &ws.topology);
    let performed = performed_parts(&plan).unwrap();
    let metrics = evaluate_static_checks(&StaticCheckInput {
        topology: &ws.topology,
        parts: &ws.parts,
        performed: &performed,
        assertions: &[],
        root_dir: &ws.source.root_dir,
    });
    let ranges: Vec<_> = metrics.iter().filter(|m| m.gate_id == "range").collect();
    assert_eq!(ranges.len(), 3);
    for m in ranges {
        assert_eq!(m.severity, GateSeverity::Pass, "{m:?}");
    }
}
