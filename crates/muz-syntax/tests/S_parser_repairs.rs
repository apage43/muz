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
        assert_eq!(
            codes(&out),
            vec!["E0140"],
            "{prefix}: {:?}",
            &out.diagnostics[..out.diagnostics.len().min(3)]
        );
        let d = &out.diagnostics[0];
        assert!(
            d.span.end > d.span.start,
            "E0140 spans the token where nesting gives up"
        );
        assert!(matches!(out.file.items.last(), Some(Item::Let(l)) if l.name.name == "after"));
    }
    // Ordinary if/else chains and curried lambdas still parse.
    let out = p(
        "fn f(x) = if x < 0 { 0 } else if x < 1 { 1 } else if x < 2 { 2 } else { 3 }\nlet g = fn(a) fn(b) a + b\n",
    );
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn two_statements_on_one_line_are_an_error() {
    // `16% n` is the percentage `16%` followed by `n`: the block used to return `n` silently.
    let out = p("fn f(n) { 16% n }\n");
    assert_eq!(codes(&out), vec!["E0142"], "{:?}", out.diagnostics);
    assert!(
        out.diagnostics[0].message.contains("percentage"),
        "{}",
        out.diagnostics[0].message
    );
    let out = p("fn f(a, b) { a b }\n");
    assert_eq!(codes(&out), vec!["E0142"], "{:?}", out.diagnostics);
    assert!(!out.diagnostics[0].message.contains("percentage"));
    // A run of such lines (a record table that lost its braces) reports once.
    let out = p("fn f() {\n  a b\n  c d\n  e f\n}\nlet z = 1\n");
    assert_eq!(codes(&out), vec!["E0142"], "{:?}", out.diagnostics);
    // `;`, line breaks and closers separate statements as before.
    let out =
        p("fn f(n) { let a = 16 %n; let b = 16 % n; a + b }\nfn g(n) {\n  let a = n\n  a\n}\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Item::Fn(f) = &out.file.items[0] else {
        panic!()
    };
    assert_eq!(f.body.len(), 2);
}

#[test]
fn percent_followed_by_a_space_at_top_level_explains_itself() {
    let out = p("let x = 10% 3\nlet y = 2\n");
    assert_eq!(codes(&out), vec!["E0102"], "{:?}", out.diagnostics);
    let msg = &out.diagnostics[0].message;
    assert!(
        msg.contains("after declaration on this line") && msg.contains("percentage"),
        "{msg}"
    );
    assert!(matches!(out.file.items.last(), Some(Item::Let(l)) if l.name.name == "y"));
    let out = p("let x = 10 % 3\n");
    assert!(out.diagnostics.is_empty());
    let Item::Let(l) = &out.file.items[0] else {
        panic!()
    };
    assert!(matches!(
        l.value.kind,
        ExprKind::Binary {
            op: BinaryOp::Mod,
            ..
        }
    ));
}

#[test]
fn a_line_starting_with_an_operator_says_why_it_does_not_continue() {
    // Top level: leading `*`, `+`, `-`, `&&` and comparison lines.
    for op in ["* scale", "+ offset", "- offset", "&& ok", "< 6", "== 3"] {
        let src = format!("let total = base\n  {op}\nlet next = 1\n");
        let out = p(&src);
        assert_eq!(codes(&out), vec!["E0141"], "{op}: {:?}", out.diagnostics);
        assert!(
            out.diagnostics[0]
                .message
                .contains("line break ends the previous expression")
        );
        assert!(matches!(out.file.items.last(), Some(Item::Let(l)) if l.name.name == "next"));
    }
    // Inside a block: an operator that cannot start an expression.
    let out = p("fn f(a) {\n  let t = a\n    * 2\n  t\n}\n");
    assert_eq!(codes(&out), vec!["E0141"], "{:?}", out.diagnostics);
    // Inside a part body: a `lyrics` expression continued on the next line.
    let out = p("part v : Vocal {\n  lyrics verse\n    + chorus\n  score { | c4:w | }\n}\n");
    assert_eq!(codes(&out), vec!["E0141"], "{:?}", out.diagnostics);
    // Continuing by ending the line with the operator, or with parentheses, works.
    let out = p("let total = base *\n  scale +\n  offset\nlet t2 = (base\n  * scale)\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn pitch_shaped_named_arguments_are_labels() {
    let out = p("let r = kit(C1 = \"kick\", D1 = \"snare\")\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Item::Let(l) = &out.file.items[0] else {
        panic!()
    };
    let ExprKind::Call { args, .. } = &l.value.kind else {
        panic!()
    };
    let names: Vec<_> = args
        .iter()
        .map(|a| a.name.as_ref().unwrap().name.as_str())
        .collect();
    assert_eq!(names, ["C1", "D1"]);
}

fn score_items(out: &ParseOutput) -> Vec<muz_syntax::ScoreItem> {
    let Item::Let(l) = &out.file.items[0] else {
        panic!()
    };
    let ExprKind::Score(blk) = &l.value.kind else {
        panic!()
    };
    blk.segments
        .iter()
        .flat_map(|s| s.bars.iter().flat_map(|b| b.items.clone()))
        .collect()
}

fn note_durations(src: &str) -> Vec<(i64, i64)> {
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    score_items(&out)
        .into_iter()
        .filter_map(|i| match i {
            muz_syntax::ScoreItem::Note {
                duration: Some(d), ..
            } => Some((d.beats_numer, d.beats_denom)),
            _ => None,
        })
        .collect()
}

#[test]
fn score_numbers_that_do_not_fit_are_reported_not_defaulted() {
    // Valid durations keep their values.
    assert_eq!(
        note_durations("let s = score { | c4:1/16 d4:15/16 e4:q/3 f4:3 g4:h. | }\n"),
        [(1, 16), (15, 16), (1, 3), (3, 1), (6, 2)]
    );
    // Zero, missing and overflowing numbers used to become 1 silently.
    for bad in [
        "c4:0",
        "c4:1/0",
        "c4:q/0",
        "c4:99999999999999999999",
        "c4:1/",
        "c4:3/99999999",
    ] {
        let out = p(&format!("let s = score {{ | {bad} d4:q | }}\n"));
        assert_eq!(codes(&out), vec!["E0138"], "{bad}: {:?}", out.diagnostics);
        let span = out.diagnostics[0].span;
        assert!(span.end > span.start, "{bad}: the duration is underlined");
    }
    // Chord degrees and octaves that do not fit.
    for bad in ["^300", "^1_99", "^-", "#^3_-9"] {
        let out = p(&format!("let s = score {{ | {bad}:q | }}\n"));
        assert_eq!(codes(&out), vec!["E0138"], "{bad}: {:?}", out.diagnostics);
    }
    let out = p("let s = score { | ^3_5:q b^7_-1:q ^-2:q | }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn spellings_that_cross_out_of_the_midi_range_are_reported() {
    use muz_syntax::parse_scientific_pitch;
    // Applying the accidental after the octave can leave 0..=127 at the edges.
    assert_eq!(parse_scientific_pitch("cb-1"), None);
    assert_eq!(parse_scientific_pitch("b#9"), None);
    assert_eq!(parse_scientific_pitch("c-1"), Some(0.0));
    assert_eq!(parse_scientific_pitch("g9"), Some(127.0));
    for bad in ["cb-1", "b#9", "a9", "c-2"] {
        let out = p(&format!("let s = score {{ | {bad}:q c4:q | }}\n"));
        assert_eq!(codes(&out), vec!["E0143"], "{bad}: {:?}", out.diagnostics);
        assert!(out.diagnostics[0].message.contains(bad));
    }
    // Uppercase literals in expressions used to fall back to middle C.
    let out = p("let hi = G#9\nlet ok = G9\n");
    assert_eq!(codes(&out), vec!["E0143"], "{:?}", out.diagnostics);
    let Item::Let(l) = &out.file.items[1] else {
        panic!()
    };
    assert!(matches!(l.value.kind, ExprKind::PitchLit { midi, .. } if midi == 127.0));
}

#[test]
fn chord_symbols_c69_and_parenthesized_major_seventh() {
    use muz_syntax::parse_chord_spec;
    // `C69` is C6/9, not C6 plus a dominant ninth (which added a minor seventh).
    assert_eq!(
        parse_chord_spec("C69").unwrap().intervals_semitones,
        parse_chord_spec("C6/9").unwrap().intervals_semitones
    );
    assert!(
        !parse_chord_spec("C69")
            .unwrap()
            .intervals_semitones
            .contains(&10)
    );
    assert_eq!(
        parse_chord_spec("Cm(maj7)").unwrap().intervals_semitones,
        parse_chord_spec("CmMaj7").unwrap().intervals_semitones
    );
}

#[test]
fn legacy_guard_skips_a_locally_defined_phrase_function() {
    let out = p("fn phrase(text) = text\nlet a = phrase(\"la la\")\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let out = p("let drum_grid = fn(s) => s\nlet a = drum_grid(\"x...\")\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    // Without a local definition the v1 idiom is still rejected.
    let out = p("let a = phrase(\"e4 q\")\n");
    assert_eq!(codes(&out), vec!["E0002"]);
}

#[test]
fn a_lyrics_literal_may_span_lines_but_other_strings_may_not() {
    let src = "form a:2\npart v in a : Vocal(voice = \"alto\") {\n  score { | c4:h d4:h | e4:w | }\n  lyrics \"one two |\n          three\"\n  with gate(90%)\n}\nlet z = 1\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Item::Part(part) = &out.file.items[1] else {
        panic!()
    };
    let (text, span) = part.body.lyrics.as_ref().expect("literal lyrics");
    assert_eq!(text, "one two |\n          three");
    assert_eq!(
        &src[span.start as usize..span.end as usize],
        "\"one two |\n          three\""
    );
    assert_eq!(
        part.body.modifiers.len(),
        1,
        "the clause after the lyrics still parses"
    );
    // An unclosed lyrics literal is still one E0130 at its own line.
    let src = "form a:1\npart v in a : Vocal { score { | c4:w | }\n  lyrics \"la\n}\nlet z = 1\n";
    let out = p(src);
    assert_eq!(codes(&out), vec!["E0130"], "{:?}", out.diagnostics);
    // Any other string still ends at its line.
    let out = p("let s = \"one\ntwo\"\n");
    assert!(codes(&out).contains(&"E0130"), "{:?}", out.diagnostics);
}
