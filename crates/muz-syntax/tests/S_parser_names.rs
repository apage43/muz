#![allow(non_snake_case)]
//! Names: pitch-shaped words, reserved and contextual keywords, record keys, section refs.

use muz_syntax::{BinaryOp, ExprKind, Item, ParseOutput, RecordEntry, parse};

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src);
    out
}

fn codes(out: &ParseOutput) -> Vec<&str> {
    out.diagnostics.iter().map(|d| d.code.as_str()).collect()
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
fn binding_a_pitch_shaped_name_is_one_clear_diagnostic() {
    let out = p("let F1 = [1, 2]\nlet G2 = [3]\nlet B1 = [4]\nlet ok = 1\n");
    assert_eq!(
        codes(&out),
        vec!["E0132", "E0132", "E0132"],
        "{:?}",
        out.diagnostics
    );
    assert!(out.diagnostics[0].message.contains("pitch literal"));
    assert_eq!(out.diagnostics[0].span.start, 4);
    assert_eq!(out.file.items.len(), 4, "declarations still parse");
    // Section names in `form` follow the same rule, without a per-token cascade.
    let out = p("form A1:4 A2:4\n");
    assert_eq!(codes(&out), vec!["E0132", "E0132"], "{:?}", out.diagnostics);
    // Function and parameter names too.
    let out = p("fn f(C4) = 1\n");
    assert_eq!(codes(&out), vec!["E0132"]);
}

#[test]
fn section_occurrence_written_against_a_one_letter_section() {
    let out = p(
        "form A:4 B:4 A:4\npart p in A#2 = score { | c4:w | }\npart q in A #1 = score { | c4:w | }\n",
    );
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let secs: Vec<_> = out
        .file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Part(pd) => pd.section.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(secs[0].name, "A");
    assert_eq!(secs[0].occurrence, Some(2));
    assert_eq!(secs[1].occurrence, Some(1));
    let out = p("override A#2 / p { score { | c4:w | } }\nharmony B#1 = | C |\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn subtraction_from_a_one_letter_binding_is_not_a_pitch() {
    let out = p("let A = 100\nlet y = A-1\nlet z = Bb-2\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    for name in ["y", "z"] {
        let ExprKind::Binary { op, lhs, rhs } = let_value(&out, name) else {
            panic!("{name} should be a subtraction");
        };
        assert_eq!(*op, BinaryOp::Sub);
        assert!(matches!(lhs.kind, ExprKind::Ident(_)));
        assert!(matches!(rhs.kind, ExprKind::Number { .. }));
    }
    // Positive-octave uppercase pitch literals still work in expressions.
    let out = p("let r = G3..F5\n");
    assert!(out.diagnostics.is_empty());
}

#[test]
fn pitch_shaped_record_keys_and_fields_are_labels() {
    let out = p("let m = { C1: \"kick\", D1: \"snare\" }\nlet k = m.C1\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let ExprKind::Record(entries) = let_value(&out, "m") else {
        panic!()
    };
    let keys: Vec<_> = entries
        .iter()
        .map(|e| match e {
            RecordEntry::Field { key, .. } => key.as_str(),
            RecordEntry::Spread { .. } => "...",
        })
        .collect();
    assert_eq!(keys, vec!["C1", "D1"]);
}

#[test]
fn reserved_keywords_are_rejected_once_at_the_binding_site() {
    let out = p("let node = 3\n");
    assert_eq!(codes(&out), vec!["E0133"]);
    assert!(out.diagnostics[0].message.contains("reserved"));
    let out = p("fn f(in, with) = 1\n");
    assert_eq!(codes(&out), vec!["E0133", "E0133"]);
}

#[test]
fn contextual_keywords_are_names_in_binding_and_reference_positions() {
    let src = "let piece = 1\nlet override = 2\nlet automate = 3\nlet asset = 4\nlet use = 5\nlet pub = 6\nlet z = piece + override + automate + asset + use + pub\nfn g(track, part, bars) = track + part + bars\nfn h() {\n  let out = 1\n  out + 1\n}\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn record_keys_never_parse_as_blocks() {
    let out = p("let m = { out: 1, node: 2, if: 3 }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert!(matches!(let_value(&out, "m"), ExprKind::Record(e) if e.len() == 3));
    // Numeric keys parse as a record with one targeted diagnostic.
    let out = p("let r = { 36: \"kick\", 38: \"snare\" }\n");
    assert_eq!(codes(&out), vec!["E0134", "E0134"], "{:?}", out.diagnostics);
    assert!(matches!(let_value(&out, "r"), ExprKind::Record(e) if e.len() == 2));
    // A brace-bodied function whose body is `key: value` returns the record.
    let out = p("fn mk() { a: 1 }\nfn e() {}\nfn b() { 1 }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let tails: Vec<_> = out
        .file
        .items
        .iter()
        .map(|i| match i {
            Item::Fn(f) => f
                .tail
                .as_ref()
                .map(|t| matches!(t.kind, ExprKind::Record(_))),
            _ => panic!(),
        })
        .collect();
    assert_eq!(tails, vec![Some(true), None, Some(false)]);
}

#[test]
fn expected_name_errors_mention_pitch_literals() {
    let out = p("let x: C1 = 3\n");
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "E0101" && d.message.contains("pitch literal `C1`")),
        "{:?}",
        out.diagnostics
    );
}
