#![allow(non_snake_case)]
//! Binding-aware lexing: an uppercase pitch-shaped word in a binding position is a name,
//! and so is every use of it in the file's expressions. Score text is not affected.

use muz_syntax::{BinaryOp, ExprKind, Item, ParseOutput, SyntaxKind, parse};

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src);
    out
}

fn let_value<'a>(out: &'a ParseOutput, name: &str) -> &'a ExprKind {
    for item in &out.file.items {
        if let Item::Let(l) = item
            && l.name.name == name
        {
            return &l.value.kind;
        }
    }
    panic!("no let {name}");
}

#[test]
fn a_pitch_shaped_binding_name_is_a_name_and_so_are_its_uses() {
    // The reported shape: strum-pattern variants named like pitches.
    let out = p("let F1 = [1, 2]\nlet G2 = [3]\nlet Bb1 = [4]\nlet all = [F1, G2, Bb1]\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let ExprKind::List(xs) = let_value(&out, "all") else {
        panic!("a list")
    };
    let names: Vec<_> = xs
        .iter()
        .map(|x| match &x.kind {
            ExprKind::Ident(n) => n.as_str(),
            other => panic!("expected a name, got {other:?}"),
        })
        .collect();
    assert_eq!(names, vec!["F1", "G2", "Bb1"]);
    // The CST spells them as identifiers too, so tools see names.
    let pitch_tokens = out
        .cst
        .tokens()
        .into_iter()
        .filter(|t| t.kind == SyntaxKind::PitchLit)
        .count();
    assert_eq!(pitch_tokens, 0);
}

#[test]
fn other_pitch_words_stay_pitches() {
    let out = p("let F1 = 1\nlet r = G3..F5\nlet s = score { | F1:q f1:q | }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let ExprKind::Binary { op, lhs, rhs } = let_value(&out, "r") else {
        panic!("a range")
    };
    assert_eq!(*op, BinaryOp::Range);
    assert!(matches!(lhs.kind, ExprKind::PitchLit { .. }));
    assert!(matches!(rhs.kind, ExprKind::PitchLit { .. }));
    // Score text keeps its own lexing: `F1` there is the note.
    let ExprKind::Score(_) = let_value(&out, "s") else {
        panic!("a score block")
    };
}

#[test]
fn parameters_parts_and_sections_may_be_pitch_shaped() {
    let out = p("fn f(C4) = C4 + 1\nform A1:4 A2:4\npart B1 in A1 { score { | c4:w | } }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Some(Item::Fn(f)) = out.file.items.first() else {
        panic!("a function")
    };
    assert_eq!(f.params[0].name.name, "C4");
}
