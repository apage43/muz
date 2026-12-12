//! Failures inside score blocks, lyrics, routing expressions and faders carry
//! the evaluator's own code and the failing expression's span, and a routing
//! id nested in a `lyrics` expression is not read as text.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_types::Diagnostic;

/// The diagnostic with `code`, and the source text its span covers.
fn find<'a>(src: &'a str, errors: &[Diagnostic], code: &str) -> (Diagnostic, &'a str) {
    let d = errors
        .iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("expected {code}, got {}", messages(errors)))
        .clone();
    let text = &src[d.span.start as usize..d.span.end as usize];
    (d, text)
}

fn full(body: &str) -> String {
    format!("{HEAD}{body}")
}

#[test]
fn a_failing_splice_in_a_part_block_reports_the_evaluator_code_at_the_expression() {
    let body = "part p in a {\n  score { | c4:q d4:q #{ nosuch_riff } e4:q | g4:w | }\n}\n";
    let src = full(body);
    let errors = compile_errors(body);
    let (_, text) = find(&src, &errors, "E0320");
    assert_eq!(text, "nosuch_riff");
    assert!(
        !messages(&errors).contains("E0303"),
        "{}",
        messages(&errors)
    );
}

#[test]
fn a_failing_note_annotation_reports_the_evaluator_code_at_the_expression() {
    let body = "part p in a {\n  score { | c4:q@vel(1 / 0) d4:q e4:q f4:q | g4:w | }\n}\n";
    let src = full(body);
    let errors = compile_errors(body);
    let (_, text) = find(&src, &errors, "E0334");
    assert_eq!(text, "1 / 0");
}

#[test]
fn a_failing_fader_or_send_reports_the_evaluator_code_at_the_expression() {
    let body = format!("{PART}track t = p -> synth.studio() -> master @ -3dB + nosuch_level\n");
    let src = full(&body);
    let (_, text) = find(&src, &compile_errors(&body), "E0320");
    assert_eq!(text, "nosuch_level");
    let body = format!(
        "{PART}track t = p -> synth.studio() -> master @ -3dB, sends = {{ verb: nosuch_send }}\nbus verb = -> master\n"
    );
    let src = full(&body);
    let (_, text) = find(&src, &compile_errors(&body), "E0320");
    assert_eq!(text, "nosuch_send");
}

fn vocal(lyrics: &str) -> String {
    format!(
        "part vox in a : Vocal(voice = \"alto\", mode = Melody) {{\n  score {{ | c4:q d4:q e4:q f4:q | c4:w | }}\n  lyrics {lyrics}\n}}\n\
         track t = vox -> vocal.synth() -> master\n"
    )
}

#[test]
fn a_routing_id_nested_in_a_lyrics_expression_is_not_sung_as_text() {
    // `vox` is the part's own id; as a bare routing name it used to evaluate
    // to the text "vox" and be sung.
    for lyrics in [
        "\"one two three four \" + vox",
        "\"one two \" + t + \" four five\"",
        "concat_text(master)",
    ] {
        let body = format!(
            "fn concat_text(x) = \"la la la la \" + x\n{}",
            vocal(lyrics)
        );
        let src = full(&body);
        let errors = compile_errors(&body);
        let (d, text) = find(&src, &errors, "E0320");
        assert!(
            matches!(text, "vox" | "t" | "master"),
            "{lyrics}: span `{text}` ({d:?})"
        );
    }
    // A shared text bound with `let` still works.
    let ws = compile_ok(&format!(
        "let words = \"one two three four\"\n{}",
        vocal("words + \" five\"")
    ));
    assert_eq!(ws.parts["vox"].score.syllables.len(), 5);
}
