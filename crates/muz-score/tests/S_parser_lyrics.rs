#![allow(non_snake_case)]
//! `lyrics` takes any string expression, so several vocal parts can share one text.

use muz_score::compile_source_str;

const HEAD: &str = "piece lyric_expr\nmeter 4/4\ntempo 120bpm\nkey C major\nform verse:1\n";

fn syllable_texts(body: &str) -> Vec<String> {
    let src = format!("{HEAD}{body}");
    let ws = compile_source_str("lyric_expr.mz", &src).expect("compiles");
    ws.parts["vox"].syllables.iter().map(|s| s.text.clone()).collect()
}

fn part(lyrics: &str) -> String {
    format!(
        "part vox in verse : Vocal(voice = \"alto\", mode = Melody) {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  lyrics {lyrics}\n}}\ntrack t = vox -> vocal.synth() -> master\n"
    )
}

#[test]
fn lyrics_accepts_a_shared_let_and_string_concatenation() {
    let literal = syllable_texts(&part("\"one two red blue\""));
    assert_eq!(literal.len(), 4, "{literal:?}");
    let shared = syllable_texts(&format!("let chorus = \"one two red blue\"\n{}", part("chorus")));
    assert_eq!(shared, literal);
    let joined = syllable_texts(&format!(
        "let first = \"one two\"\n{}",
        part("first + \" red blue\"")
    ));
    assert_eq!(joined, literal);
}

#[test]
fn lyrics_that_are_not_a_string_are_an_error() {
    let src = format!("{HEAD}{}", part("42"));
    let errs = compile_source_str("lyric_expr.mz", &src).err().expect("non-string lyrics fail");
    assert!(
        errs.iter().any(|d| d.message.contains("`lyrics` expects a string")),
        "{errs:?}"
    );
}
