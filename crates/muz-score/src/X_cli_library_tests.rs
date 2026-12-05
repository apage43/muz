//! The built-in library: the fallback after every installed copy of `std/` and `packs/`.

use super::{EMBEDDED_DIGEST, EMBEDDED_MODULES, embedded_module};
use crate::compiler::{ImportEnv, resolve_import_with_env};
use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn resolve(rel: &str, proj: &Path, env: &ImportEnv<'_>) -> Result<Option<PathBuf>, String> {
    resolve_import_with_env(rel, proj, proj, env).map(|r| r.map(|r| r.path))
}

#[test]
fn X_cli_every_shipped_library_module_is_embedded_verbatim() {
    let mut shipped = Vec::new();
    for dir in ["std", "packs"] {
        for entry in std::fs::read_dir(repo().join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "mz") {
                let rel = format!("{dir}/{}", path.file_name().unwrap().to_str().unwrap());
                let text = std::fs::read_to_string(&path).unwrap();
                assert_eq!(embedded_module(&rel), Some(text.as_str()), "{rel}");
                shipped.push(rel);
            }
        }
    }
    shipped.sort();
    let embedded: Vec<String> = EMBEDDED_MODULES
        .iter()
        .map(|(r, _)| r.to_string())
        .collect();
    assert_eq!(embedded, shipped);
    assert!(shipped.iter().any(|r| r == "std/mix.mz"));
}

#[test]
fn X_cli_library_import_falls_back_to_the_built_in_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(&proj).unwrap();
    let env = ImportEnv {
        library_cache: Some(&cache),
        ..Default::default()
    };
    for rel in ["std/mix.mz", "std/mix", "packs/plugins.mz"] {
        let found = resolve(rel, &proj, &env).unwrap().expect(rel);
        let full = if rel.ends_with(".mz") {
            rel.to_owned()
        } else {
            format!("{rel}.mz")
        };
        assert_eq!(found, cache.join(EMBEDDED_DIGEST).join(&full));
        assert_eq!(
            std::fs::read_to_string(&found).unwrap(),
            embedded_module(&full).unwrap()
        );
    }
    // A module this binary does not carry is still unresolved.
    assert_eq!(resolve("std/no_such_module.mz", &proj, &env), Ok(None));
}

#[test]
fn X_cli_installed_copies_win_over_the_built_in_one() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let cache = tmp.path().join("cache");
    let xdg = tmp.path().join("xdg");
    let std_dir = tmp.path().join("std_dir");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(xdg.join("std")).unwrap();
    std::fs::create_dir_all(std_dir.join("std")).unwrap();
    std::fs::write(xdg.join("std/mix.mz"), "let installed = 1\n").unwrap();
    let found = resolve(
        "std/mix.mz",
        &proj,
        &ImportEnv {
            xdg_data_root: Some(&xdg),
            library_cache: Some(&cache),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(found, Some(xdg.join("std/mix.mz")));
    std::fs::write(std_dir.join("std/mix.mz"), "let env = 1\n").unwrap();
    let found = resolve(
        "std/mix.mz",
        &proj,
        &ImportEnv {
            mz_std_dir: Some(&std_dir),
            xdg_data_root: Some(&xdg),
            library_cache: Some(&cache),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(found, Some(std_dir.join("std/mix.mz")));
    assert!(
        !cache.exists(),
        "nothing is written when an installed copy is used"
    );
}

#[test]
fn X_cli_a_changed_cached_copy_is_rewritten_and_a_project_copy_is_a_shadow() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let cache = tmp.path().join("cache");
    std::fs::create_dir_all(proj.join("std")).unwrap();
    let env = ImportEnv {
        library_cache: Some(&cache),
        ..Default::default()
    };
    let cached = cache.join(EMBEDDED_DIGEST).join("std/mix.mz");
    std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
    std::fs::write(&cached, "let edited = 1\n").unwrap();
    std::fs::write(proj.join("std/mix.mz"), "let local = 1\n").unwrap();
    let found = resolve_import_with_env("std/mix.mz", &proj, &proj, &env)
        .unwrap()
        .unwrap();
    assert_eq!(found.path, cached);
    assert_eq!(
        std::fs::read_to_string(&cached).unwrap(),
        embedded_module("std/mix.mz").unwrap()
    );
    assert_eq!(found.shadowed_by, Some(proj.join("std/mix.mz")));
}

#[test]
fn X_cli_an_unusable_cache_is_a_reason_not_a_silent_miss() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let why = resolve("std/mix.mz", &proj, &ImportEnv::default()).unwrap_err();
    assert!(why.contains("cache directory"), "{why}");
    // A file where the cache directory should be.
    let blocked = tmp.path().join("blocked");
    std::fs::write(&blocked, "").unwrap();
    let why = resolve(
        "std/mix.mz",
        &proj,
        &ImportEnv {
            library_cache: Some(&blocked),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        why.contains("cannot write embedded library module"),
        "{why}"
    );
}
