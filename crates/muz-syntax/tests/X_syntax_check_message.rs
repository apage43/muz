#![allow(non_snake_case)]
//! `check <expr>, <message>` takes any expression as the message, and formats losslessly.

use muz_syntax::{CheckKind, ExprKind, Item, format_source, parse};

fn message(src: &str) -> ExprKind {
    let out = parse("t.mz", src);
    assert!(out.diagnostics.is_empty(), "{src}: {:?}", out.diagnostics);
    assert_eq!(out.cst.text(), src);
    let Some(Item::Check(c)) = out.file.items.first() else {
        panic!("a check")
    };
    let CheckKind::Assert { message, .. } = &c.kind else {
        panic!("an assertion")
    };
    message.clone().expect("a message").kind
}

#[test]
fn X_syntax_a_check_message_is_any_expression() {
    assert!(matches!(
        message("check false, \"literal\"\n"),
        ExprKind::StringLit(s) if s == "literal"
    ));
    assert!(matches!(
        message("check false, str(3 + 4)\n"),
        ExprKind::Call { .. }
    ));
    assert!(matches!(
        message("check n > 2, \"n is \" + str(n)\n"),
        ExprKind::Binary { .. }
    ));
    for src in [
        "check false, str(3 + 4)\n",
        "check n > 2, \"n is \" + str(n)\n",
        "check n > 2, format(\"{} beats\", n)\n",
    ] {
        let formatted = format_source("t.mz", src).expect("formats");
        assert_eq!(formatted, src);
    }
    let unformatted = "check  n>2 ,\"n is \"+str( n )\n";
    let formatted = format_source("t.mz", unformatted).expect("formats");
    assert_eq!(formatted, "check n > 2, \"n is \" + str(n)\n");
}
