//! Repairs: a written time the performance layer refuses keeps its code on the way out of
//! `lower_part`, and a runaway onset from any timing modifier (not only `displace`) is an
//! error at that modifier.
#![allow(non_snake_case)]

use muz_perform::{PerformError, lower_part, lower_part_performed, performance_diagnostics};
use muz_score::{PartScore, PitchSpec, ScoreEvent, ToneAtom, compile_source_str};
use muz_types::{DefId, FormSpine, Meter, ScoreTick, SectionSpine, TempoCurve, TickSpan};
use std::collections::BTreeMap;

const HEAD: &str = "piece repairs\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n";

/// One section of `beats` beats at 120 bpm.
fn spine(beats: i64) -> FormSpine {
    let beat = ScoreTick::from_beats_exact(1, 1).unwrap();
    FormSpine {
        key: None,
        sections: vec![SectionSpine {
            id: "s".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(beat.0 * beats),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        part_overrides: BTreeMap::new(),
        section_keys: BTreeMap::new(),
        pickup_ticks: ScoreTick::ZERO,
        tail_s: None,
    }
}

#[test]
fn X_perform_a_note_written_more_than_a_day_in_keeps_its_code() {
    // At 120 bpm, beat 200,000 is 100,000 s from the start: past what a performed time
    // may be. `lower_part` used to turn this into a bare string (E0517 "could not shape").
    let beat = ScoreTick::from_beats_exact(1, 1).unwrap();
    let part = PartScore {
        part_id: "lead".into(),
        events: vec![ScoreEvent::Voicing {
            voicing_id: DefId(1),
            at: ScoreTick(beat.0 * 200_000),
            dur: beat,
            tones: vec![ToneAtom {
                id: DefId(2),
                pitch: PitchSpec::Midi(60.0),
                velocity: 0.8,
                tie_from: None,
            }],
            gate: 0.92,
        }],
        syllables: Vec::new(),
    };
    let spine = spine(400_000);
    let err = lower_part(&part, &spine).unwrap_err();
    assert!(
        matches!(
            err,
            PerformError::TimeOutOfRange {
                op: "voicing",
                tone_id: DefId(2),
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.code(), "E0519");
    let err = lower_part_performed(&part, None, &spine).unwrap_err();
    assert_eq!(err.code(), "E0519", "{err}");
}

#[test]
fn X_perform_a_runaway_groove_push_is_an_error_at_the_groove() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  \
         with swing(55%), groove([1e300s, 0ms], [], 1)\n}}\n"
    );
    let ws = compile_source_str("repairs.mz", &src).unwrap_or_else(|d| panic!("{d:#?}"));
    let found = performance_diagnostics(&ws);
    assert_eq!(found.len(), 1, "{found:#?}");
    let d = &found[0];
    let at = &src[d.span.start as usize..d.span.end as usize];
    assert_eq!(
        (d.code.as_str(), at),
        ("E0519", "groove([1e300s, 0ms], [], 1)")
    );
    assert!(d.message.contains("1e300 s"), "{}", d.message);
}

#[test]
fn X_perform_a_clause_gate_has_the_one_gate_range() {
    // A `with` clause used to refuse gates above 100% (E0358, "0.05 to 1") while the
    // message of the other check named 2 as the limit. 150% now lets a quarter note
    // (0.5 s) ring for 0.75 s, and 300% is refused with the range it breaks.
    let lead = |with: &str| {
        format!(
            "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q r:q r:h | }}\n  with {with}\n}}\n"
        )
    };
    let ws =
        compile_source_str("repairs.mz", &lead("gate(150%)")).unwrap_or_else(|d| panic!("{d:#?}"));
    let part = lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    assert!(
        (part.tones[0].release.0 - 0.75).abs() < 1e-9,
        "{:?}",
        part.tones
    );
    let errors = compile_source_str("repairs.mz", &lead("gate(300%)")).unwrap_err();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].code, "E0347", "{errors:#?}");
    assert!(
        errors[0].message.contains("between 0.01 and 2, found 3"),
        "{errors:#?}"
    );
}
