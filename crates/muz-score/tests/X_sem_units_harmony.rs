#![allow(non_snake_case)]
//! Harmony and unit discipline: an `NC` chord ends the active chord, values
//! of different dimensions never compare or mix, `pan` is a dimensionless
//! -1..1, time prints in beats, patch arguments are range-checked, routing
//! targets must be declared, and a note exempted into the tail rings there.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str};
use muz_types::{CANONICAL_PPQ, Diagnostic};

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
            (at.0 as f64 / BEAT as f64, pitches)
        })
        .collect()
}

// ------------------------------------------------------------------ harmony

#[test]
fn degree_notes_over_nc_are_an_error() {
    for nc in ["NC", "-"] {
        let src = format!(
            "piece nc\nmeter 4/4\nkey C major\nform a:4\n\
             harmony a = | C | % | G7 Am | {nc} |\n\
             part x {{ score {{ | ^1:w | ^1:w | ^1:w | ^1 ^3 ^5 ^2 | }} }}\n"
        );
        let d = expect_code(&src, "E0383");
        assert!(d.message.contains("bar 4"), "{nc}: {}", d.message);
    }
    // The same text as a pattern value.
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:2\nharmony a = | Am | NC |\n\
               let m = score { | ^1:w | ^3:w | }\npart x = m\n";
    expect_code(src, "E0383");
}

#[test]
fn nc_ends_the_chord_and_percent_repeats_it() {
    // `%` after NC stays chordless; the next chord starts again.
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:4\nharmony a = | Am | NC | % | F |\n\
               part x { score { | ^1:w | c4:w | d4:w | ^1:w | } }\n";
    let ws = ok(src);
    assert_eq!(
        notes(&ws, "x"),
        vec![
            (0.0, vec![69]),
            (4.0, vec![60]),
            (8.0, vec![62]),
            (12.0, vec![65])
        ]
    );
    let sec = &ws.topology.spine.sections[0];
    let changes: Vec<(f64, Option<&str>)> = sec
        .harmony
        .iter()
        .map(|(t, c)| {
            (
                t.0 as f64 / BEAT as f64,
                c.as_ref().map(|c| c.symbol.as_str()),
            )
        })
        .collect();
    assert_eq!(
        changes,
        vec![(0.0, Some("Am")), (4.0, None), (12.0, Some("F"))]
    );
    let src3 = "piece nc\nmeter 4/4\nkey C major\nform a:3\nharmony a = | Am | NC | % |\n\
                part x { score { | c4:w | c4:w | ^1:w | } }\n";
    let d = expect_code(src3, "E0383");
    assert!(d.message.contains("bar 3"), "{}", d.message);
}

#[test]
fn the_harmony_builtin_ends_a_chord_at_nc() {
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:3\nharmony a = | Am | NC | F |\n\
               let hs = harmony(\"a\")\n\
               check len(hs) == 2\n\
               check hs[0].dur == 4beats\n\
               check hs[1].symbol == \"F\"\n\
               part x { score { | c4:w | c4:w | c4:w | } }\n";
    let ws = ok(src);
    assert_eq!(ws.check_assertions.len(), 3);
    let failed: Vec<_> = ws.check_assertions.iter().filter(|c| !c.passed).collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

// -------------------------------------------------------------------- units

/// Compiles `checks` (one `check` per line) in a one-bar piece and returns
/// the source of every check that failed.
fn failed_checks(checks: &str) -> Vec<String> {
    let src =
        format!("piece u\nmeter 4/4\nform a:1\npart x {{ score {{ | c4:w | }} }}\n{checks}\n");
    let ws = ok(&src);
    ws.check_assertions
        .iter()
        .filter(|c| !c.passed)
        .map(|c| src[c.span.start as usize..c.span.end as usize].to_owned())
        .collect()
}

#[test]
fn text_shows_time_in_beats_and_quantities_with_their_unit() {
    let failed = failed_checks(
        "check str(1beats) == \"1beats\"\n\
         check str(0.5beats) == \"0.5beats\"\n\
         check format(\"{}\", 2beats) == \"2beats\"\n\
         check format(\"{:.2}\", 1.5beats) == \"1.50beats\"\n\
         check join([1beats, 250ms, 440Hz, -6dB], \" \") == \"1beats 0.25s 440Hz -6dB\"\n\
         check str(3) == \"3\"\n\
         check str(c4) == \"60\"\n\
         check get(index_by([1beats, 2beats], fn(t) => t), \"2beats\") == 2beats",
    );
    assert!(failed.is_empty(), "{failed:#?}");
}
