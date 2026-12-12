//! Non-fatal warnings for lyric/note count and `score` bar length mistakes.

use muz_score::compile_source_str;
use muz_types::{Diagnostic, DiagnosticSeverity};

const HEAD: &str = "piece warn_demo\nmeter 4/4\ntempo 120bpm\nkey C major\nform verse:2\n";

fn warnings(head: &str, body: &str) -> Vec<(String, String, String)> {
    let src = format!("{head}{body}");
    let ws = compile_source_str("warn_demo.mz", &src).expect("warnings are not fatal");
    ws.warnings
        .iter()
        .map(|d: &Diagnostic| {
            assert_eq!(d.severity, DiagnosticSeverity::Warning);
            let at = &src[d.span.start as usize..d.span.end as usize];
            (d.code.to_string(), d.message.clone(), at.to_owned())
        })
        .collect()
}

fn sung(score: &str, lyrics: &str) -> Vec<(String, String, String)> {
    let body = format!(
        "part vox in verse : Vocal(voice = \"alto\", mode = Melody) {{\n  score {{ {score} }}\n  lyrics \"{lyrics}\"\n}}\ntrack t = vox -> vocal.synth() -> master\n"
    );
    warnings(HEAD, &body)
}

fn only(found: &[(String, String, String)], code: &str) -> String {
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, code, "{found:?}");
    found[0].1.clone()
}

#[test]
fn extra_notes_and_extra_syllables_are_reported() {
    let two_bars = "| c4:q d4:q e4:q f4:q | g4:q a4:q b4:q c5:q |";
    assert!(sung(two_bars, "one two red blue green gold black white").is_empty());

    let message = only(&sung(two_bars, "one two red blue green gold"), "W0302");
    assert!(
        message.contains("8 notes but 6 lyric syllables"),
        "{message}"
    );
    assert!(message.contains("bar 2"), "{message}");

    let message = only(
        &sung(
            two_bars,
            "one two red blue green gold black white pink grey",
        ),
        "W0302",
    );
    assert!(
        message.contains("8 notes but 10 lyric syllables"),
        "{message}"
    );
}

#[test]
fn barlines_name_the_bar_that_differs() {
    let five_then_three = "| c4:q d4:q e4:e e4:e f4:q | g4:h a4:q b4:q |";
    let message = only(
        &sung(five_then_three, "one two red blue | green gold black"),
        "W0302",
    );
    assert!(message.contains("bar 1 of section `verse#1`"), "{message}");
    assert!(
        message.contains("5 notes for 4 lyric syllables"),
        "{message}"
    );

    let message = only(
        &sung(
            five_then_three,
            "one two red blue pink | green gold black white",
        ),
        "W0302",
    );
    assert!(message.contains("bar 2 of section `verse#1`"), "{message}");
    assert!(
        message.contains("3 notes for 4 lyric syllables"),
        "{message}"
    );
}

#[test]
fn a_mismatch_past_the_last_bar_names_the_parts_own_section() {
    let head = "piece warn_demo\nmeter 4/4\ntempo 120bpm\nform verse:2 hook:2\n";
    let body = "part vox in verse : Vocal(voice = \"alto\", mode = Melody) {\n  \
                score { | c4:h d4:h | e4:h f4:h | }\n  lyrics \"zo ka | mi ru | po\"\n}\n\
                track t = vox -> vocal.synth() -> master\n";
    let message = only(&warnings(head, body), "W0302");
    assert!(
        message.contains("past the end of the part in section `verse#1`"),
        "{message}"
    );
    assert!(!message.contains("hook"), "{message}");
}

#[test]
fn written_melismas_and_slurs_are_not_mismatches() {
    // `~` takes a note of its own.
    assert!(sung("| c4:q d4:q e4:h |", "one two ~").is_empty());
    // A slurred or tied note left without a syllable continues the last one.
    assert!(sung("| c4:q d4:q( e4:h) |", "one two").is_empty());
    assert!(sung("| c4:q d4:q( e4:h) | f4:w |", "one two | three").is_empty());
}

#[test]
fn score_bars_that_do_not_match_the_meter_are_reported() {
    // Three bars of form, so an overlong second bar still fits.
    let head = &HEAD.replace("verse:2", "verse:3");
    let part = |score: &str| {
        warnings(
            head,
            &format!("part p = score {{ {score} }}\ntrack t = p -> synth.studio() -> master\n"),
        )
    };
    let block = |score: &str| {
        warnings(
            head,
            &format!(
                "part p in verse : Poly {{ score {{ {score} }} }}\ntrack t = p -> synth.studio() -> master\n"
            ),
        )
    };
    for check in [&part as &dyn Fn(&str) -> _, &block] {
        assert!(check("| c4:w | d4:h e4:h |").is_empty());

        let found = check("| c4:w | d4:h e4:h f4:e |");
        let message = only(&found, "W0301");
        assert!(message.contains("bar 2 lasts 4.5"), "{message}");
        assert!(found[0].2.starts_with("d4:h e4:h f4:e"), "{found:?}");

        let message = only(&check("| c4:h d4:q | e4:w |"), "W0301");
        assert!(message.contains("bar 1 lasts 3 "), "{message}");
    }
    // A repeated bar is reported once.
    only(&block("| c4:w e4:q | * 2"), "W0301");
}

#[test]
fn bars_follow_a_meter_change_inside_a_section() {
    let src = "piece warn_demo\ntempo 120bpm\nmeter 4/4, verse#1 [bar 2]: 3/4\nform verse:3\n\
               part p in verse : Poly { score { | c4:w | d4:h. | e4:h. | } }\n\
               track t = p -> synth.studio() -> master\n";
    let ws = compile_source_str("warn_demo.mz", src).unwrap();
    assert_eq!(ws.warnings, Vec::new());
    let onsets: Vec<i64> = ws.parts["p"]
        .score
        .events
        .iter()
        .map(|muz_score::ScoreEvent::Voicing { at, .. }| at.0 / muz_types::CANONICAL_PPQ)
        .collect();
    assert_eq!(onsets, [0, 4, 7]);
    // A bar shorter than the changed meter is padded to it, and reported.
    let short = src.replace("d4:h. |", "d4:h |");
    let ws = compile_source_str("warn_demo.mz", &short).unwrap();
    assert_eq!(ws.warnings.len(), 1);
    assert!(ws.warnings[0].message.contains("a 3/4 bar holds 3"));
}

#[test]
fn one_event_held_for_whole_bars_is_not_reported() {
    let body = "part p in verse : Poly { score { | c4:8 | } }\n\
                track t = p -> synth.studio() -> master\n";
    assert!(warnings(HEAD, body).is_empty());
}

#[test]
fn spliced_and_other_meter_bars_are_not_reported() {
    let body = "let one = score { | c4:w | }\nlet two = score { | c4:w | d4:w | }\n\
                part p in verse : Poly { score { | #{two} | } }\n\
                part q in verse : Poly { score { | #{one} | #{one} | } }\n\
                track t = p -> synth.studio() -> master\n\
                track u = q -> synth.studio() -> master\n";
    assert!(warnings(HEAD, body).is_empty());

    // Section `b` is long enough for one 5/4 bar of the part.
    let mixed = "piece warn_demo\ntempo 120bpm\nmeter 4/4\nform a:1 b:2\n";
    let body = "part p in b : Poly { meter 5/4\n score { | c4:w d4:q | } }\n\
                let five = score { | c4:w d4:q | }\n\
                track t = p -> synth.studio() -> master\n";
    assert_eq!(warnings(mixed, body), Vec::new());
}
