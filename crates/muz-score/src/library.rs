//! The library modules built into the compiler (`std/*.mz` and `packs/*.mz`, embedded by
//! `build.rs`).
//!
//! They are the last place a `use "std/..."` or `use "packs/..."` import looks, after
//! `$MZ_STD_DIR`, the executable's ancestors and `$XDG_DATA_HOME/mz`, so an installed `mz`
//! with no source tree still compiles pieces that use them. Everything downstream (the
//! loaded-file list, diagnostics, the desk's file watcher, lens edits) works on file paths,
//! so an embedded module is written once to `<cache>/mz/library/<digest>/<rel>` and resolved
//! there. The directory is named after a digest of every embedded text, and a file whose
//! contents differ from the embedded text is rewritten, so what is loaded is always exactly
//! what this binary carries.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

include!(concat!(env!("OUT_DIR"), "/embedded_library.rs"));

/// The embedded text of library module `rel` (`std/mix.mz`), if this binary carries one.
pub(crate) fn embedded_module(rel: &str) -> Option<&'static str> {
    EMBEDDED_MODULES
        .iter()
        .find(|(name, _)| *name == rel)
        .map(|(_, text)| *text)
}

/// `$XDG_CACHE_HOME/mz/library`, else `~/.cache/mz/library`.
pub(crate) fn default_cache_root() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })
        .map(|d| d.join("mz").join("library"))
}

/// Writes embedded module `rel` under `cache_root` (unless an identical copy is already there)
/// and returns its path. `Ok(None)` when this binary carries no module `rel`.
pub(crate) fn materialize(cache_root: Option<&Path>, rel: &str) -> Result<Option<PathBuf>, String> {
    let Some(text) = embedded_module(rel) else {
        return Ok(None);
    };
    let Some(cache_root) = cache_root else {
        return Err(
            "embedded library needs a cache directory; set `XDG_CACHE_HOME` or `HOME`".to_owned(),
        );
    };
    let path = cache_root.join(EMBEDDED_DIGEST).join(rel);
    write_if_different(&path, text).map_err(|e| {
        format!(
            "cannot write embedded library module to {}: {e}",
            path.display()
        )
    })?;
    Ok(Some(path))
}

fn write_if_different(path: &Path, text: &str) -> io::Result<()> {
    if fs::read(path).is_ok_and(|have| have == text.as_bytes()) {
        return Ok(());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    // Written beside the target and renamed over it, so a concurrent compile reads either
    // nothing or the whole module.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp = dir.join(format!(
        ".{}.{}.{nanos}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("module"),
        std::process::id()
    ));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "X_cli_library_tests.rs"]
mod X_cli_library_tests;
