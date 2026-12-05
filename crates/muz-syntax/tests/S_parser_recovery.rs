#![allow(non_snake_case)]
//! Error recovery: one typo gives at most a few diagnostics, unclosed delimiters cite their
//! opener, deep nesting is a diagnostic, and the CST stays lossless throughout.

use muz_syntax::{BinaryOp, ExprKind, Item, ParseOutput, Stmt, UnaryOp, parse};

const BASE: &str = r#"piece probe

meter 4/4
tempo 120bpm
key C major
form a:2

patch tone(cutoff: Freq = 1.8kHz) : Instrument {
  node o = osc.saw(note.freq)
  node f = filter.svf_lp(o, cutoff, q = 0.8)
  out stereo(f * env.adsr(8ms, 180ms, 65%, 240ms))
}

part lead in a : Mono {
  score {
    | c4:q d4:q e4:q f4:q | g4:h e4:h |
  }
}

let later = 1beats

track t = lead -> tone() -> master @ -6dB
"#;

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src, "CST must stay lossless");
    out
}

fn codes(out: &ParseOutput) -> Vec<&str> {
    out.diagnostics.iter().map(|d| d.code.as_str()).collect()
}

fn item_names(out: &ParseOutput) -> Vec<String> {
    out.file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Patch(d) => Some(format!("patch {}", d.name.name)),
            Item::Part(d) => Some(format!("part {}", d.name.name)),
            Item::Let(d) => Some(format!("let {}", d.name.name)),
            Item::Track(d) => Some(format!("track {}", d.name.name)),
            _ => None,
        })
        .collect()
}

fn assert_tail_items_survive(out: &ParseOutput) {
    let names = item_names(out);
    for want in ["let later", "track t"] {
        assert!(names.iter().any(|n| n == want), "{want} lost: {names:?}");
    }
}

#[test]
fn base_probe_is_clean() {
    let out = p(BASE);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn misspelled_declaration_keyword_is_one_diagnostic_with_a_suggestion() {
    let src = BASE.replace("part lead in a", "prat lead in a");
    let out = p(&src);
    assert_eq!(codes(&out), vec!["E0102"], "{:?}", out.diagnostics);
    assert!(out.diagnostics[0].message.contains("did you mean `part`"));
    assert_tail_items_survive(&out);
}

#[test]
fn unclosed_patch_brace_cites_the_opener_and_later_items_parse() {
    let src = BASE.replacen("240ms))\n}\n", "240ms))\n\n", 1);
    let out = p(&src);
    assert_eq!(codes(&out), vec!["E0131"], "{:?}", out.diagnostics);
    let open = src.find("Instrument {").unwrap() + "Instrument ".len();
    assert_eq!(out.diagnostics[0].span.start as usize, open);
    assert!(
        out.diagnostics[0].message.contains("line 8"),
        "{}",
        out.diagnostics[0].message
    );
    let names = item_names(&out);
    assert!(names.contains(&"part lead".to_owned()), "{names:?}");
    assert_tail_items_survive(&out);
}

#[test]
fn unclosed_part_and_score_braces_cite_their_openers() {
    // Part body missing its `}`.
    let src = BASE.replacen("  }\n}\n\nlet later", "  }\n\nlet later", 1);
    let out = p(&src);
    assert_eq!(codes(&out), vec!["E0131"], "{:?}", out.diagnostics);
    assert_eq!(
        out.diagnostics[0].span.start as usize,
        src.find("Mono {").unwrap() + "Mono ".len()
    );
    assert_tail_items_survive(&out);
    // Score block missing its `}`: the part's `}` closes the score, so the part is unclosed.
    let src = BASE.replacen("e4:h |\n  }\n}", "e4:h |\n}", 1);
    let out = p(&src);
    assert_eq!(codes(&out), vec!["E0131"], "{:?}", out.diagnostics);
    assert_tail_items_survive(&out);
}

#[test]
fn malformed_score_word_is_one_diagnostic() {
    let src = BASE.replace("e4:q f4:q |", "e4q f4:q |");
    let out = p(&src);
    assert_eq!(codes(&out), vec!["E0110"], "{:?}", out.diagnostics);
    assert!(out.diagnostics[0].message.contains("e4q"));
    let src = BASE.replace("e4:q f4:q |", "$ e4:q f4:q |");
    let out = p(&src);
    assert_eq!(codes(&out), vec!["E0110"], "{:?}", out.diagnostics);
}

#[test]
fn unclosed_paren_at_end_of_file_cites_the_opener() {
    let src = "let x = foo(1, 2";
    let out = p(src);
    assert_eq!(codes(&out), vec!["E0131"], "{:?}", out.diagnostics);
    assert_eq!(
        out.diagnostics[0].span.start as usize,
        src.find('(').unwrap()
    );
    let src = "let x = [1, 2\nlet y = 3\n";
    let out = p(src);
    assert_eq!(codes(&out), vec!["E0131"], "{:?}", out.diagnostics);
    assert_eq!(item_names(&out), vec!["let x", "let y"]);
}

#[test]
fn a_bad_statement_in_a_block_is_one_diagnostic() {
    let src = "fn f() {\n  let x = $ + 1\n  x\n}\nlet y = 1\n";
    let out = p(src);
    assert_eq!(codes(&out), vec!["E0114"], "{:?}", out.diagnostics);
    assert_eq!(item_names(&out), vec!["let y"]);
    let Item::Fn(f) = &out.file.items[0] else {
        panic!("fn survives")
    };
    assert!(
        f.tail.is_some(),
        "tail after the bad statement still parses"
    );
    // A missing value at end of file is reported.
    let out = p("let x =");
    assert_eq!(codes(&out), vec!["E0114"], "{:?}", out.diagnostics);
}

#[test]
fn a_failed_declaration_does_not_nest_later_items_in_the_cst() {
    use muz_syntax::{SyntaxElement, SyntaxKind};
    let src =
        "let x = )\npatch p(a: Freq = ) : Instrument\nlet y = 1\nfn g() = fn(a) => \nlet z = 2\n";
    let out = p(src);
    let top: Vec<SyntaxKind> = out
        .cst
        .children
        .iter()
        .filter_map(|c| match c {
            SyntaxElement::Node(n) => Some(n.kind),
            SyntaxElement::Token(_) => None,
        })
        .collect();
    let lets = top.iter().filter(|k| **k == SyntaxKind::LetDecl).count();
    assert_eq!(
        lets, 3,
        "every `let` is a direct child of the file: {top:?}"
    );
}

#[test]
fn stray_top_level_tokens_are_reported_once_per_run() {
    let out = p("let a = 1\n) ) ) $ $\nlet b = 2\n");
    assert_eq!(codes(&out), vec!["E0102"], "{:?}", out.diagnostics);
    assert_eq!(item_names(&out), vec!["let a", "let b"]);
}

fn deep(open: &str, mid: &str, close: &str, n: usize) -> String {
    format!(
        "let x = {}{}{}\nlet after = 1\n",
        open.repeat(n),
        mid,
        close.repeat(n)
    )
}

#[test]
fn deep_nesting_is_one_diagnostic_not_a_stack_overflow() {
    for src in [
        deep("(", "1", ")", 20_000),
        deep("[", "1", "]", 20_000),
        deep("f(", "1", ")", 20_000),
        deep("-", "1", "", 20_000),
        deep("{ ", "1", " }", 20_000),
        deep("fn(x) => ", "1", "", 5_000),
    ] {
        let out = p(&src);
        assert_eq!(
            codes(&out),
            vec!["E0140"],
            "{:?}",
            &out.diagnostics[..out.diagnostics.len().min(3)]
        );
        assert_eq!(
            item_names(&out).last().map(String::as_str),
            Some("let after")
        );
    }
    // Ordinary nesting is fine.
    let out = p(&deep("(", "1", ")", 50));
    assert!(out.diagnostics.is_empty());
}

fn fn_tail(out: &ParseOutput, idx: usize) -> &ExprKind {
    let Item::Fn(f) = &out.file.items[idx] else {
        panic!()
    };
    &f.tail.as_ref().expect("tail").kind
}

#[test]
fn percent_before_an_operand_is_modulo() {
    let out = p("fn f(n) { 16%n }\nlet x = 10%3\nlet y = 50%\nlet z = x%(y)\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert!(matches!(
        fn_tail(&out, 0),
        ExprKind::Binary {
            op: BinaryOp::Mod,
            ..
        }
    ));
    let lets: Vec<_> = out
        .file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Let(l) => Some(&l.value.kind),
            _ => None,
        })
        .collect();
    assert!(matches!(
        lets[0],
        ExprKind::Binary {
            op: BinaryOp::Mod,
            ..
        }
    ));
    assert!(matches!(
        lets[1],
        ExprKind::Number {
            unit: muz_syntax::UnitSuffix::Percent,
            ..
        }
    ));
    assert!(matches!(
        lets[2],
        ExprKind::Binary {
            op: BinaryOp::Mod,
            ..
        }
    ));
}

#[test]
fn an_operator_at_the_start_of_a_line_does_not_continue_a_statement() {
    let out = p("fn neg(a) {\n  let b = a\n  -b\n}\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Item::Fn(f) = &out.file.items[0] else {
        panic!()
    };
    assert!(matches!(&f.body[0], Stmt::Let(l) if matches!(l.value.kind, ExprKind::Ident(_))));
    assert!(matches!(
        fn_tail(&out, 0),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            ..
        }
    ));
    // A signed line that is not the block's value would be silently dropped: reported.
    let out = p("fn f(a) {\n  let x = a\n    - 1\n  x\n}\n");
    assert_eq!(codes(&out), vec!["E0141"], "{:?}", out.diagnostics);
    // So is one whose sign sits under a binary operator, in a fn or a patch body.
    let out = p("fn f(a, b) {\n  let x = a * 0.5\n    + b * 0.25\n  x\n}\n");
    assert_eq!(codes(&out), vec!["E0141"], "{:?}", out.diagnostics);
    let out = p(
        "patch k() : Instrument {\n  node a = osc.sine(note.freq)\n  let sig = a * 0.5\n    + a * 0.25\n  out stereo(sig)\n}\n",
    );
    assert_eq!(codes(&out), vec!["E0141"], "{:?}", out.diagnostics);
    // A closing `+` line would replace the block's value with its own: reported too.
    let out = p("fn f(a, b) {\n  let x = a\n  + b\n}\n");
    assert_eq!(codes(&out), vec!["E0141"], "{:?}", out.diagnostics);
    // At top level the stray comparator is reported instead of joining the `let`.
    let out = p("let u = 5\n  < 6\n");
    assert!(!out.diagnostics.is_empty());
    let Item::Let(l) = &out.file.items[0] else {
        panic!()
    };
    assert!(matches!(l.value.kind, ExprKind::Number { .. }));
    // Inside brackets line breaks stay insignificant, and `.` / `->` continuations work.
    let out = p(
        "let z = (1\n  - 2)\nlet w = [1\n  + 2]\nlet c = xs\n  .map(f)\n  .filter(g)\ntrack t = p -> inst()\n  -> master\n",
    );
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Item::Let(l) = &out.file.items[0] else {
        panic!()
    };
    assert!(matches!(
        l.value.kind,
        ExprKind::Binary {
            op: BinaryOp::Sub,
            ..
        }
    ));
}

#[test]
fn prefix_comparators_are_valid_only_in_check_rule_arguments() {
    let out = p("let x = < 5\n");
    assert_eq!(codes(&out), vec!["E0135"], "{:?}", out.diagnostics);
    let out = p("check t: range(foo(< 3))\n");
    assert_eq!(codes(&out), vec!["E0135"], "{:?}", out.diagnostics);
    let out = p("let t = [< 3, > 0.95]\n");
    assert_eq!(codes(&out), vec!["E0135", "E0135"], "{:?}", out.diagnostics);
    let out =
        p("check master: true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95), x(max = <= 3)\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn malformed_declarations_are_diagnosed() {
    let out =
        p("form a:1\npart lead in a : Mono {\n  score { | c4:w | }\n  score { | d4:w | }\n}\n");
    assert_eq!(codes(&out), vec!["E0136"], "{:?}", out.diagnostics);
    let Item::Part(pd) = &out.file.items[1] else {
        panic!()
    };
    // The first block is kept, not silently replaced by the second.
    let s = pd.body.score.as_ref().unwrap();
    assert_eq!(s.span.start as usize, out.cst.text().find("score").unwrap());

    let out = p("part v : Vocal(mode = Bogus, vioce = \"x\") { score { | c4:w | } }\n");
    assert_eq!(codes(&out), vec!["E0137", "E0137"], "{:?}", out.diagnostics);
    let out = p("part v : Vocal(\"a\", \"b\", voice = \"c\", mode = 3) { score { | c4:w | } }\n");
    assert_eq!(
        codes(&out),
        vec!["E0137", "E0137", "E0137"],
        "{:?}",
        out.diagnostics
    );
    let out = p("part v : Vocal(voice = \"alto\", mode = Rap) { score { | c4:w | } }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);

    let out = p("meter 300/4\n");
    assert_eq!(codes(&out), vec!["E0138"], "{:?}", out.diagnostics);
    let out = p("meter 0/4\n");
    assert_eq!(codes(&out), vec!["E0138"]);
    let out = p("meter 4/3\n");
    assert_eq!(codes(&out), vec!["E0103"]);
    let out = p("meter 4/4, a [bar 5..8]: 7/8\n");
    assert_eq!(codes(&out), vec!["E0139"], "{:?}", out.diagnostics);
    let out = p("form a:0 b:99999999999\n");
    assert_eq!(codes(&out), vec!["E0138", "E0138"], "{:?}", out.diagnostics);
    let out = p(
        "let p = score { | c4:w | * 0 }\nharmony a = | C | * 0\noverride a#0 / p { score { | c4:w | } }\n",
    );
    assert_eq!(
        codes(&out),
        vec!["E0138", "E0138", "E0138"],
        "{:?}",
        out.diagnostics
    );
}
