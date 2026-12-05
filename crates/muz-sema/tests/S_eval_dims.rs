//! Static dimension checks around `min`, `max`, `clamp` and `abs`: they keep
//! the dimension of their arguments, and a value of unknown dimension stays
//! unknown through a product.
#![allow(non_snake_case)]

use muz_sema::QueryDb;

fn codes(src: &str) -> Vec<String> {
    QueryDb::check_source_once("dims.mz", src)
        .diagnostics
        .iter()
        .map(|d| format!("{} {}", d.code, d.message))
        .collect()
}

#[test]
fn min_of_two_durations_is_a_duration() {
    // The helper from the friction report: sizing a rest from score positions.
    let helper = "let long = min(0.5beats, 0.6beats) * 0.9\nlet gap = 2beats - long\n";
    assert!(codes(helper).is_empty(), "{:?}", codes(helper));
    for ok in [
        "let a = max(1beats, 2beats) + 1beats\n",
        "let a = clamp(3beats, 1beats, 2beats) - 0.5beats\n",
        "let a = abs(-3dB) + 1dB\n",
        "let a = max(0beats, 4) + 1beats\n",
    ] {
        assert!(codes(ok).is_empty(), "{ok}: {:?}", codes(ok));
    }
}

#[test]
fn a_real_dimension_mismatch_is_still_reported() {
    for bad in [
        "let a = min(1beats, 2beats) + 3Hz\n",
        "let a = 2beats - max(1, 2)\n",
        "let a = 2beats - 3Hz\n",
    ] {
        let found = codes(bad);
        assert!(
            found.iter().any(|c| c.starts_with("E0201")),
            "{bad}: {found:?}"
        );
    }
}

#[test]
fn an_unknown_dimension_stays_unknown_through_a_product() {
    // `span(p)` has no static dimension; scaling it must not make it a bare number.
    let src = "fn tail(p) {\n  let scaled = span(p) * 0.5\n  2beats - scaled\n}\n";
    assert!(codes(src).is_empty(), "{:?}", codes(src));
}
