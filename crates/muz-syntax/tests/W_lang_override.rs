#![allow(non_snake_case)]
//! The boundary policy written on an override: `[bars a..b, incoming = clip]`.

use muz_syntax::{IncomingSustains, Item, OverrideDecl, ParseOutput, format_source, parse};

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src);
    out
}

fn the_override(out: &ParseOutput) -> &OverrideDecl {
    out.file
        .items
        .iter()
        .find_map(|i| match i {
            Item::Override(o) => Some(o),
            _ => None,
        })
        .expect("an override")
}

const BODY: &str = " { score { | c4:w | } }\n";

#[test]
fn the_policy_follows_the_bars_or_stands_alone() {
    let out = p(&format!(
        "override a#1 / p [bars 2..3, incoming = clip]{BODY}"
    ));
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let o = the_override(&out);
    assert_eq!(o.incoming, IncomingSustains::Clip);
    let bars = o.bars.as_ref().expect("bars");
    assert_eq!((bars.start_bar, bars.end_bar), (2, 3));

    let out = p(&format!("override a / p [incoming = clip]{BODY}"));
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert_eq!(the_override(&out).incoming, IncomingSustains::Clip);
    assert!(the_override(&out).bars.is_none());

    for src in [
        format!("override a / p [bars 2..3, incoming = ring]{BODY}"),
        format!("override a / p [bars 2..3]{BODY}"),
        format!("override a / p{BODY}"),
    ] {
        let out = p(&src);
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
        assert_eq!(the_override(&out).incoming, IncomingSustains::Ring, "{src}");
    }
}

#[test]
fn an_unknown_attribute_or_policy_is_one_error() {
    for (src, word) in [
        (
            format!("override a / p [bars 1..2, incoming = cut]{BODY}"),
            "cut",
        ),
        (
            format!("override a / p [bars 1..2, outgoing = clip]{BODY}"),
            "outgoing",
        ),
    ] {
        let out = p(&src);
        let codes: Vec<_> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(codes, vec!["E0144"], "{:?}", out.diagnostics);
        assert!(out.diagnostics[0].message.contains(word));
        assert!(out.diagnostics[0].message.contains("incoming = clip"));
    }
}

#[test]
fn the_formatter_keeps_the_policy() {
    let src = "override a#1 / p [bars 2..3, incoming = clip] {\n  score {\n    | c4:w |\n  }\n}\n";
    let formatted = format_source("t.mz", src).expect("formats");
    assert!(
        formatted.contains("[bars 2..3, incoming = clip]"),
        "{formatted}"
    );
    assert_eq!(
        the_override(&p(&formatted)).incoming,
        IncomingSustains::Clip
    );
}
