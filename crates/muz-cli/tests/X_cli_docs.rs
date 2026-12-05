//! `mz docs` carries the standard library and pack references the help promises.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::Project;

fn shipped(rel: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(rel),
    )
    .unwrap()
}

#[test]
fn X_cli_docs_std_and_packs_print_the_library_references() {
    let p = Project::new();
    for (topic, rel) in [
        ("std", "std/README.md"),
        ("stdlib", "std/README.md"),
        ("packs", "packs/README.md"),
    ] {
        let run = p.mz(&["docs", topic]);
        assert!(run.ok, "{topic}: {}", run.all());
        assert_eq!(run.stdout.trim_end(), shipped(rel).trim_end(), "{topic}");
    }
    let index = p.mz(&["docs"]);
    assert!(index.stdout.contains(", std, packs"), "{}", index.stdout);
    let unknown = p.mz(&["docs", "nonsense"]);
    assert!(!unknown.ok);
    assert!(unknown.stderr.contains("std, packs"), "{}", unknown.all());
}
