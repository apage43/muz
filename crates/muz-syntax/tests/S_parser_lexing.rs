#![allow(non_snake_case)]
//! Lexing defects: unterminated literals, the legacy-syntax guard, number and pitch literals.

use muz_syntax::{ExprKind, Item, check_extension_and_legacy_guard, parse};

fn codes(src: &str) -> Vec<String> {
    parse("t.mz", src).diagnostics.into_iter().map(|d| d.code).collect()
}

fn let_value(src: &str, name: &str) -> ExprKind {
    let parsed = parse("t.mz", src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    for item in parsed.file.items {
        if let Item::Let(l) = item {
            if l.name.name == name {
                return l.value.kind;
            }
        }
    }
    panic!("no let {name}");
}

#[test]
fn unterminated_string_is_one_error_at_the_opening_quote_and_does_not_swallow_the_file() {
    let src = "let a = 1\nlet label = \"unterminated\nlet later = 2\ntrack t = p -> inst() -> master\n";
    let parsed = parse("t.mz", src);
    assert_eq!(parsed.cst.text(), src);
    let errs: Vec<_> = parsed.diagnostics.iter().collect();
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].code, "E0130");
    assert_eq!(errs[0].span.start as usize, src.find('"').unwrap());
    // The declarations after the broken line are still parsed.
    let names: Vec<String> = parsed
        .file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Let(l) => Some(l.name.name.clone()),
            Item::Track(t) => Some(t.name.name.clone()),
            _ => None,
        })
        .collect();
    assert!(names.contains(&"later".to_owned()), "{names:?}");
    assert!(names.contains(&"t".to_owned()), "{names:?}");
}

#[test]
fn unterminated_string_at_end_of_file_and_escaped_quote() {
    let src = "let a = \"abc\\\"";
    let parsed = parse("t.mz", src);
    assert_eq!(parsed.cst.text(), src);
    assert_eq!(codes(src), vec!["E0130"]);
    // A properly escaped quote inside a closed string is fine.
    assert!(matches!(let_value("let a = \"a\\\"b\"", "a"), ExprKind::StringLit(s) if s == "a\"b"));
}

#[test]
fn unterminated_block_comment_inside_score_is_reported_at_its_opener() {
    let src = "part lead : Mono {\n  score {\n    | c4:q d4:q e4:q f4:q | g4:h /* tweak e4:h |\n  }\n}\n";
    let parsed = parse("t.mz", src);
    assert_eq!(parsed.cst.text(), src);
    let e = parsed
        .diagnostics
        .iter()
        .find(|d| d.code == "E0100")
        .expect("E0100 for unterminated block comment");
    assert_eq!(e.span.start as usize, src.find("/*").unwrap());
}

#[test]
fn legacy_guard_ignores_comments_strings_and_user_functions() {
    let src = "fn vocal_phrase(text) = text\nlet a = vocal_phrase(\"la la\")\n// the old phrase(\"e4 q\") syntax is gone\nlet s = \"phrase(\\\"x\\\")\"\nlet r = m.phrase(\"x\")\n";
    assert!(check_extension_and_legacy_guard("g.mz", src).is_empty());
    assert!(parse("g.mz", src).diagnostics.is_empty(), "{:?}", parse("g.mz", src).diagnostics);
    let legacy = "let a = phrase(\"e4 q\")\nlet b = drum_grid (\"x...\")\n";
    let diags = check_extension_and_legacy_guard("g.mz", legacy);
    assert_eq!(diags.len(), 2, "{diags:?}");
    assert!(diags.iter().all(|d| d.code == "E0002"));
    assert_eq!(diags[0].span.start as usize, legacy.find("phrase").unwrap());
}
