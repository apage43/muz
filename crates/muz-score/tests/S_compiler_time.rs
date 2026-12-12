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
        .score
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
    let json = serde_json::to_value(ws.topology.as_ref()).expect("topology serialises");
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
    serde_json::to_string(ws.topology.as_ref()).expect("topology serialises");
}

// ------------------------------------------------------------ tempo ramps

fn seconds_at(ws: &CompiledWorkspace, beat: f64) -> f64 {
    spine(ws)
        .ticks_to_seconds(ScoreTick((beat * BEAT as f64).round() as i64))
        .0
}

#[test]
fn a_ramp_is_a_straight_line_that_ends_on_its_tempo() {
    let ramp = ok("piece p\ntempo 60bpm, a: ramp(60bpm -> 120bpm)\nform a:2 b:1\n");
    let curve = ok(
        "piece p\ntempo 60bpm, a: curve([[0beats, 60bpm], [8beats, 120bpm]], \"linear\")\nform a:2 b:1\n",
    );
    // The time of 8 beats ramping 60 -> 120 bpm is 8 ln 2 seconds.
    let exact = 8.0 * std::f64::consts::LN_2;
    assert!(
        (seconds_at(&ramp, 8.0) - exact).abs() < 1e-9,
        "{}",
        seconds_at(&ramp, 8.0)
    );
    for beat in [1.0, 3.5, 6.0, 8.0, 12.0] {
        assert!((seconds_at(&ramp, beat) - seconds_at(&curve, beat)).abs() < 1e-9);
    }
    // The last beat is played at just under 120 bpm, not past it.
    let last = seconds_at(&ramp, 8.0) - seconds_at(&ramp, 7.0);
    assert!(last > 0.5 && last < 0.52, "{last}");
}

#[test]
fn a_default_ramp_runs_once_across_the_whole_form() {
    let ws = ok("piece p\ntempo ramp(60bpm -> 120bpm)\nform a:2 b:2\n");
    // One ramp over 16 beats: 16 ln 2 seconds, and 90 bpm at the boundary.
    let exact = 16.0 * std::f64::consts::LN_2;
    assert!(
        (seconds_at(&ws, 16.0) - exact).abs() < 1e-9,
        "{}",
        seconds_at(&ws, 16.0)
    );
    let a_end = seconds_at(&ws, 8.0);
    let half = 16.0 * 60.0 * (90.0f64 / 60.0).ln() / 60.0;
    assert!((a_end - half).abs() < 1e-9, "{a_end} vs {half}");
}

// ------------------------------------------------- repeated spine declarations

#[test]
fn a_spine_declaration_written_twice_is_an_error() {
    for (src, what) in [
        ("meter 4/4\nmeter 3/4\nform a:2\n", "`meter`"),
        ("tempo 100bpm\ntempo 50bpm\nform a:2\n", "`tempo`"),
        ("key C major\nkey D minor\nform a:2\n", "`key`"),
        ("form a:2\nform a:1 b:1\n", "`form`"),
        ("pickup 1beats\npickup 2beats\nform a:2\n", "`pickup`"),
        ("tail 2s\ntail 3s\nform a:2\n", "`tail`"),
        (
            "form a:2\nharmony a = | C | G |\nharmony a = | F | F |\n",
            "`harmony` of `a`",
        ),
        (
            "form a:2 b:2\ntempo 90bpm, b: 80bpm, b: 70bpm\n",
            "tempo of `b`",
        ),
        ("form a:2 b:2\nmeter 4/4, b: 3/4, b: 5/4\n", "meter of `b`"),
        (
            "form a:2 b:2\nmeter 4/4, b [bar 2]: 3/4, b [bar 2]: 5/4\n",
            "bar 2 of `b`",
        ),
    ] {
        let d = expect_code(&format!("piece p\n{src}"), "E0384");
        assert!(d.message.contains(what), "{src}: {d:?}");
    }
    // One occurrence's entry beside the general one is not a repeat.
    ok("piece p\nform a:2 a:2\ntempo 90bpm, a: 80bpm, a#2: 70bpm\n");
}

#[test]
fn a_repeat_in_another_file_names_the_first_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spine.mz"),
        "piece p\nmeter 4/4\nform a:2\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("zz.mz"), "meter 3/4\n").unwrap();
    let diags = compile_target(dir.path()).expect_err("an error");
    let d = diags.iter().find(|d| d.code == "E0384").expect("E0384");
    assert!(d.message.contains("spine.mz"), "{d:?}");
}

// ------------------------------------------------------- per-section keys

#[test]
fn a_section_can_change_key() {
    let ws = ok("piece p\nkey C major, b: E minor\nform a:1 b:1 a:1\n");
    let sp = spine(&ws);
    assert_eq!(sp.section_keys.len(), 1);
    assert_eq!(
        sp.key_at(ScoreTick(4 * BEAT)).map(|k| k.root),
        Some(muz_types::PitchClass::E)
    );
    assert_eq!(sp.key_at(ScoreTick(8 * BEAT)), sp.key);
    // A degree step the chord lacks comes from the key of its section.
    let ws = ok(
        "piece p\nkey C major, b: E minor\nform a:1 b:1\nharmony a = | Em |\nharmony b = | Em |\n\
         part lead : Mono { score { | ^2:w | ^2:w | } }\n",
    );
    // Over E minor, ^2 is F in C major and F# in E minor.
    assert_eq!(notes(&ws, "lead"), [(0.0, vec![65]), (4.0, vec![66])]);
    let json = serde_json::to_value(ws.topology.as_ref()).unwrap();
    assert_eq!(json["spine"]["section_keys"]["b#1"]["root"], "E");
}

#[test]
fn a_spine_entry_for_a_section_not_in_the_form_is_an_error() {
    for src in [
        "key C major, brdge: G major\n",
        "tempo 90bpm, brdge: 80bpm\n",
        "meter 4/4, brdge: 3/4\n",
        "harmony brdge = | C |\n",
    ] {
        expect_code(&format!("piece p\nform a:1 bridge:1\n{src}"), "E0360");
    }
    expect_code("piece p\nform a:1\nkey C major, a#2: G major\n", "E0361");
}

// ------------------------------------------------------------ the pickup

#[test]
fn a_pickup_bar_comes_before_bar_one() {
    let ws = ok("piece p\npickup 1beats\nform a:2\n\
         part lead : Mono { score { | g4:q | c5:w | d5:w | } }\n\
         part bass in a : Mono { score { | c2:w | c2:w | } }\n\
         part up in pickup : Mono { score { | b3:q | } }\n");
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    assert_eq!(
        sections(&ws),
        [
            ("pickup#1".to_owned(), 0.0, 1.0),
            ("a#1".to_owned(), 1.0, 9.0)
        ]
    );
    assert_eq!(spine(&ws).pickup_ticks, ScoreTick(BEAT));
    // A part without `in` starts with the pickup bar; one in `a` at bar 1.
    assert_eq!(
        notes(&ws, "lead"),
        [(0.0, vec![67]), (1.0, vec![72]), (5.0, vec![74])]
    );
    assert_eq!(notes(&ws, "bass"), [(1.0, vec![36]), (5.0, vec![36])]);
    assert_eq!(notes(&ws, "up"), [(0.0, vec![59])]);
    // At 120 bpm bar 1 sounds half a second in.
    assert!((seconds_at(&ws, 1.0) - 0.5).abs() < 1e-9);
    assert_eq!(spine(&ws).section_start_bars(), [0, 1]);
}

#[test]
fn a_full_bar_written_into_the_pickup_is_reported() {
    let ws = ok(
        "piece p\npickup 1beats\nform a:1\npart lead : Mono { score { | c4:h d4:h | e4:q | } }\n",
    );
    let w = ws.warnings.iter().find(|w| w.code == "W0301");
    assert!(
        w.is_some_and(|w| w.message.contains("short bar")),
        "{:#?}",
        ws.warnings
    );
}

#[test]
fn a_bad_pickup_is_an_error() {
    expect_code("piece p\npickup 5beats\nform a:1\n", "E0386");
    expect_code("piece p\npickup 0beats\nform a:1\n", "E0386");
    expect_code("piece p\npickup 1beats\nform pickup:1 a:1\n", "E0387");
}

// ------------------------------------------------------------ lyrics

const VOX: &str = "piece p\nform a:2\n";

#[test]
fn an_override_without_lyrics_takes_the_old_words_with_it() {
    let ws = ok(&format!(
        "{VOX}part vox : Vocal(voice = \"alto\", mode = Melody) {{\n score {{ | c5:q d5 e5 f5 | g5:q a5 b5 c6 | }}\n lyrics \"one two three four | five six se- ven\" }}\n\
         override a / vox [bars 2..3] {{ score {{ | g5:w | }} }}\n"
    ));
    let sung: Vec<(f64, &str)> = ws.parts["vox"]
        .score
        .syllables
        .iter()
        .map(|s| (beats(s.span.start), s.text.as_str()))
        .collect();
    assert_eq!(
        sung,
        [(0.0, "one"), (1.0, "two"), (2.0, "three"), (3.0, "four")]
    );
}

#[test]
fn a_lyric_word_outside_english_spelling_is_reported() {
    let ws = ok(&format!(
        "{VOX}part vox : Vocal(voice = \"alto\", mode = Melody) {{\n score {{ | c5:h d5 | e5:w | }}\n lyrics \"caf\u{e9} na\u{ef}ve | \u{4f60}\u{597d}\" }}\n"
    ));
    let found: Vec<&str> = ws
        .warnings
        .iter()
        .filter(|w| w.code == "W0315")
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(found.len(), 3, "{:#?}", ws.warnings);
    assert!(found[0].contains("sung as `caf`"), "{found:?}");
    assert!(found[2].contains("no English letters"), "{found:?}");
}

#[test]
fn a_word_of_several_syllables_on_one_note_keeps_its_vowels_out_of_the_coda() {
    let ws = ok(&format!(
        "{VOX}part vox : Vocal(voice = \"alto\", mode = Melody) {{\n score {{ | c5:w | d5:w | }}\n lyrics \"rhythm | go\" }}\n"
    ));
    let s = &ws.parts["vox"].score.syllables[0];
    assert_eq!(s.nucleus_vowel, "IH1");
    assert!(s.coda_consonants.is_empty(), "{:?}", s.coda_consonants);
    assert_eq!(s.following.len(), 1);
    assert_eq!(s.following[0].nucleus_vowel, "AH0");
    assert_eq!(s.release_phones(), ["DH", "AH0", "M"]);
}

// ------------------------------------------------------------ the bar table

/// A form whose second section changes meter at its third bar: its bars are
/// 4 + 4 + 3 + 3 beats, from beat 8 to beat 22.
const METER_CHANGE: &str = "piece p\nmeter 4/4, b [bar 3]: 3/4\nform a:2 b:4 c:2\n";

#[test]
fn a_mid_section_meter_change_sets_the_section_length() {
    let ws = ok(METER_CHANGE);
    assert_eq!(
        sections(&ws),
        [
            ("a#1".to_owned(), 0.0, 8.0),
            ("b#1".to_owned(), 8.0, 22.0),
            ("c#1".to_owned(), 22.0, 30.0)
        ]
    );
    let b = &spine(&ws).sections[1];
    let starts: Vec<f64> = b.bars().iter().map(|bar| beats(bar.start)).collect();
    assert_eq!(starts, [8.0, 12.0, 16.0, 19.0]);
}

#[test]
fn harmony_follows_the_bar_table() {
    let ws = ok(&format!(
        "{METER_CHANGE}harmony b = | C | F | G7 | C Am |\n"
    ));
    let chords: Vec<(f64, String)> = spine(&ws).sections[1]
        .harmony
        .iter()
        .map(|(t, c)| (beats(*t), c.as_ref().expect("a chord").symbol.clone()))
        .collect();
    let expected = [
        (8.0, "C"),
        (12.0, "F"),
        (16.0, "G7"),
        (19.0, "C"),
        (20.5, "Am"),
    ];
    let expected: Vec<(f64, String)> = expected
        .iter()
        .map(|(b, c)| (*b, (*c).to_owned()))
        .collect();
    assert_eq!(chords, expected);
}

#[test]
fn notes_drums_and_lyrics_follow_the_bar_table() {
    let ws = ok(&format!(
        "{METER_CHANGE}part lead in b : Mono {{ score {{ | c4:w | d4:w | e4:h. | f4:h. | }}\n lyrics \"la | la | la | la\" }}\n\
         part kit in b : Drums {{ drums {{ | kick: x | * 4 }} }}\n"
    ));
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    let onsets = |part: &str| {
        notes(&ws, part)
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
    };
    assert_eq!(onsets("lead"), [8.0, 12.0, 16.0, 19.0]);
    assert_eq!(onsets("kit"), [8.0, 12.0, 16.0, 19.0]);
    let sung: Vec<f64> = ws.parts["lead"]
        .score
        .syllables
        .iter()
        .map(|s| beats(s.span.start))
        .collect();
    assert_eq!(sung, [8.0, 12.0, 16.0, 19.0]);
}

#[test]
fn an_override_window_is_counted_in_the_bar_table() {
    let ws = ok("piece p\nmeter 4/4, a [bar 2]: 3/4\nform a:4\n\
         part lead in a : Mono { score { | c4:w | d4:h. | e4:h. | f4:h. | } }\n\
         override a / lead [bars 3..4] { score { | c6:h. | } }\n");
    assert_eq!(sections(&ws), [("a#1".to_owned(), 0.0, 13.0)]);
    assert_eq!(
        notes(&ws, "lead"),
        [
            (0.0, vec![60]),
            (4.0, vec![62]),
            (7.0, vec![84]),
            (10.0, vec![65])
        ]
    );
}

#[test]
fn a_meter_change_outside_the_section_or_inside_a_bar_is_an_error() {
    let d = expect_code("piece p\nmeter 4/4, a [bar 5]: 3/4\nform a:4\n", "E0385");
    assert!(d.message.contains("bar 5"), "{d:?}");
    let d = expect_code("piece p\nmeter 4/4, a @ 6beats: 3/4\nform a:4\n", "E0385");
    assert!(d.message.contains("inside bar 2"), "{d:?}");
    // On a barline an offset is fine.
    let ws = ok("piece p\nmeter 4/4, a @ 8beats: 3/4\nform a:4\n");
    assert_eq!(sections(&ws), [("a#1".to_owned(), 0.0, 14.0)]);
}

#[test]
fn section_reflection_counts_the_bar_table() {
    let ws = ok(&format!(
        "{METER_CHANGE}check section(\"b\").bars == 4\ncheck section(\"c\").start_bar == 7\n\
         check at(\"b\", 4) == 19beats\ncheck at(\"b\", 4, 2) == 20beats\n"
    ));
    assert!(
        ws.check_assertions.iter().all(|c| c.passed),
        "{:#?}",
        ws.check_assertions
    );
}
