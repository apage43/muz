#![allow(non_snake_case)]
//! `parse_expression`: one expression, with the caller's pitch-shaped names.

use muz_syntax::{ExprKind, parse, parse_expression};
use std::collections::BTreeSet;

#[test]
fn X_syntax_a_pitch_shaped_word_is_a_name_only_when_bound() {
    let none = BTreeSet::new();
    let bound: BTreeSet<String> = ["F1".to_owned()].into();
    assert!(matches!(
        parse_expression("<e>", "F1", &none).unwrap().kind,
        ExprKind::PitchLit { .. }
    ));
    assert!(matches!(
        parse_expression("<e>", "F1", &bound).unwrap().kind,
        ExprKind::Ident(ref n) if n == "F1"
    ));
    assert!(matches!(
        parse_expression("<e>", "G1", &bound).unwrap().kind,
        ExprKind::PitchLit { .. }
    ));
}

#[test]
fn X_syntax_parse_expression_takes_exactly_one_expression() {
    let none = BTreeSet::new();
    let errs = parse_expression("<e>", "1 2", &none).unwrap_err();
    assert_eq!(errs.len(), 1);
    assert_eq!((errs[0].code.as_str(), errs[0].span.start), ("E0102", 2));
    let errs = parse_expression("<e>", "", &none).unwrap_err();
    assert_eq!(errs[0].code, "E0114");
    let errs = parse_expression("<e>", "1 +", &none).unwrap_err();
    assert_eq!(errs[0].code, "E0114");
}

#[test]
fn X_syntax_parse_reports_the_pitch_shaped_words_a_file_binds() {
    let out = parse(
        "t.mz",
        "let F1 = [1]\nfn f(Bb3) = Bb3\nlet y = G2\nlet F#1 = 2\n",
    );
    let want: BTreeSet<String> = ["Bb3".to_owned(), "F1".to_owned()].into();
    assert_eq!(out.pitch_names, want);
    assert!(parse("t.mz", "let y = F1\n").pitch_names.is_empty());
}
