#![allow(non_snake_case)]
//! Every shipped `.mz` file in `std/`, `packs/` and `examples/` parses with zero
//! diagnostics and round-trips losslessly through the CST.

mod S_parser_common;

use S_parser_common::shipped_mz_files;

#[test]
fn every_shipped_mz_file_parses_cleanly_and_losslessly() {
    let files = shipped_mz_files();
    assert!(
        files.len() >= 20,
        "expected the shipped corpus, found {files:?}"
    );
    let mut failures = Vec::new();
    for path in &files {
        let src = std::fs::read_to_string(path).unwrap();
        let name = path.to_string_lossy().to_string();
        let parsed = muz_syntax::parse(&name, &src);
        assert_eq!(parsed.cst.text(), src, "CST not lossless for {name}");
        for d in &parsed.diagnostics {
            failures.push(format!("{name}: {} at {:?}: {}", d.code, d.span, d.message));
        }
    }
    assert!(
        failures.is_empty(),
        "shipped files have parse diagnostics:\n{}",
        failures.join("\n")
    );
}
