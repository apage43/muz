//! Constant folding inside `map` takes time in proportion to the expression.
use std::cell::Cell;

thread_local! {
    /// Expressions evaluated at compile time, operands included.
    pub(crate) static EVALUATED: Cell<usize> = const { Cell::new(0) };
}

/// How many evaluations one element takes that adds the terms `a`, then the terms `b`.
fn evaluated(a: &str, b: &str, terms: usize) -> usize {
    let sum = [vec![a; terms], vec![b; terms]].concat().join(" + ");
    let src = format!(
        "patch p() : Instrument {{\n  node xs = map(range(1, 2), fn(i) => {sum})\n  out sum(xs)\n}}\n"
    );
    EVALUATED.set(0);
    let a = crate::QueryDb::check_source_once("p.mz", &src);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    EVALUATED.get()
}

#[test]
fn W_patch_folding_grows_with_the_expression() {
    for (a, b) in [
        ("i", "i"),
        ("i", "note.vel"),
        ("note.vel", "i"),
        ("(i + note.vel)", "(2 * i)"),
        ("exp(i)", "tanh(i)"),
    ] {
        let (short, long) = (evaluated(a, b, 20), evaluated(a, b, 80));
        assert!(
            long <= 5 * short,
            "{a}, {b}: {short} for 40 terms, {long} for 160"
        );
    }
}
