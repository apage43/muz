//! `with` modifiers in the performance layer: errors propagate, written order is honoured,
//! a clause reaches only its own declaration, and swing/groove/rubato follow the bar.
#![allow(non_snake_case)]

use muz_perform::{
    MAX_START_CLAMP_S, PartClock, PerformError, PerformProgram, PerformWarning, PerformedPart,
    PerformedTone, apply_part_performance, builtin, lower_part_performed,
};
use muz_score::{
    CompiledWorkspace, ModifierError, PartPerformanceData, PerformModifier, compile_source_str,
};
use muz_types::{
    CANONICAL_PPQ, DefId, FormSpine, Meter, ScoreTick, Seconds, SectionSpine, TempoCurve, TickSpan,
};

const BEAT: i64 = CANONICAL_PPQ;

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn perform(ws: &CompiledWorkspace, part: &str) -> PerformedPart {
    lower_part_performed(
        &ws.parts[part],
        ws.part_performance.get(part),
        &ws.topology.spine,
    )
    .unwrap()
}

/// Performed onset of the written tone that starts at `tick` (not a grace or roll hit).
fn onset_at(part: &PerformedPart, tick: i64) -> f64 {
    let found: Vec<_> = part
        .tones
        .iter()
        .filter(|t| t.tick_span.start.0 == tick)
        .collect();
    assert_eq!(found.len(), 1, "one tone at tick {tick}");
    found[0].onset.0
}

fn tone(id: u64, onset: f64) -> PerformedTone {
    let start = ScoreTick((onset * 2.0 * BEAT as f64) as i64);
    PerformedTone {
        tone_id: DefId(id),
        voicing_id: DefId(1000 + id),
        tick_span: TickSpan {
            start,
            end: ScoreTick(start.0 + BEAT),
        },
        onset: Seconds(onset),
        release: Seconds(onset + 0.4),
        pitch_midi: 60.0,
        velocity: 0.8,
        tie_from: None,
        phones: Vec::new(),
        lyric: String::new(),
    }
}

fn four_four(bars: i64) -> FormSpine {
    FormSpine {
        sections: vec![SectionSpine {
            id: "s".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(bars * 4 * BEAT),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..Default::default()
    }
}

fn part_wide(modifiers: Vec<PerformModifier>) -> PartPerformanceData {
    PartPerformanceData {
        modifiers,
        ..Default::default()
    }
}

#[test]
fn a_bad_modifier_fails_the_part_instead_of_disabling_the_others() {
    let spine = four_four(1);
    let perf = part_wide(vec![
        PerformModifier::Swing {
            ratio: 0.62,
            grid_beats: 0.5,
            anchor: muz_score::SwingAnchor::Bar,
            phase_beats: 0.0,
        },
        PerformModifier::Displace {
            offset_s: f64::INFINITY,
        },
    ]);
    let mut tones = vec![tone(1, 0.0), tone(2, 0.25)];
    let err = apply_part_performance(&mut tones, &perf, "lead", &spine).unwrap_err();
    assert!(
        matches!(
            err,
            PerformError::Modifier(ModifierError::OutOfRange {
                modifier: "displace",
                arg: "offset",
                ..
            })
        ),
        "{err:?}"
    );
    assert_eq!(err.code(), "E0358");

    // The program itself reports the operand it rejects.
    let program = PerformProgram::new(vec![builtin::displace(f64::NAN)], Vec::new());
    assert_eq!(
        program.execute(
            &mut tones,
            &PartClock::new(&spine, "lead"),
            &mut Default::default()
        ),
        Err(PerformError::InvalidOperand { op: "const" })
    );
}

#[test]
fn modifiers_run_in_the_order_they_are_written() {
    let piece = |with: &str| {
        compile(&format!(
            "piece order\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with {with}\n}}\n"
        ))
    };

    // Humanize before flam: each grace note sits exactly 30 ms ahead of its jittered note.
    // Flam before humanize: the grace notes are jittered on their own.
    let grace_gaps = |with: &str| -> Vec<f64> {
        let part = perform(&piece(with), "lead");
        assert_eq!(part.tones.len(), 8);
        (1..4)
            .map(|beat| {
                let at: Vec<_> = part
                    .tones
                    .iter()
                    .filter(|t| t.tick_span.start.0 == beat * BEAT)
                    .collect();
                (at[0].onset.0 - at[1].onset.0).abs()
            })
            .collect()
    };
    for gap in grace_gaps("humanize(time = 10ms, vel = 0%), flam(30ms)") {
        assert!((gap - 0.030).abs() < 1e-9, "{gap}");
    }
    assert!(
        grace_gaps("flam(30ms), humanize(time = 10ms, vel = 0%)")
            .iter()
            .any(|gap| (gap - 0.030).abs() > 1e-4)
    );

    // Velocity: scaling then jitter is not jitter then scaling.
    let velocities = |with: &str| -> Vec<f32> {
        perform(&piece(with), "lead")
            .tones
            .iter()
            .map(|t| t.velocity)
            .collect()
    };
    let scaled_first = velocities("dynamics(0.2, 1.0), humanize(time = 0ms, vel = 30%)");
    let jitter_first = velocities("humanize(time = 0ms, vel = 30%), dynamics(0.2, 1.0)");
    assert_ne!(scaled_first, jitter_first);
    // Jitter first: the opening note is scaled to a fifth afterwards, so it stays under 0.22.
    assert!(jitter_first[0] <= 0.22 + 1e-6, "{jitter_first:?}");
}

const ODD_BAR: &str = "piece odd\nmeter 4/4, a#1: 7/8\ntempo 120bpm\nform a:1 b:1\npart lead in a : Poly {\n  score { | c4:e d4:e e4:e f4:e g4:e a4:e b4:e | }\n}\npart lead in b : Poly {\n  score { | c4:e d4:e e4:e f4:e g4:e a4:e b4:e c5:e | }\n  with WITH\n}\n";

/// Section `b` starts after one 7/8 bar: tick 3.5 beats, 1.75 s at 120 bpm.
const B_START: i64 = 7 * BEAT / 2;

#[test]
fn swing_groove_and_rubato_keep_their_phase_after_an_odd_bar() {
    let b = |with: &str| perform(&compile(&ODD_BAR.replace("WITH", with)), "lead");
    let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "{a} vs {b}");

    let swung = b("swing(66%)");
    close(onset_at(&swung, B_START), 1.75);
    close(onset_at(&swung, B_START + BEAT / 2), 1.75 + 0.66 * 0.5);
    close(onset_at(&swung, B_START + BEAT), 2.25);
    close(onset_at(&swung, B_START + 3 * BEAT / 2), 2.25 + 0.66 * 0.5);

    let grooved = b("groove([0ms, 40ms], [], 0.5)");
    close(onset_at(&grooved, B_START), 1.75);
    close(onset_at(&grooved, B_START + BEAT / 2), 2.0 + 0.040);

    // Rubato is zero on the section's downbeat and peaks a quarter period in.
    let pulled = b("rubato(50ms, 4)");
    close(onset_at(&pulled, B_START), 1.75);
    close(onset_at(&pulled, B_START + BEAT), 2.25 + 0.050);

    // A swing written on `b` leaves the 7/8 section straight.
    close(onset_at(&swung, BEAT / 2), 0.25);
}

#[test]
fn bar_positions_follow_meter_changes_inside_a_section() {
    let seven_eight = 7 * BEAT / 2;
    let spine = FormSpine {
        sections: vec![SectionSpine {
            id: "s".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(4 * BEAT + seven_eight + 8 * BEAT),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: vec![
                (ScoreTick(4 * BEAT), Meter { beats: 7, unit: 8 }),
                (
                    ScoreTick(4 * BEAT + seven_eight),
                    Meter { beats: 4, unit: 4 },
                ),
            ],
        }],
        ..Default::default()
    };
    let clock = PartClock::new(&spine, "lead");
    let third_bar = 4 * BEAT + seven_eight;
    let at = clock.locate(ScoreTick(third_bar));
    assert_eq!((at.in_bar, at.bar_ticks, at.bar_in_run), (0, 4 * BEAT, 0));
    let at = clock.locate(ScoreTick(third_bar + 4 * BEAT + BEAT));
    assert_eq!((at.in_bar, at.bar_in_run), (BEAT, 1));
    assert_eq!(clock.locate(ScoreTick(4 * BEAT)).bar_ticks, seven_eight);

    // A tick before the first section reads that section's grid, not the last one's.
    let mut late_start = spine.clone();
    late_start.sections[0].span.start = ScoreTick(4 * BEAT);
    late_start.sections[0].meter_changes.clear();
    late_start.sections.push(SectionSpine {
        id: "t".into(),
        span: TickSpan {
            start: late_start.sections[0].span.end,
            end: ScoreTick(late_start.sections[0].span.end.0 + seven_eight),
        },
        meter: Meter { beats: 7, unit: 8 },
        ..late_start.sections[0].clone()
    });
    let at = PartClock::new(&late_start, "lead").locate(ScoreTick(BEAT));
    assert_eq!((at.in_bar, at.bar_ticks), (BEAT, 4 * BEAT));

    // The bar accent lands on the downbeat after the 7/8 bar, not a half-beat late.
    let perf = part_wide(vec![PerformModifier::AccentBarStart { boost: 0.1 }]);
    let mut tones = vec![tone(1, 0.0), tone(2, 0.0)];
    tones[0].tick_span.start = ScoreTick(third_bar);
    tones[1].tick_span.start = ScoreTick(8 * BEAT);
    apply_part_performance(&mut tones, &perf, "lead", &spine).unwrap();
    assert!((tones[0].velocity - 0.9).abs() < 1e-6);
    assert!((tones[1].velocity - 0.8).abs() < 1e-6);
}

#[test]
fn a_with_clause_reaches_only_its_own_declaration_once_per_occurrence() {
    let ws = compile(
        "piece scope\nmeter 4/4\ntempo 120bpm\nform a:1 b:1 a:1\npart lead in a : Poly {\n  score { | c4:q d4:q e4:q f4:q | }\n  with displace(10ms), roll(2)\n}\npart lead in b : Poly {\n  score { | g4:q a4:q b4:q c5:q | }\n}\n",
    );
    let perf = &ws.part_performance["lead"];
    assert!(perf.modifiers.is_empty());
    assert_eq!(perf.scopes.len(), 2, "one scope per occurrence of `a`");
    for scope in &perf.scopes {
        assert_eq!(scope.modifiers.len(), 2);
        assert_eq!(scope.tones.len(), 4);
    }

    let part = perform(&ws, "lead");
    // 4 notes rolled into 2 hits in each `a`, 4 plain notes in `b`.
    assert_eq!(part.tones.len(), 8 + 4 + 8);
    let first = part
        .tones
        .iter()
        .map(|t| t.onset.0)
        .fold(f64::INFINITY, f64::min);
    assert!(
        (first - 0.010).abs() < 1e-9,
        "displaced once, not twice: {first}"
    );
    // Section `b` (beats 4..8, 2.0 s on) is neither displaced nor rolled.
    for beat in 4..8 {
        assert!((onset_at(&part, beat * BEAT) - beat as f64 * 0.5).abs() < 1e-9);
    }
}

#[test]
fn the_shipped_band_example_humanizes_each_section_by_its_own_amount() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/centrifuge_band.mz"
    );
    let ws =
        muz_score::compile_target(std::path::Path::new(path)).unwrap_or_else(|d| panic!("{d:#?}"));
    let spine = &ws.topology.spine;
    let mut checked = 0;
    for (part_id, score) in &ws.parts {
        let Some(perf) = ws.part_performance.get(part_id) else {
            continue;
        };
        let widest = perf
            .all_modifiers()
            .filter_map(|m| match m {
                PerformModifier::Humanize { timing_s, .. } => Some(*timing_s),
                _ => None,
            })
            .fold(0.0, f64::max);
        if widest == 0.0 || perf.all_modifiers().count() != perf.scopes.len() {
            continue;
        }
        let part = lower_part_performed(score, Some(perf), spine).unwrap();
        for t in &part.tones {
            let nominal = spine.ticks_to_seconds(t.tick_span.start).0;
            assert!(
                (t.onset.0 - nominal).abs() <= widest + 1e-9,
                "{part_id}: {} s off a {widest} s humanize",
                t.onset.0 - nominal
            );
            checked += 1;
        }
    }
    assert!(checked > 100, "the drum part is humanized: {checked}");
}

#[test]
fn humanize_is_centred_at_the_start_and_larger_pushes_are_refused() {
    let spine = four_four(4);
    // Many tones on the first downbeat: none may be pushed late to make room for jitter.
    let mut tones: Vec<_> = (0..32).map(|i| tone(i, 0.0)).collect();
    tones.extend((32..64).map(|i| tone(i, 2.0)));
    let humanize = part_wide(vec![PerformModifier::Humanize {
        timing_s: 0.020,
        velocity: 0.0,
        seed: 1,
    }]);
    let outcome = apply_part_performance(&mut tones, &humanize, "lead", &spine).unwrap();
    assert!(outcome.warnings.is_empty());
    assert!(tones[..32].iter().all(|t| t.onset.0 == 0.0));
    let shifts: Vec<f64> = tones[32..].iter().map(|t| t.onset.0 - 2.0).collect();
    assert!(shifts.iter().all(|s| s.abs() <= 0.020));
    assert!(shifts.iter().any(|s| *s > 0.002) && shifts.iter().any(|s| *s < -0.002));

    // A pocket push on the first downbeat saturates at zero and says so.
    let mut tones = vec![tone(1, 0.0), tone(2, 0.5)];
    let push = part_wide(vec![PerformModifier::Displace { offset_s: -0.004 }]);
    let outcome = apply_part_performance(&mut tones, &push, "lead", &spine).unwrap();
    assert_eq!(tones[0].onset.0, 0.0);
    assert!((tones[1].onset.0 - 0.496).abs() < 1e-12);
    assert_eq!(
        outcome.warnings,
        vec![PerformWarning::ClampedAtStart {
            modifier: "displace",
            tone_id: DefId(1),
            lost_s: 0.004
        }]
    );

    // Anything larger would fold notes onto time zero, so it is an error.
    let mut tones = vec![tone(1, 0.0), tone(2, 0.5), tone(3, 1.0)];
    let far = part_wide(vec![PerformModifier::Displace { offset_s: -2.0 }]);
    let err = apply_part_performance(&mut tones, &far, "lead", &spine).unwrap_err();
    assert!(
        matches!(
            err,
            PerformError::OnsetBeforeStart {
                modifier: "displace",
                tone_id: DefId(1),
                onset_s
            } if onset_s == -2.0 && -onset_s > MAX_START_CLAMP_S
        ),
        "{err:?}"
    );
    assert_eq!(err.code(), "E0518");
}

#[test]
fn dynamics_ramp_runs_from_the_earliest_to_the_latest_onset() {
    let spine = four_four(1);
    // Tones handed over latest-first, as a reordering modifier can leave them.
    let mut tones = vec![tone(3, 1.0), tone(2, 0.5), tone(1, 0.0)];
    let perf = part_wide(vec![PerformModifier::Dynamics {
        start_scale: 0.5,
        end_scale: 1.0,
    }]);
    apply_part_performance(&mut tones, &perf, "lead", &spine).unwrap();
    let velocity = |id: u64| {
        tones
            .iter()
            .find(|t| t.tone_id == DefId(id))
            .unwrap()
            .velocity
    };
    assert!((velocity(1) - 0.4).abs() < 1e-6);
    assert!((velocity(2) - 0.6).abs() < 1e-6);
    assert!((velocity(3) - 0.8).abs() < 1e-6);
}

#[test]
fn humanisation_of_a_note_depends_only_on_its_own_ids() {
    let spine = four_four(4);
    let perf = part_wide(vec![
        PerformModifier::Flam {
            grace_offset_s: 0.030,
            velocity_scale: 0.5,
        },
        PerformModifier::Humanize {
            timing_s: 0.010,
            velocity: 0.1,
            seed: 7,
        },
    ]);
    // Everything derived from tone 42: the note itself and its grace note.
    let family = |tones: &[PerformedTone]| -> Vec<(f64, f32)> {
        tones
            .iter()
            .filter(|t| t.tick_span.start == ScoreTick(4 * BEAT))
            .map(|t| (t.onset.0, t.velocity))
            .collect()
    };
    let mut alone = vec![tone(42, 2.0)];
    apply_part_performance(&mut alone, &perf, "lead", &spine).unwrap();
    let mut crowded = vec![tone(7, 0.5), tone(8, 1.0), tone(42, 2.0), tone(9, 3.0)];
    apply_part_performance(&mut crowded, &perf, "lead", &spine).unwrap();
    assert_eq!(family(&alone).len(), 2);
    assert_eq!(family(&alone), family(&crowded));
}

#[test]
fn performance_problems_reach_check_as_diagnostics() {
    use muz_types::DiagnosticSeverity::{Error, Warning};
    let found = |with: &str| -> Vec<(String, muz_types::DiagnosticSeverity)> {
        let ws = compile(&format!(
            "piece diag\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with {with}\n}}\n"
        ));
        muz_perform::performance_diagnostics(&ws)
            .into_iter()
            .map(|d| {
                assert!(d.message.starts_with("part `lead`: "), "{}", d.message);
                (d.code.to_string(), d.severity)
            })
            .collect()
    };
    assert!(found("pocket(4ms)").is_empty());
    assert_eq!(found("pocket(-4ms)"), [("W0358".to_owned(), Warning)]);
    assert_eq!(found("pocket(-1s)"), [("E0518".to_owned(), Error)]);
}
