#![allow(non_snake_case)]
//! A parse error is reported once.

use muz_syntax::parse;

#[test]
fn X_syntax_an_unclosed_call_argument_is_one_diagnostic() {
    let src = "let sideways = 3\nlet p = [1]\n\
               part a : Poly = stack([p]).with(strum(sideways 30ms))\nlet after = 1\n";
    let out = parse("t.mz", src);
    let found: Vec<(&str, &str)> = out
        .diagnostics
        .iter()
        .map(|d| {
            (
                d.code.as_str(),
                &src[d.span.start as usize..d.span.end as usize],
            )
        })
        .collect();
    assert_eq!(found, [("E0101", "30ms")], "{:?}", out.diagnostics);
}
