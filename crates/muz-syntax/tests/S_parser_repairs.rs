#![allow(non_snake_case)]
//! Repairs found while verifying the parser lane: variations of the reviewed defects that the
//! first round of fixes still let through.

use muz_syntax::{BinaryOp, ExprKind, Item, ParseOutput, parse};

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src, "CST must stay lossless");
    out
}

fn codes(out: &ParseOutput) -> Vec<&str> {
    out.diagnostics.iter().map(|d| d.code.as_str()).collect()
}

#[test]
fn nesting_through_lambda_and_if_bodies_is_bounded() {
    // `fn() fn() ... 1` and `if 1 if 1 ... 1` recurse through primary expressions, not
    // through `parse_expr`; both used to overflow the stack.
    for prefix in ["fn() ", "if 1 ", "fn(x) "] {
        let src = format!("let x = {}1\nlet after = 1\n", prefix.repeat(20_000));
        let out = p(&src);
        assert_eq!(codes(&out), vec!["E0140"], "{prefix}: {:?}", &out.diagnostics[..out.diagnostics.len().min(3)]);
        let d = &out.diagnostics[0];
        assert!(d.span.end > d.span.start, "E0140 spans the token where nesting gives up");
        assert!(matches!(out.file.items.last(), Some(Item::Let(l)) if l.name.name == "after"));
    }
    // Ordinary if/else chains and curried lambdas still parse.
    let out = p("fn f(x) = if x < 0 { 0 } else if x < 1 { 1 } else if x < 2 { 2 } else { 3 }\nlet g = fn(a) fn(b) a + b\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn two_statements_on_one_line_are_an_error() {
    // `16% n` is the percentage `16%` followed by `n`: the block used to return `n` silently.
    let out = p("fn f(n) { 16% n }\n");
    assert_eq!(codes(&out), vec!["E0142"], "{:?}", out.diagnostics);
    assert!(out.diagnostics[0].message.contains("percentage"), "{}", out.diagnostics[0].message);
    let out = p("fn f(a, b) { a b }\n");
    assert_eq!(codes(&out), vec!["E0142"], "{:?}", out.diagnostics);
    assert!(!out.diagnostics[0].message.contains("percentage"));
    // A run of such lines (a record table that lost its braces) reports once.
    let out = p("fn f() {\n  a b\n  c d\n  e f\n}\nlet z = 1\n");
    assert_eq!(codes(&out), vec!["E0142"], "{:?}", out.diagnostics);
    // `;`, line breaks and closers separate statements as before.
    let out = p("fn f(n) { let a = 16 %n; let b = 16 % n; a + b }\nfn g(n) {\n  let a = n\n  a\n}\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Item::Fn(f) = &out.file.items[0] else { panic!() };
    assert_eq!(f.body.len(), 2);
}

#[test]
fn percent_followed_by_a_space_at_top_level_explains_itself() {
    let out = p("let x = 10% 3\nlet y = 2\n");
    assert_eq!(codes(&out), vec!["E0102"], "{:?}", out.diagnostics);
    let msg = &out.diagnostics[0].message;
    assert!(msg.contains("after the end of the declaration") && msg.contains("percentage"), "{msg}");
    assert!(matches!(out.file.items.last(), Some(Item::Let(l)) if l.name.name == "y"));
    let out = p("let x = 10 % 3\n");
    assert!(out.diagnostics.is_empty());
    let Item::Let(l) = &out.file.items[0] else { panic!() };
    assert!(matches!(l.value.kind, ExprKind::Binary { op: BinaryOp::Mod, .. }));
}

#[test]
fn a_line_starting_with_an_operator_says_why_it_does_not_continue() {
    // Top level: leading `*`, `+`, `-`, `&&` and comparison lines.
    for op in ["* scale", "+ offset", "- offset", "&& ok", "< 6", "== 3"] {
        let src = format!("let total = base\n  {op}\nlet next = 1\n");
        let out = p(&src);
        assert_eq!(codes(&out), vec!["E0141"], "{op}: {:?}", out.diagnostics);
        assert!(out.diagnostics[0].message.contains("line break ends the expression"));
        assert!(matches!(out.file.items.last(), Some(Item::Let(l)) if l.name.name == "next"));
    }
    // Inside a block: an operator that cannot start an expression.
    let out = p("fn f(a) {\n  let t = a\n    * 2\n  t\n}\n");
    assert_eq!(codes(&out), vec!["E0141"], "{:?}", out.diagnostics);
    // Continuing by ending the line with the operator, or with parentheses, works.
    let out = p("let total = base *\n  scale +\n  offset\nlet t2 = (base\n  * scale)\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn pitch_shaped_named_arguments_are_labels() {
    let out = p("let r = kit(C1 = \"kick\", D1 = \"snare\")\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Item::Let(l) = &out.file.items[0] else { panic!() };
    let ExprKind::Call { args, .. } = &l.value.kind else { panic!() };
    let names: Vec<_> = args.iter().map(|a| a.name.as_ref().unwrap().name.as_str()).collect();
    assert_eq!(names, ["C1", "D1"]);
}
