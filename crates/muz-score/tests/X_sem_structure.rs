#![allow(non_snake_case)]
//! Score structure: typed note metadata, drum lanes that keep their own step,
//! grace notes that never take a syllable, pattern values laid out in the
//! meter of their place, and every independent error reported in one run.

#[path = "S_eval_common/mod.rs"]
mod common;

use muz_score::eval::Value;
use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str};
use muz_types::{CANONICAL_PPQ, Diagnostic};

const BEAT: f64 = CANONICAL_PPQ as f64;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile(src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

#[track_caller]
fn errors(src: &str) -> Vec<Diagnostic> {
    match compile(src) {
        Ok(_) => panic!("expected errors for:\n{src}"),
        Err(diags) => diags,
    }
}

#[track_caller]
fn expect_code(src: &str, code: &str) -> Diagnostic {
    let diags = errors(src);
    diags
        .iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("expected {code}, got {diags:#?}"))
        .clone()
}

/// (onset, length) in beats and MIDI pitches of every voicing of a part.
fn voicings(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, f64, Vec<i32>)> {
    ws.parts[part]
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, dur, tones, .. }| {
            let pitches = tones
                .iter()
                .map(|t| match &t.pitch {
                    muz_score::PitchSpec::Midi(m) => *m as i32,
                    other => panic!("unexpected pitch {other:?}"),
                })
                .collect();
            (at.0 as f64 / BEAT, dur.0 as f64 / BEAT, pitches)
        })
        .collect()
}

/// Evaluates `expr` after `lets`, as JSON; an error reads `<code> <message>`.
fn eval(lets: &str, expr: &str) -> Result<String, String> {
    let (result, error) =
        common::eval_src(&format!("{lets}\nlet probe_value = json_encode({expr})\n"));
    match result {
        Ok(Value::Str(json)) => Ok(json),
        Ok(other) => panic!("json_encode gave {other:?}"),
        Err(message) => {
            let code = error.and_then(|e| e.code()).unwrap_or("none");
            Err(format!("{code} {message}"))
        }
    }
}

// ------------------------------------------------------- typed note metadata

#[test]
fn note_records_carry_typed_vocal_fields() {
    let lets = "let m = score { | c4:h d4:h | }\n\
                let v = m.map_notes(fn(n) => { lyric: \"la\", style: \"breathy\", prompt: \"voices/a.wav\", control: \"melody\", seed: 7 })";
    let rec = |field: &str| eval(lets, &format!("notes(v)[0].{field}")).unwrap();
    assert_eq!(rec("lyric"), "\"la\"");
    assert_eq!(rec("style"), "\"breathy\"");
    assert_eq!(rec("prompt"), "\"voices/a.wav\"");
    assert_eq!(rec("control"), "\"melody\"");
    assert_eq!(rec("seed").parse::<f64>().unwrap(), 7.0);
    // Setting one field leaves the others alone: a style does not wipe the lyric.
    let both = format!("{lets}\nlet w = v.map_notes(fn(n) => {{ style: \"airy\" }})");
    assert_eq!(eval(&both, "notes(w)[0].lyric").unwrap(), "\"la\"");
    // A note without them reads null.
    assert_eq!(eval(lets, "notes(m)[0].lyric").unwrap(), "null");
}

#[test]
fn a_tag_is_a_label_and_never_a_lyric() {
    let lets =
        "let m = score { | c4:w | }.tag(\"lead\")\nlet t = m.map_notes(fn(n) => { tag: \"left\" })";
    assert_eq!(eval(lets, "notes(t)[0].lyric").unwrap(), "null");
    assert_eq!(
        eval(lets, "notes(t)[0].tags").unwrap(),
        "[\"lead\",\"left\"]"
    );
    // part_lyrics reads lyrics only.
    assert_eq!(eval(lets, "part_lyrics(t)").unwrap(), "\"\"");
}

#[test]
fn a_vocal_control_outside_its_modes_is_an_error() {
    let lets = "let m = score { | c4:w | }";
    let e = eval(lets, "m.map_notes(fn(n) => { control: \"loud\" })").unwrap_err();
    assert!(e.contains("E0348") && e.contains("melody"), "{e}");
    let e = eval(lets, "m.map_notes(fn(n) => { seed: -1 })").unwrap_err();
    assert!(e.contains("E0347"), "{e}");
    let e = eval(lets, "m.map_notes(fn(n) => { lyric: 3 })").unwrap_err();
    assert!(e.starts_with("E0327"), "{e}");
}

#[test]
fn drum_lane_names_and_grace_never_become_lyrics() {
    let src = "piece d\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               part d : Drums { drums { | kick: x . x . | } }\n\
               part p : Poly { score { | c4:g d4:q e4:q f4:q g4:q | } }\n\
               track t = d -> synth.drums() -> master\n\
               track u = p -> synth.studio() -> master\n";
    let ws = ok(src);
    for part in ["d", "p"] {
        for meta in ws.part_performance[part].tone_meta.values() {
            assert_eq!(meta.vocal.lyric, None, "{part}: {meta:?}");
        }
    }
}

// ------------------------------------------------------------ grace syllables

#[test]
fn a_grace_note_never_takes_a_syllable() {
    let src = "piece g\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               part v : Poly {\n  score { | c4:g d4:q e4:q f4:q g4:q | }\n  lyrics \"la di da do\"\n}\n\
               let words = part_lyrics(v)\n\
               track t = v -> synth.studio() -> master\n";
    let ws = ok(src);
    // Four syllables for the four notes that are not graces: no W0302.
    assert!(
        !ws.warnings.iter().any(|w| w.code == "W0302"),
        "{:#?}",
        ws.warnings
    );
    let syl = &ws.parts["v"].syllables[0];
    assert_eq!(syl.text, "la");
    // The grace sings into `la` (the span starts at it) but the main note at
    // the grace's end takes the text.
    assert_eq!(syl.span.start.0, 0);
    let main_at = ws.parts["v"].events[1].clone();
    let ScoreEvent::Voicing { at, .. } = main_at;
    assert!(at.0 > 0);
    assert_eq!(syl.text_at, Some(at));
    // The note records give the grace no lyric.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("g.mz");
    std::fs::write(&path, src).unwrap();
    let lyrics = muz_score::eval_probe::compile_and_probe(
        &path,
        "map(sort_by(notes(v), fn(n) => n.at), fn(n) => n.lyric)",
        |outcome| format!("{:?}", outcome.unwrap().value.unwrap()),
    );
    assert_eq!(
        lyrics,
        format!(
            "{:?}",
            Value::list(vec![
                Value::Null,
                Value::Str("la".into()),
                Value::Str("di".into()),
                Value::Str("da".into()),
                Value::Str("do".into()),
            ])
        )
    );
}

// ---------------------------------------------------------------- drum lanes

#[test]
fn coincident_drum_hits_keep_their_own_lane_step() {
    let src = "piece d\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               part d : Drums { drums {\n  | crash: x . . . |\n  | hat: x x x x x x x x |\n} }\n\
               track t = d -> synth.drums() -> master\n";
    let ws = ok(src);
    let v = voicings(&ws, "d");
    // The crash keeps its beat-long step and the hat at beat 0 its half beat.
    let at0: Vec<_> = v.iter().filter(|(at, _, _)| *at == 0.0).collect();
    assert_eq!(at0.len(), 2, "{v:?}");
    for (_, len, pitches) in at0 {
        match pitches.as_slice() {
            [49] => assert_eq!(*len, 1.0),
            [42] => assert_eq!(*len, 0.5),
            other => panic!("unexpected {other:?}"),
        }
    }
    // A twelve-step kick against an eight-step hat.
    let src = "piece d\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               part d : Drums { drums {\n  | kick: x . . x . . x . . x . . |\n  | hat: x x x x x x x x |\n} }\n\
               track t = d -> synth.drums() -> master\n";
    let v = voicings(&ok(src), "d");
    let hat0 = v
        .iter()
        .find(|(at, _, p)| *at == 0.0 && p == &vec![42])
        .unwrap();
    assert_eq!(hat0.1, 0.5, "{v:?}");
    let kick0 = v
        .iter()
        .find(|(at, _, p)| *at == 0.0 && p == &vec![36])
        .unwrap();
    assert!((kick0.1 - 1.0 / 3.0).abs() < 1e-6, "{v:?}");
    // Hits of one step length that land together are still one voicing.
    let src = "piece d\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               part d : Drums { drums {\n  | kick: x . x . |\n  | snare: x . x . |\n} }\n\
               track t = d -> synth.drums() -> master\n";
    let v = voicings(&ok(src), "d");
    assert_eq!(v.len(), 2, "{v:?}");
    assert_eq!(v[0].2.len(), 2);
}
