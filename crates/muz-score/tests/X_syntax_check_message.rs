#![allow(non_snake_case)]
//! The message after `check <expr>,` is any expression that gives a string.

use muz_score::compile_source_str;

const BASE: &str = "piece checks
meter 4/4
tempo 120bpm
form a:1
part lead in a : Poly { score { | c4:w | } }
track t = lead -> synth.studio() -> master
let n = 3
";

#[test]
fn X_syntax_a_check_message_is_an_evaluated_string_expression() {
    let src =
        format!("{BASE}check n == 4, \"n is \" + str(n)\ncheck n == 3, format(\"{{}} ok\", n)\n");
    let ws = compile_source_str("checks.mz", &src).unwrap_or_else(|e| panic!("{e:#?}"));
    let got: Vec<(bool, Option<&str>)> = ws
        .check_assertions
        .iter()
        .map(|c| (c.passed, c.message.as_deref()))
        .collect();
    assert_eq!(got, [(false, Some("n is 3")), (true, Some("3 ok"))]);
}

#[test]
fn X_syntax_a_check_message_that_is_not_a_string_is_an_error_at_the_message() {
    let src = format!("{BASE}check n == 3, n + 1\n");
    let errs = compile_source_str("checks.mz", &src).expect_err("not a string");
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0423");
    let at = &src[errs[0].span.start as usize..errs[0].span.end as usize];
    assert_eq!(at, "n + 1");
}

#[test]
fn X_syntax_a_broken_check_message_is_reported_even_when_the_check_passes() {
    let src = format!("{BASE}check n == 3, str(1 / 0)\n");
    let errs = compile_source_str("checks.mz", &src).expect_err("message fails");
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0334");
    let at = &src[errs[0].span.start as usize..errs[0].span.end as usize];
    assert_eq!(at, "str(1 / 0)");
}
