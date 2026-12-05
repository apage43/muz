//! Repairs to modifier argument checking: a `strum` keyword given under both its name and
//! its alias is a duplicate, and range messages keep bounds short and name their unit.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::EvalErrorKind;
use muz_score::{ArgUnit, readable_number};

#[test]
fn X_perform_a_strum_keyword_and_its_alias_together_are_a_duplicate() {
    // `dir = up, direction = down` used to strum down, and `step = 4ms, time = 5ms` to
    // strum at 4 ms, with the other argument dropped unsaid.
    for (src, name) in [
        ("let m = strum(dir = up, direction = down)", "dir"),
        ("let m = strum(step = 4ms, time = 5ms)", "time"),
        ("let m = strum(up, step = 4ms, time = 5ms)", "time"),
    ] {
        match kind(src) {
            EvalErrorKind::DuplicateArgument { callee, name: got } => {
                assert_eq!((callee.as_str(), got.as_str()), ("strum", name), "{src}");
            }
            other => panic!("{src}: {other:?}"),
        }
    }
    // One of each is still fine, whichever spelling.
    for src in [
        "let m = strum(dir = up, time = 5ms)",
        "let m = strum(direction = up, step = 5ms)",
    ] {
        value(src);
    }
}

#[test]
fn X_perform_tiny_and_huge_bounds_print_short() {
    // The smallest grid is one tick: its bound used to print every binary digit.
    let text = failure("let m = swing(60%, grid = 0)").message;
    assert!(text.contains("at least 1.041667e-6 beats"), "{text}");
    assert_eq!(readable_number(1e308), "1e308");
    assert_eq!(readable_number(-2.5e-9), "-2.5e-9");
    assert_eq!(readable_number(123_456_789.5), "1.234568e8");
    // Cents are spelled out.
    let text = failure("let m = vibrato(5Hz, -3)").message;
    assert!(text.contains("at least 0 cents, found -3 cents"), "{text}");
    assert_eq!(ArgUnit::Cents.show(50.0), "50 cents");
}
