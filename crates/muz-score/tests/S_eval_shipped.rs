//! Every shipped `.mz` file compiles under the strict evaluator: each example
//! (single files, directories and their part files), and every `std/` and
//! `packs/` module when imported.
#![allow(non_snake_case)]

use muz_score::compile_target;
use muz_types::Diagnostic;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn mz_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "mz"))
        .collect();
    files.sort();
    files
}

/// `file:line: code message` for each diagnostic, so a failure names its source line.
fn describe(diagnostics: &[Diagnostic]) -> String {
    diagnostics
        .iter()
        .map(|d| {
            let line = std::fs::read_to_string(&d.file)
                .map(|src| {
                    let end = (d.span.start as usize).min(src.len());
                    src.as_bytes()[..end].iter().filter(|&&b| b == b'\n').count() + 1
                })
                .unwrap_or(0);
            format!("\n  {}:{line}: {} {}", d.file, d.code, d.message)
        })
        .collect()
}

#[test]
fn every_example_compiles() {
    let examples = repo_root().join("examples");
    let mut targets = mz_files(&examples);
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&examples)
        .expect("examples directory")
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        // The whole piece, then each part file on its own beside the shared spine.
        targets.extend(mz_files(&dir).into_iter().filter(|p| !p.ends_with("spine.mz")));
        targets.push(dir);
    }
    assert!(targets.len() >= 4, "expected the shipped examples, found {targets:?}");

    let failures: Vec<String> = targets
        .iter()
        .filter_map(|target| {
            let errors = compile_target(target).err()?;
            Some(format!("{}:{}", target.display(), describe(&errors)))
        })
        .collect();
    assert!(failures.is_empty(), "examples that do not compile:\n{}", failures.join("\n"));
}

#[test]
fn every_std_and_packs_module_imports() {
    let root = repo_root();
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut failures = Vec::new();
    let mut count = 0;
    for library in ["std", "packs"] {
        for module in mz_files(&root.join(library)) {
            count += 1;
            let name = module.file_name().and_then(|n| n.to_str()).expect("module name");
            let piece = tmp.path().join(format!("import_{library}_{name}"));
            std::fs::write(
                &piece,
                format!(
                    "piece import_probe\nuse \"{library}/{name}\" as lib\ntempo 120bpm\nmeter 4/4\nform a:1\n\
                     part p in a {{\n  score {{ | c4:w | }}\n}}\ntrack t = p -> synth.studio() -> master\n"
                ),
            )
            .expect("write probe piece");
            match compile_target(&piece) {
                Ok(ws) => assert!(
                    ws.loaded_files.iter().any(|f| f.ends_with(format!("{library}/{name}"))),
                    "{library}/{name} was not loaded"
                ),
                Err(errors) => failures.push(format!("{library}/{name}:{}", describe(&errors))),
            }
        }
    }
    assert!(count >= 20, "expected the shipped std and packs modules, found {count}");
    assert!(failures.is_empty(), "modules that do not import:\n{}", failures.join("\n"));
}
