#![allow(non_snake_case)]
//! Long flat chains (`1 + 1 + ...`, `x.f().f()...`) build a syntax tree as deep as the
//! chain is long. Past the parser's tree-depth limit they are one E0150 diagnostic, never
//! a stack overflow in the parser, the formatter or a later pass. These run on ordinary
//! test threads (2 MiB of stack).

use muz_syntax::{format_source, parse};

fn chain(op: &str, terms: usize) -> String {
    let mut src = String::from("piece p\nform a:1\nlet x = 1");
    for _ in 1..terms {
        src.push_str(op);
        src.push('1');
    }
    src.push_str("\nlet after = 2\n");
    src
}

fn codes(src: &str) -> Vec<String> {
    parse("t.mz", src)
        .diagnostics
        .into_iter()
        .map(|d| d.code.to_string())
        .collect()
}

#[test]
fn X_syntax_a_fifty_thousand_term_chain_is_one_diagnostic_in_parse_and_fmt() {
    for op in [" + ", " * ", " == ", " && ", " || "] {
        let src = chain(op, 50_000);
        let out = parse("t.mz", &src);
        assert_eq!(out.cst.text(), src, "lossless");
        let got: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(got, ["E0150"], "{op}");
        let d = &out.diagnostics[0];
        assert_eq!(&src[d.span.start as usize..d.span.end as usize], op.trim());
        // The declaration after the runaway chain still parses.
        assert!(out.file.items.iter().any(|i| matches!(
            i, muz_syntax::Item::Let(l) if l.name.name == "after"
        )));
        drop(out);
        let refused = format_source("t.mz", &src).expect_err("a parse error is not formatted");
        assert!(refused.iter().any(|d| d.code == "E0150"), "{refused:?}");
    }
}

#[test]
fn X_syntax_a_long_postfix_chain_is_one_diagnostic() {
    let mut src = String::from("let x = y");
    for _ in 0..50_000 {
        src.push_str(".f()");
    }
    src.push('\n');
    let got = codes(&src);
    assert_eq!(got, ["E0150"]);
    let mut idx = String::from("let x = y");
    for _ in 0..50_000 {
        idx.push_str("[0]");
    }
    idx.push('\n');
    assert_eq!(codes(&idx), ["E0150"]);
}

#[test]
fn X_syntax_a_chain_at_the_limit_parses_and_formats() {
    for op in [" + ", " * ", " - "] {
        let src = chain(op, 1_000);
        assert!(codes(&src).is_empty(), "{op}");
        let formatted = format_source("t.mz", &src).expect("formats");
        assert_eq!(
            format_source("t.mz", &formatted).expect("idempotent"),
            formatted
        );
    }
    let mut src = String::from("let x = y");
    for _ in 0..499 {
        src.push_str(".f(1 + 2)");
    }
    src.push('\n');
    assert!(codes(&src).is_empty());
    format_source("t.mz", &src).expect("formats");
}

#[test]
fn X_syntax_chains_inside_nesting_share_one_depth_budget() {
    // Each parenthesised chain is under the limit, but the tree they build together is not.
    let inner = vec!["1"; 400].join(" + ");
    let src = format!("let x = (({inner}) + {inner}) + {inner}\n");
    assert_eq!(codes(&src), ["E0150"]);
    let ok = format!("let x = ({inner}) + {inner}\n");
    assert!(codes(&ok).is_empty());
}
