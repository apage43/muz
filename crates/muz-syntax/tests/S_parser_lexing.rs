#![allow(non_snake_case)]
//! Lexing defects: unterminated literals, the legacy-syntax guard, number and pitch literals.

use muz_syntax::{ExprKind, Item, check_extension_and_legacy_guard, parse};

fn codes(src: &str) -> Vec<String> {
    parse("t.mz", src)
        .diagnostics
        .into_iter()
        .map(|d| d.code.to_string())
        .collect()
}

fn let_value(src: &str, name: &str) -> ExprKind {
    let parsed = parse("t.mz", src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    for item in parsed.file.items {
        if let Item::Let(l) = item
            && l.name.name == name
        {
            return l.value.kind;
        }
    }
    panic!("no let {name}");
}

#[test]
fn unterminated_string_is_one_error_at_the_opening_quote_and_does_not_swallow_the_file() {
    let src =
        "let a = 1\nlet label = \"unterminated\nlet later = 2\ntrack t = p -> inst() -> master\n";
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
    let src =
        "part lead : Mono {\n  score {\n    | c4:q d4:q e4:q f4:q | g4:h /* tweak e4:h |\n  }\n}\n";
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
    assert!(
        parse("g.mz", src).diagnostics.is_empty(),
        "{:?}",
        parse("g.mz", src).diagnostics
    );
    let legacy = "let a = phrase(\"e4 q\")\nlet b = drum_grid (\"x...\")\n";
    let diags = check_extension_and_legacy_guard("g.mz", legacy);
    assert_eq!(diags.len(), 2, "{diags:?}");
    assert!(diags.iter().all(|d| d.code == "E0002"));
    assert_eq!(diags[0].span.start as usize, legacy.find("phrase").unwrap());
}

#[test]
fn sharp_and_flat_spellings_cross_the_octave_boundary() {
    use muz_syntax::parse_scientific_pitch;
    assert_eq!(parse_scientific_pitch("b#4"), Some(72.0));
    assert_eq!(parse_scientific_pitch("cb4"), Some(59.0));
    assert_eq!(parse_scientific_pitch("B#3"), Some(60.0));
    assert_eq!(parse_scientific_pitch("Cb5"), Some(71.0));
    assert_eq!(parse_scientific_pitch("e#4"), Some(65.0));
    assert_eq!(parse_scientific_pitch("fb4"), Some(64.0));
    assert_eq!(parse_scientific_pitch("c4"), Some(60.0));
    // Pitch classes still wrap: the key/chord root of `B#` is C.
    assert_eq!(
        muz_syntax::parse_pitch_class("B#").map(|p| p.0),
        Some(muz_types::PitchClass::C)
    );
    // Score blocks use the same rule.
    let parsed = parse("t.mz", "let p = score { | b#4:q cb4:q | }\n");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let Item::Let(l) = &parsed.file.items[0] else {
        panic!()
    };
    let ExprKind::Score(blk) = &l.value.kind else {
        panic!()
    };
    let midis: Vec<f64> = blk.segments[0].bars[0]
        .items
        .iter()
        .filter_map(|it| match it {
            muz_syntax::ScoreItem::Note { pitch, .. } => match &pitch.from {
                muz_syntax::PitchAtom::Scientific { midi, .. } => Some(*midi),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(midis, vec![72.0, 59.0]);
}

#[test]
fn parenthesized_chord_extensions_parse() {
    use muz_syntax::parse_chord_spec;
    let a = parse_chord_spec("Em(add9)").unwrap();
    assert_eq!(
        a.intervals_semitones,
        parse_chord_spec("Emadd9").unwrap().intervals_semitones
    );
    let b = parse_chord_spec("G7(b9,#11)").unwrap();
    assert_eq!(b.intervals_semitones, vec![0, 4, 7, 10, 13, 18]);
    // A bare number in parentheses adds only that tension.
    assert_eq!(
        parse_chord_spec("C7(13)").unwrap().intervals_semitones,
        vec![0, 4, 7, 10, 21]
    );
    assert_eq!(
        parse_chord_spec("C(6/9)").unwrap().intervals_semitones,
        vec![0, 4, 7, 9, 14]
    );
    assert_eq!(
        parse_chord_spec("C7(b9)/E").unwrap().bass,
        muz_types::PitchClass::E
    );
    assert_eq!(
        parse_chord_spec("C7sus2").unwrap().intervals_semitones,
        vec![0, 2, 7, 10]
    );
    assert!(
        parse_chord_spec("Cm(add9")
            .unwrap_err()
            .contains("unclosed")
    );
    assert!(parse_chord_spec("Cm()").is_err());
    assert!(parse_chord_spec("Cm(zz)").unwrap_err().contains("zz"));
    let src = "harmony verse = | Em(add9) | G7(b9,#11) |\n";
    let parsed = parse("t.mz", src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
}

#[test]
fn scientific_notation_number_literals() {
    let num = |src: &str| match let_value(src, "x") {
        ExprKind::Number { value, unit, .. } => (value, unit),
        other => panic!("{other:?}"),
    };
    assert_eq!(num("let x = 1e3").0, 1000.0);
    assert_eq!(num("let x = 2.5E-4").0, 2.5e-4);
    assert_eq!(num("let x = 1e+2").0, 100.0);
    assert_eq!(num("let x = 1e3Hz"), (1000.0, muz_syntax::UnitSuffix::Hz));
}
