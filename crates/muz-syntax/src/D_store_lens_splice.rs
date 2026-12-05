//! `splice_cst_span` keeps trivia and refuses spans that cut through tokens.

use crate::{SpliceErrorKind, parse, splice_cst_span};
use muz_types::ByteSpan;

fn span_of(src: &str, needle: &str) -> ByteSpan {
    let start = src.find(needle).unwrap() as u32;
    ByteSpan {
        start,
        end: start + needle.len() as u32,
    }
}

#[test]
fn replaces_whole_tokens_and_keeps_comments() {
    let src = "// header\ntrack a = p -> synth.studio(cutoff = 900Hz) -> master @ -3dB // fader\n";
    let parsed = parse("a.mz", src);
    let out = splice_cst_span(&parsed.cst, src, span_of(src, "-3dB"), "-4.5dB").unwrap();
    assert_eq!(out, src.replace("-3dB", "-4.5dB"));
    let out = splice_cst_span(&parsed.cst, src, span_of(src, "900Hz"), "1.2kHz").unwrap();
    assert!(out.starts_with("// header\n") && out.ends_with("// fader\n"));
}

#[test]
fn inserts_at_token_boundaries_only() {
    let src = "track a = p -> synth.studio() -> master\n";
    let parsed = parse("a.mz", src);
    let at = span_of(src, "master").end;
    let out =
        splice_cst_span(&parsed.cst, src, ByteSpan { start: at, end: at }, " @ -2dB").unwrap();
    assert_eq!(out, "track a = p -> synth.studio() -> master @ -2dB\n");
    let inside = span_of(src, "master").start + 2;
    let err = splice_cst_span(
        &parsed.cst,
        src,
        ByteSpan {
            start: inside,
            end: inside,
        },
        "x",
    )
    .unwrap_err();
    assert_eq!(err.kind, SpliceErrorKind::InsideToken);
}

#[test]
fn refuses_out_of_range_and_foreign_trees() {
    let src = "let a = 1\n";
    let parsed = parse("a.mz", src);
    let err = splice_cst_span(&parsed.cst, src, ByteSpan { start: 4, end: 40 }, "").unwrap_err();
    assert_eq!(err.kind, SpliceErrorKind::OutOfRange);
    let other = "let ab = 1\n";
    let err = splice_cst_span(&parsed.cst, other, ByteSpan { start: 0, end: 3 }, "").unwrap_err();
    assert_eq!(err.kind, SpliceErrorKind::CstMismatch);
}
