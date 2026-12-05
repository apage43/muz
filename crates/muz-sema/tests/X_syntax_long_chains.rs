#![allow(non_snake_case)]
//! The analysis passes (semantic hash, fingerprint, dimension check) over a long flat
//! chain: up to the parser's tree-depth limit they finish on an ordinary test thread
//! (2 MiB of stack); past it the file is one E0150 diagnostic, not a stack overflow.

use muz_sema::QueryDb;

fn chain(op: &str, terms: usize) -> String {
    let mut src = String::from("piece p\nform a:1\nlet x = 1");
    for _ in 1..terms {
        src.push_str(op);
        src.push('1');
    }
    src.push_str("\nfn f(y) = y");
    for _ in 1..terms {
        src.push_str(op);
        src.push('y');
    }
    src.push('\n');
    src
}

#[test]
fn X_syntax_a_chain_at_the_limit_is_analysed_on_an_ordinary_thread() {
    for op in [" + ", " * ", " && "] {
        let a = QueryDb::check_source_once("probe.mz", &chain(op, 1_000));
        assert!(
            a.diagnostics.iter().all(|d| d.code != "E0150"),
            "{op}: {:?}",
            a.diagnostics
        );
    }
}

#[test]
fn X_syntax_a_fifty_thousand_term_chain_is_one_parse_diagnostic() {
    let a = QueryDb::check_source_once("probe.mz", &chain(" + ", 50_000));
    let parse_errors: Vec<&str> = a
        .diagnostics
        .iter()
        .map(|d| d.code.as_str())
        .filter(|c| c.starts_with("E01"))
        .collect();
    assert_eq!(parse_errors, ["E0150", "E0150"], "{:?}", a.diagnostics);
}
