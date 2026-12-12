//! Modifiers run in the order they are written, `gate` and `strum` included; velocity
//! smoothing has a modifier; a runaway timing modifier is an error with a span; notes
//! pushed past the end of the render are a warning naming them; messages show readable
//! numbers with units.
#![allow(non_snake_case)]

use muz_perform::{
    PartClock, PerformError, PerformProgram, PerformanceOutcome, PerformedPart, PerformedTone,
    builtin, lower_part_performed, performance_diagnostics,
};
use muz_score::perform_fn::FnFault;
use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::{Diagnostic, DiagnosticSeverity};

const HEAD: &str = "piece order\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n";

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("order.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn perform(src: &str) -> PerformedPart {
    let ws = compile(src);
    lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

/// The lead part playing `score` with the `with` clause `with`.
fn lead(score: &str, with: &str) -> String {
    format!("{HEAD}part lead in a : Poly {{\n  score {{ {score} }}\n  with {with}\n}}\n")
}

fn tone(part: &PerformedPart, pitch: f64) -> &PerformedTone {
    part.tones
        .iter()
        .find(|t| t.pitch_midi == pitch)
        .unwrap_or_else(|| panic!("no tone at {pitch}: {:?}", part.tones))
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

/// Diagnostics of `src` with the source text each points at.
fn diagnostics(src: &str) -> Vec<(Diagnostic, String)> {
    let ws = compile(src);
    performance_diagnostics(&ws)
        .into_iter()
        .map(|d| {
            let at = src[d.span.start as usize..d.span.end as usize].to_owned();
            (d, at)
        })
        .collect()
}

#[test]
fn X_perform_gate_runs_where_it_is_written_relative_to_releases() {
    // A quarter note is 0.5 s at 120 bpm. Gate first: the notes end at 0.25 s and the
    // release tones (an octave up) start there.
    let gate_first = perform(&lead(
        "| c4:q d4:q e4:q f4:q |",
        "gate(50%), releases(12, 0.5, 100ms)",
    ));
    assert!(close(tone(&gate_first, 60.0).release.0, 0.25));
    assert!(close(tone(&gate_first, 72.0).onset.0, 0.25));
    // Releases first: the release tones start at the written note-off (92% of the note),
    // and the gate then shortens every tone that exists, release tones included.
    let releases_first = perform(&lead(
        "| c4:q d4:q e4:q f4:q |",
        "releases(12, 0.5, 100ms), gate(50%)",
    ));
    assert!(close(tone(&releases_first, 60.0).release.0, 0.25));
    let release_tone = tone(&releases_first, 72.0);
    assert!(close(release_tone.onset.0, 0.46), "{release_tone:?}");
    assert!(close(
        release_tone.release.0 - release_tone.onset.0,
        0.1 * 0.5 / 0.92
    ));
}

#[test]
fn X_perform_strum_runs_where_it_is_written_relative_to_gate() {
    // A half-note chord: 1 s, written gate 92%.
    let gate_first = perform(&lead("| [c4 e4 g4]:h r:h |", "gate(50%), strum(down 20ms)"));
    let g = tone(&gate_first, 67.0);
    assert!(close(g.onset.0, 0.04) && close(g.release.0, 0.5), "{g:?}");
    // Strum first: the gate then scales the length each strummed tone has.
    let strum_first = perform(&lead("| [c4 e4 g4]:h r:h |", "strum(down 20ms), gate(50%)"));
    let g = tone(&strum_first, 67.0);
    assert!(close(g.onset.0, 0.04), "{g:?}");
    assert!(
        close(g.release.0, 0.04 + (0.92 - 0.04) * 0.5 / 0.92),
        "{g:?}"
    );
}

#[test]
fn X_perform_strum_up_starts_on_the_highest_tone_and_ends_in_onset_order() {
    let part = perform(&lead("| [c4 e4 g4]:h r:h |", "strum(up 10ms)"));
    assert!(close(tone(&part, 67.0).onset.0, 0.0));
    assert!(close(tone(&part, 64.0).onset.0, 0.01));
    assert!(close(tone(&part, 60.0).onset.0, 0.02));
    // Note-offs stay where the score put them.
    assert!(part.tones.iter().all(|t| close(t.release.0, 0.92)));
    let onsets: Vec<f64> = part.tones.iter().map(|t| t.onset.0).collect();
    assert!(onsets.windows(2).all(|w| w[0] <= w[1]), "{onsets:?}");
}

#[test]
fn X_perform_a_pattern_gate_is_a_program_too() {
    let src =
        format!("{HEAD}part lead in a : Poly = score {{ | c4:q r:q r:h | }}.with(gate(50%))\n");
    let part = perform(&src);
    assert!(close(tone(&part, 60.0).release.0, 0.25), "{:?}", part.tones);
}

#[test]
fn X_perform_smooth_velocity_moves_each_velocity_towards_its_neighbours() {
    let base = perform(&lead("| c4:q d4:q e4:q f4:q |", "accent_bar_start(30%)"));
    let smooth = perform(&lead(
        "| c4:q d4:q e4:q f4:q |",
        "accent_bar_start(30%), smooth_velocity(100%)",
    ));
    let v: Vec<f64> = base.tones.iter().map(|t| f64::from(t.velocity)).collect();
    let got: Vec<f64> = smooth.tones.iter().map(|t| f64::from(t.velocity)).collect();
    assert!(v[0] > v[1], "the accent lifts the first note: {v:?}");
    let want = [v[1], (v[0] + v[2]) / 2.0, (v[1] + v[3]) / 2.0, v[2]];
    for (g, w) in got.iter().zip(want) {
        assert!((g - w).abs() < 1e-5, "{got:?} vs {want:?}");
    }
}

#[test]
fn X_perform_an_onset_that_runs_away_is_an_error_at_the_modifier() {
    let src = lead(
        "| c4:e d4:e e4:q f4:e g4:e a4:q |",
        "swing(62%), displace(1e308), displace(1e308)",
    );
    let found = diagnostics(&src);
    assert_eq!(found.len(), 1, "{found:#?}");
    let (d, at) = &found[0];
    assert_eq!(
        (d.code.as_str(), d.severity, at.as_str()),
        ("E0519", DiagnosticSeverity::Error, "displace(1e308)")
    );
    assert!(d.message.contains("1e308 s"), "{}", d.message);
    assert!(!d.message.contains("00000000"), "{}", d.message);
    // Finite but further than a day from the start is just as unplayable.
    let found = diagnostics(&lead("| c4:w |", "displace(100000s)"));
    assert_eq!(found[0].0.code, "E0519", "{found:#?}");
    assert_eq!(found[0].1, "displace(100000s)");
}

#[test]
fn X_perform_a_non_finite_onset_from_a_program_is_refused() {
    let ws = compile(&lead("| c4:q d4:q e4:q f4:q |", "humanize(0ms, 0)"));
    let mut tones = muz_perform::lower_part(&ws.parts["lead"].score, &ws.topology.spine).unwrap();
    let program = PerformProgram::new(vec![builtin::displace(f64::INFINITY)], Vec::new());
    let err = program
        .execute(
            &mut tones,
            &PartClock::new(&ws.topology.spine, "lead"),
            &mut PerformanceOutcome::default(),
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            PerformError::TimeOutOfRange {
                op: "displace",
                field: "onset",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.code(), "E0519");
}

#[test]
fn X_perform_onsets_before_the_start_print_readably() {
    let found = diagnostics(&lead("| c4:w |", "displace(-1e300)"));
    let (d, at) = &found[0];
    assert_eq!(
        (d.code.as_str(), at.as_str()),
        ("E0518", "displace(-1e300)")
    );
    assert!(d.message.contains("-1e300 s"), "{}", d.message);
    let found = diagnostics(&lead("| c4:w |", "displace(-200ms)"));
    assert!(
        found[0].0.message.contains("-200 ms"),
        "{}",
        found[0].0.message
    );
}

#[test]
fn X_perform_notes_pushed_past_an_explicit_tail_are_a_warning_naming_them() {
    let tail = HEAD.replace("form a:1", "tail 0.1s\nform a:1");
    let score = "  score { | c4:q d4:q e4:q f4:q | }\n";
    let src = format!("{tail}part lead in a : Poly {{\n{score}  with displace(5s)\n}}\n");
    let found = diagnostics(&src);
    let warnings: Vec<_> = found.iter().filter(|(d, _)| d.code == "W0357").collect();
    assert_eq!(warnings.len(), 1, "{found:#?}");
    let (d, at) = warnings[0];
    assert_eq!(d.severity, DiagnosticSeverity::Warning);
    assert_eq!(at, "lead", "points at the part that wrote the notes");
    for named in [
        "4 notes",
        "2.1 s",
        "`tail`",
        "C4 at 5 s",
        "D4 at 5.5 s",
        "and 1 more",
    ] {
        assert!(d.message.contains(named), "{named}: {}", d.message);
    }
    // Inside the tail nothing is said.
    let inside = format!("{tail}part lead in a : Poly {{\n{score}  with displace(10ms)\n}}\n");
    assert!(diagnostics(&inside).iter().all(|(d, _)| d.code != "W0357"));
    // Without a `tail` the render stops after the default tail.
    let found = diagnostics(&lead("| c4:q d4:q e4:q f4:q |", "displace(10s)"));
    let (d, _) = found
        .iter()
        .find(|(d, _)| d.code == "W0357")
        .expect("W0357");
    assert!(d.message.contains("default tail of 4.5 s"), "{}", d.message);
}

#[test]
fn X_perform_a_missing_note_before_the_first_is_named_as_such() {
    assert_eq!(
        FnFault::MissingNote(-1).to_string(),
        "`notes[i - 1]` is before the first note"
    );
    assert_eq!(
        FnFault::MissingNote(2).to_string(),
        "`notes[i + 2]` is past the last note"
    );
    let src = "piece uf\nmeter 4/4\ntempo 120bpm\nform a:1\nfn smooth(n, i, notes) {\n  let prev = notes[i - 1]\n  { velocity: (n.velocity + prev.velocity) / 2.0 }\n}\npart lead in a : Poly {\n  score { | c4:q d4:q e4:q f4:q | }\n  with smooth\n}\n";
    let found = diagnostics(src);
    let (d, at) = &found[0];
    assert_eq!((d.code.as_str(), at.as_str()), ("E0555", "smooth"));
    assert!(d.message.contains("before the first note"), "{}", d.message);
}
