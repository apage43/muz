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
        .score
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
            let code = error.and_then(|e| e.code()).map_or("none", |c| c.as_str());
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
        for meta in ws.parts[part].performance.tone_meta.values() {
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
    let syl = &ws.parts["v"].score.syllables[0];
    assert_eq!(syl.text, "la");
    // The grace sings into `la` (the span starts at it) but the main note at
    // the grace's end takes the text.
    assert_eq!(syl.span.start.0, 0);
    let main_at = ws.parts["v"].score.events[1].clone();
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

// ------------------------------------------------- pattern values and meters

const THREE_FOUR: &str = "piece m\nmeter 4/4, a: 3/4\ntempo 120bpm\nform a:3\n";

#[test]
fn a_pattern_value_takes_the_meter_of_its_place() {
    let src = format!(
        "{THREE_FOUR}let m = score {{ | c4:h | f4:q g4 a4 | c4:h. | }}\n\
         part val in a : Poly = m\n\
         part up in a : Poly = m.transpose(12st).with(humanize(timing = 5ms))\n\
         part blk in a : Poly {{ score {{ | c4:h | f4:q g4 a4 | c4:h. | }} }}\n\
         track t = val -> synth.studio() -> master\n\
         track u = blk -> synth.studio() -> master\n\
         track w = up -> synth.studio() -> master\n"
    );
    let ws = ok(&src);
    let blk = voicings(&ws, "blk");
    assert_eq!(voicings(&ws, "val"), blk);
    // The last note ends with the section, at beat 9.
    let last = blk.last().unwrap();
    assert_eq!(last.0 + last.1, 9.0);
    // A transposed value keeps its bars too.
    let up: Vec<(f64, f64)> = voicings(&ws, "up").iter().map(|v| (v.0, v.1)).collect();
    let at: Vec<(f64, f64)> = blk.iter().map(|v| (v.0, v.1)).collect();
    assert_eq!(up, at);
}

#[test]
fn a_pattern_value_over_a_mid_section_meter_change_follows_the_bar_table() {
    let src = "piece m\nmeter 4/4, a [bar 2]: 3/4\ntempo 120bpm\nform a:3\n\
               let m = score { | c4:w | d4:h. | e4:h. | }\n\
               part val : Poly = m\n\
               part blk : Poly { score { | c4:w | d4:h. | e4:h. | } }\n\
               track t = val -> synth.studio() -> master\n\
               track u = blk -> synth.studio() -> master\n";
    let ws = ok(src);
    assert_eq!(voicings(&ws, "val"), voicings(&ws, "blk"));
    let onsets: Vec<f64> = voicings(&ws, "val").iter().map(|v| v.0).collect();
    assert_eq!(onsets, [0.0, 4.0, 7.0]);
}

#[test]
fn a_pattern_value_whose_rhythm_changed_reports_misaligned_bars() {
    // `shift` moves every onset off the bars it was written in, so the value
    // cannot be laid out again in 3/4: W0317 names the first bar that moves.
    let src = format!(
        "{THREE_FOUR}let m = score {{ | c4:h | f4:q g4 a4 | c4:h. | }}\n\
         part val in a : Poly = m.shift(0.5beats)\n\
         track t = val -> synth.studio() -> master\n"
    );
    let ws = ok(&src);
    let w = ws
        .warnings
        .iter()
        .find(|w| w.code == "W0317")
        .unwrap_or_else(|| panic!("{:#?}", ws.warnings));
    assert!(
        w.message.contains("4/4") && w.message.contains("bar 2"),
        "{}",
        w.message
    );
    // In the meter it was written in, nothing is reported.
    let src = "piece m\nmeter 4/4\ntempo 120bpm\nform a:3\n\
               let m = score { | c4:h | f4:q g4 a4 | c4:h. | }\n\
               part val in a : Poly = m.shift(0.5beats)\n\
               track t = val -> synth.studio() -> master\n";
    assert!(!ok(src).warnings.iter().any(|w| w.code == "W0317"));
}

#[test]
fn a_value_note_past_its_section_is_reported_like_a_block() {
    // The same overfull text as a value and as a block, in a section that is
    // not the last: both lose the note past the end with E0365.
    for body in [
        "part x in a : Poly = score { | c4:h. | d4:h. | e4:w f4:q | }",
        "part x in a : Poly { score { | c4:h. | d4:h. | e4:w f4:q | } }",
    ] {
        let src = format!(
            "piece m\nmeter 4/4, a: 3/4\ntempo 120bpm\nform a:3 b:1\n{body}\n\
             track t = x -> synth.studio() -> master\n"
        );
        let d = expect_code(&src, "E0365");
        assert!(d.message.contains("writes 3 bars"), "{body}: {}", d.message);
    }
}

#[test]
fn e0365_counts_the_bars_that_were_written() {
    // Four written bars whose last two are too long for 3/4.
    let src = "piece m\nmeter 4/4, a [bar 2]: 3/4\ntempo 120bpm\nform a:4\n\
               part vox : Poly {\n  score { | r:q e5:q g5:q f#5:e e5:e | d5:h. | c5:q c5 c5 c5 | c5:q c5 c5 c5 | }\n}\n\
               track v = vox -> synth.studio() -> master\n";
    let d = expect_code(src, "E0365");
    assert!(
        d.message.contains("writes 4 bars") && d.message.contains("exceed their meter"),
        "{}",
        d.message
    );
    // Too many bars still reads as a count.
    let src = "piece m\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               part p : Poly { score { | c4:w | d4:w | * 3 } }\n\
               track t = p -> synth.studio() -> master\n";
    let d = expect_code(src, "E0365");
    assert!(d.message.contains("writes 6 bars"), "{}", d.message);
    let src = "piece m\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               let m = score { | c4:w | d4:w | }\npart p : Poly = m\n\
               track t = p -> synth.studio() -> master\n";
    let d = expect_code(src, "E0365");
    assert!(d.message.contains("writes 2 bars"), "{}", d.message);
}

// ------------------------------------------------- every error in one run

/// The messages of every error, in order.
fn error_messages(src: &str) -> Vec<String> {
    errors(src)
        .iter()
        .filter(|d| d.severity == muz_types::DiagnosticSeverity::Error)
        .map(|d| format!("{} {}", d.code, d.message))
        .collect()
}

#[test]
fn independent_lets_parts_and_tracks_all_report_their_errors() {
    let src = "piece e\nmeter 4/4\nform x:1\n\
               fn deep(v) {\n  let q = v + 1\n  \"s\".nosuch(q)\n}\n\
               let a = deep(1)\n\
               let c = \"s\".zap()\n\
               let b = score { | c4:w | }\n\
               part p : Poly = b.transpose(12st)\n\
               part q : Poly = \"s\".other()\n\
               track t = p -> synth.studio() -> master\n\
               track u = p -> \"s\".third() -> master\n";
    let errors = error_messages(src);
    for method in ["nosuch", "zap", "other", "third"] {
        assert!(
            errors.iter().any(|e| e.contains(&format!("`{method}`"))),
            "{method} missing from {errors:#?}"
        );
    }
    assert_eq!(errors.len(), 4, "{errors:#?}");
}

#[test]
fn what_reads_a_failed_let_is_held_back_without_a_second_error() {
    // `p` reads the failed `bad`, `t` plays `p`, the check reads `bad` and
    // `late` reads `p`: none of them adds an error of its own. The
    // independent track `v` still reports its own.
    let src = "piece e\nmeter 4/4\nform x:1\n\
               let bad = \"s\".zap()\n\
               let ok_motif = score { | c4:w | }\n\
               part p : Poly = bad\n\
               part fine : Poly = ok_motif\n\
               let late = part_lyrics(p)\n\
               check len(bad) == 1\n\
               track t = p -> synth.studio() -> master\n\
               track v = fine -> synth.studio(nosuch_param = 1) -> master\n\
               automate t.out.gain_db = curve([[0beats, -3.0dB], [4beats, 0.0dB]], \"smooth\")\n";
    let errors = error_messages(src);
    assert!(errors[0].contains("`zap`"), "{errors:#?}");
    assert_eq!(errors.len(), 2, "{errors:#?}");
    assert!(errors[1].contains("nosuch_param"), "{errors:#?}");
}

#[test]
fn a_spine_that_reads_a_failed_let_reports_only_the_let() {
    let src = "piece e\nmeter 4/4\nlet bpm = \"s\".zap()\ntempo bpm\nform x:1\n\
               part p : Poly { score { | c4:w | } }\n\
               track t = p -> synth.studio() -> master\n";
    let errors = error_messages(src);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(errors[0].contains("`zap`"), "{errors:#?}");
}

/// A kit pad that something routes to by name gets its own part,
/// `<track>.<pad>`, beside the part of the kit track: its hits only, its note
/// metadata and a poly voice.
#[test]
fn a_routed_kit_pad_gets_its_own_part() {
    let src = "piece p\nmeter 4/4\ntempo 120bpm\nform verse:1\n\
               part beat in verse {\n  drums {\n    | kick: x . . . x . . . |\n    | snare: . . x . . . x . |\n  }\n}\n\
               part bass in verse {\n  score { | c2:w | }\n}\n\
               track drums = beat -> kit({ kick: synth.studio(), snare: synth.studio() }) -> master\n\
               track bass = bass -> synth.studio() -> fx.comp(sidechain = drums.kick) -> master\n";
    let ws = ok(src);
    let kick = ws
        .parts
        .get("drums.kick")
        .expect("the kick pad has its own part");
    assert_eq!(
        kick.origin,
        muz_score::PartOrigin::KitPad {
            source_part: "beat".into(),
            track: "drums".into(),
            pad: "kick".into()
        }
    );
    assert!(
        matches!(&ws.parts["beat"].origin, muz_score::PartOrigin::Declared(sites) if sites.len()==1)
    );
    let onsets: Vec<f64> = kick
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, .. }| at.0 as f64 / BEAT)
        .collect();
    assert_eq!(onsets, vec![0.0, 2.0]);
    assert!(ws.parts.contains_key("drums.snare"));
    assert_eq!(
        ws.parts.get("drums.kick").map(|p| &p.voice_mode),
        Some(&muz_types::VoiceMode::Poly)
    );
    let perf = ws
        .parts
        .get("drums.kick")
        .map(|p| &p.performance)
        .expect("pad metadata");
    assert_eq!(perf.tone_meta.len(), 2);
}
