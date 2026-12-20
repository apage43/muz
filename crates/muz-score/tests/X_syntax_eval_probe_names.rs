#![allow(non_snake_case)]
//! `mz eval FILE EXPR` reads a pitch-shaped word the file binds as a name (`let F1 = ...`)
//! as that name, as the file itself does; an unbound one is still a pitch.

use muz_score::eval::{DimHint, Value};
use muz_score::eval_probe::{PROBE_FILE, compile_and_probe};

const SRC: &str = "piece probe
meter 4/4
tempo 120bpm
form a:1
let F1 = [1, 2]
let Bb3 = 7
part lead in a : Mono { score { | c4:w | } }
track t = lead -> synth.studio() -> master
";

/// A short description of the probed value, or the error code.
fn probe(expr: &str) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("piece.mz");
    std::fs::write(&path, SRC).expect("write");
    compile_and_probe(&path, expr, |outcome| match outcome {
        Err(diags) => format!("compile error {diags:?}"),
        Ok(o) => match o.value {
            Ok(Value::List(xs)) => format!("list of {}", xs.len()),
            Ok(Value::Num { value, .. }) => format!("{value}"),
            Ok(other) => format!("{other:?}"),
            Err(d) => format!("{} at {:?} in {}", d.code, d.span, d.file),
        },
    })
}

#[test]
fn X_syntax_eval_reads_the_files_pitch_shaped_names() {
    assert_eq!(probe("F1"), "list of 2");
    assert_eq!(probe("len(F1)"), "2");
    assert_eq!(probe("Bb3 + 1"), "8");
    // Not bound in the file: the pitch.
    assert_eq!(probe("G2"), probe("g2"));
    assert_ne!(probe("G2"), "list of 2");
}

#[test]
fn X_syntax_eval_reports_a_syntax_error_in_the_expression_text() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("piece.mz");
    std::fs::write(&path, SRC).expect("write");
    let diags = compile_and_probe(&path, "len(F1) 3", |outcome| match outcome {
        Err(diags) => diags,
        Ok(_) => panic!("a trailing token is an error"),
    });
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].file, PROBE_FILE);
    assert_eq!(diags[0].code, "E0102");
    assert_eq!(diags[0].span.start, 8);
    assert_eq!(diags[0].span.end, 9);
}

#[test]
fn X_syntax_eval_reads_a_word_the_file_does_not_bind_as_the_file_does() {
    // `F1` is bound in an imported module, not in the file: the file reads it as the
    // pitch, so `mz eval` does too.
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("lib.mz"), "let F1 = [1, 2]\n").expect("write");
    let path = dir.path().join("piece.mz");
    std::fs::write(
        &path,
        "piece probe\nuse \"lib.mz\"\nmeter 4/4\ntempo 120bpm\nform a:1\nlet y = F1\n\
         part lead in a : Mono { score { | c4:w | } }\n\
         track t = lead -> synth.studio() -> master\n",
    )
    .expect("write");
    for expr in ["y", "f1", "F1"] {
        let pitch = compile_and_probe(&path, expr, |outcome| {
            match outcome.unwrap().value.unwrap() {
                Value::Num { value, dim, .. } => (value, dim),
                other => panic!("{expr}: expected a pitch, got {other:?}"),
            }
        });
        assert_eq!(pitch, (29., DimHint::Pitch), "{expr}");
    }
}
