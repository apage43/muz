#![allow(non_snake_case)]
//! Multi-line triple-quoted (`"""..."""`) and raw (`r"..."`, `r#"..."#`) string literals.

use muz_syntax::{ExprKind, Item, format_source, parse};

fn let_string(src: &str, name: &str) -> String {
    let parsed = parse("t.mz", src);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected diagnostics for `{src}`: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.cst.text(), src, "CST must be lossless");
    for item in parsed.file.items {
        if let Item::Let(l) = item
            && l.name.name == name
        {
            match l.value.kind {
                ExprKind::StringLit(s) => return s,
                other => panic!("expected StringLit for `{name}`, got {other:?}"),
            }
        }
    }
    panic!("no `let {name}`");
}

#[test]
fn triple_quoted_block_dedents_and_preserves_relative_indent() {
    let src = "let overlay = \"\"\"\n  <group>\n    ampeg_release=0.35\n\n  <region>\n  sample=\"kick.wav\"\n\"\"\"\n";
    assert_eq!(
        let_string(src, "overlay"),
        "<group>\n  ampeg_release=0.35\n\n<region>\nsample=\"kick.wav\""
    );
    let formatted = format_source("t.mz", src).expect("format ok");
    assert_eq!(formatted, src);
}

#[test]
fn triple_quoted_inline_escapes_and_trailing_quotes() {
    let src = "let a = \"\"\"hello\\nworld\"\"\"\n\
               let b = \"\"\"\"\"\"\n\
               let c = \"\"\"say \"hi\"\"\"\"\"\n\
               let c2 = \"\"\"say \"hi\"\"\"\"\n\
               let d = \"\"\"\n  \"\"\"\n\
               let e = \"\"\"  keep leading spaces\"\"\"\n";
    assert_eq!(let_string(src, "a"), "hello\nworld");
    assert_eq!(let_string(src, "b"), "");
    assert_eq!(let_string(src, "c"), "say \"hi\"\"");
    assert_eq!(let_string(src, "c2"), "say \"hi\"");
    assert_eq!(let_string(src, "d"), "");
    assert_eq!(let_string(src, "e"), "  keep leading spaces");
}

#[test]
fn triple_quoted_crlf_and_trailing_newline_via_blank_line() {
    let src = "let a = \"\"\"\r\n  one\r\n  two\r\n\"\"\"\r\n";
    assert_eq!(let_string(src, "a"), "one\ntwo");
    let src_nl = "let a = \"\"\"\n  one\n  two\n\n\"\"\"\n";
    assert_eq!(let_string(src_nl, "a"), "one\ntwo\n");
}

#[test]
fn raw_strings_keep_backslashes_quotes_and_newlines_verbatim() {
    let src = "let p = r\"C:\\audio\\kits\\snare.wav\"\n\
               let q = r#\"line 1 \"quoted\" \\n\nline 2\"#\n\
               let hh = r##\"contains \"# inside\"##\n";
    assert_eq!(let_string(src, "p"), r"C:\audio\kits\snare.wav");
    assert_eq!(let_string(src, "q"), "line 1 \"quoted\" \\n\nline 2");
    assert_eq!(let_string(src, "hh"), "contains \"# inside");
    let formatted = format_source("t.mz", src).expect("format ok");
    assert_eq!(formatted, src);
}

#[test]
fn raw_string_prefix_does_not_steal_identifier_r() {
    let src = "let r = 42\nlet x = r + 1\n";
    let parsed = parse("t.mz", src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.cst.text(), src);
}

#[test]
fn unterminated_triple_and_raw_strings_report_e0130() {
    for src in [
        "let a = \"\"\"\n  unterminated\n",
        "let a = \"\"\"abc\\\"\"\"",
        "let a = r#\"unterminated\nstill open",
    ] {
        let parsed = parse("t.mz", src);
        assert_eq!(parsed.cst.text(), src, "lossless CST for `{src}`");
        assert!(
            parsed.diagnostics.iter().any(|d| d.code == "E0130"),
            "expected E0130 for `{src}`, got {:?}",
            parsed.diagnostics
        );
    }
}
