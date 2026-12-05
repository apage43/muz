//! The query database reuses a declaration's fingerprint when the declaration's text is
//! unchanged. That holds only if, in a file that parses cleanly, a declaration's syntax
//! tree (spans taken relative to its start) is a function of its text. Checked here over
//! every shipped `.mz` file: each declaration, parsed on its own, fingerprints the same.

#![allow(non_snake_case)]

use muz_sema::item_fingerprint;
use muz_syntax::parse;
use std::path::{Path, PathBuf};

fn shipped_mz_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = ["std", "packs", "examples"]
        .iter()
        .map(|d| root.join(d))
        .collect();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "mz") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn W_query_text_fingerprint_a_declaration_fingerprints_as_its_text_alone() {
    let files = shipped_mz_files();
    assert!(files.len() > 10, "{files:?}");
    let mut checked = 0;
    for path in files {
        let src = std::fs::read_to_string(&path).unwrap();
        let file = path.to_string_lossy();
        let parsed = parse(&file, &src);
        if !parsed.diagnostics.is_empty() {
            continue;
        }
        for item in &parsed.file.items {
            let span = item.span();
            let text = &src[span.start as usize..span.end as usize];
            // The same text at another offset, after other text.
            let moved = format!("// shifted\n\n{text}\n");
            let alone = parse(&file, &moved);
            assert!(alone.diagnostics.is_empty(), "{file}: {text}");
            assert_eq!(alone.file.items.len(), 1, "{file}: {text}");
            assert_eq!(
                item_fingerprint(&alone.file.items[0]),
                item_fingerprint(item),
                "{file}: {text}"
            );
            checked += 1;
        }
    }
    assert!(checked > 100, "{checked}");
}
