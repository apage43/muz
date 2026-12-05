//! Helpers shared by the `S_parser_*` integration tests.

use std::path::{Path, PathBuf};

fn collect_mz(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_mz(&path, out);
        } else if path.extension().is_some_and(|e| e == "mz") {
            out.push(path);
        }
    }
}

/// Every `.mz` file shipped in `std/`, `packs/` and `examples/`.
pub fn shipped_mz_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for dir in ["std", "packs", "examples"] {
        collect_mz(&root.join(dir), &mut files);
    }
    files.sort();
    files
}
