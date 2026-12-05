//! The recursion limit counts function calls: the compiler evaluates on a
//! deep-stack thread, so legal recursion thousands of calls deep works and a
//! runaway recursion ends in a diagnostic, never a stack overflow.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{DEEP_CALL_LIMIT, EvalErrorKind};

#[test]
fn recursion_thousands_of_calls_deep_compiles() {
    let ws = compile_ok(
        "fn count(n) = if n <= 0 { 0 } else { 1 + count(n - 1) }\n\
         fn deep(n) {\n  let m = n - 1\n  if m <= 0 { [0] } else { concat([m], deep(m)) }\n}\n\
         fn via_map(n) = if n <= 0 { 0 } else { 1 + sum(map([n], fn(k) => via_map(k - 1))) }\n\
         check count(4000) == 4000\n\
         check len(deep(3000)) == 3000\n\
         check via_map(2000) == 2000\n",
    );
    assert_eq!(ws.check_assertions.len(), 3);
    assert!(
        ws.check_assertions.iter().all(|c| c.passed),
        "{:?}",
        ws.check_assertions
    );
}

#[test]
fn runaway_recursion_is_a_diagnostic_naming_the_function() {
    for (body, name) in [
        (
            "fn forever(n) = forever(n + 1)\nlet x = forever(0)\n",
            "forever",
        ),
        (
            "fn forever(n) = sum(map([n], fn(k) => forever(k)))\nlet x = forever(0)\n",
            "forever",
        ),
        (
            "fn ping(n) = pong(n)\nfn pong(n) = ping(n)\nlet x = ping(0)\n",
            "p",
        ),
    ] {
        let src = format!("{HEAD}{body}");
        let errors = compile_errors(body);
        let d = errors
            .iter()
            .find(|d| d.code == "E0357")
            .unwrap_or_else(|| panic!("{body}: {}", messages(&errors)));
        assert!(
            d.message.contains(&format!("`{name}"))
                && d.message.contains(&DEEP_CALL_LIMIT.to_string()),
            "{d:?}"
        );
        // The span is a call written in the source.
        let text = &src[d.span.start as usize..d.span.end as usize];
        assert!(text.contains('('), "span `{text}`");
    }
}

#[test]
fn an_evaluator_on_an_ordinary_thread_stops_cleanly_too() {
    // `eval_src` evaluates on the test's own thread with the default limits.
    let error = failure("fn forever(n) = forever(n + 1)\nlet x = forever(0)");
    assert!(
        matches!(error.kind, EvalErrorKind::RecursionLimit { .. }),
        "{error:?}"
    );
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0357"));
}
