use std::path::PathBuf;

pub fn xdg_pack_vault_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .map(|base| base.join("mz/packs"))
}

use sha2::{Digest, Sha256};
use std::os::unix::ffi::OsStrExt;
use std::{fs, io, path::Path};

fn xdg(variable: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(fallback)))
        .map(|p| p.join("mz"))
}
pub fn xdg_config_dir() -> Option<PathBuf> {
    xdg("XDG_CONFIG_HOME", ".config")
}
pub fn xdg_cache_dir() -> Option<PathBuf> {
    xdg("XDG_CACHE_HOME", ".cache")
}
pub fn xdg_runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("mz"))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("mz-{}", unsafe { libc::geteuid() })))
}
pub fn daemon_socket_path(runtime_dir: Option<&Path>) -> PathBuf {
    runtime_dir
        .map(PathBuf::from)
        .unwrap_or_else(xdg_runtime_dir)
        .join("daemon.sock")
}

#[cfg(test)]
thread_local! {
    pub(crate) static SOURCE_READS:std::cell::Cell<usize> =const {std::cell::Cell::new(0)};
}

fn read_source(path: &Path) -> io::Result<Vec<u8>> {
    #[cfg(test)]
    SOURCE_READS.set(SOURCE_READS.get() + 1);
    fs::read(path)
}

/// Every `.mz` file under `root`, relative path and contents, sorted by path. Hidden
/// directories (`.muzdesk`, `.git`, ...) are skipped; every other directory is part of the
/// project, so a `.mz` file anywhere else (output folders included) is digested and can anchor
/// a change. A `.mz` symlink to a regular file is read through; symlinked directories are not
/// followed.
pub(crate) fn tree(root: &Path) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    fn visit(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                if !entry.file_name().as_bytes().starts_with(b".") {
                    visit(&path, files)?;
                }
            } else if path.extension().is_some_and(|ext| ext == "mz") {
                // A symlinked source counts as the file it names (the store writes through it).
                // Errors name the file: a dangling link must not fail the store anonymously.
                let named = |kind: io::ErrorKind, what: &dyn std::fmt::Display| {
                    io::Error::new(kind, format!("{}: {what}", path.display()))
                };
                let regular = kind.is_file()
                    || (kind.is_symlink()
                        && fs::metadata(&path)
                            .map_err(|e| named(e.kind(), &e))?
                            .is_file());
                if !regular {
                    return Err(named(io::ErrorKind::InvalidInput, &"not a regular file"));
                }
                files.push(path);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    visit(root, &mut files)?;
    files.sort();
    files
        .into_iter()
        .map(|p| Ok((p.strip_prefix(root).unwrap().to_owned(), read_source(&p)?)))
        .collect()
}
/// The files `rels` (relative to `root`) and their contents, in the order given.
pub(crate) fn read_files(root: &Path, rels: &[PathBuf]) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    rels.iter()
        .map(|rel| Ok((rel.clone(), read_source(&root.join(rel))?)))
        .collect()
}
pub(crate) fn digest(tree: &[(PathBuf, Vec<u8>)]) -> String {
    let mut hash = Sha256::new();
    for (path, data) in tree {
        for bytes in [path.as_os_str().as_bytes(), data] {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
    }
    format!("{:x}", hash.finalize())
}
/// The digest of every `.mz` file under `project_root`: the fence `rebase_changes` takes. A
/// change record's own base digest covers only its target's files (`CollaborationStore::
/// base_digest`).
pub fn compute_mz_tree_digest(project_root: &Path) -> io::Result<String> {
    Ok(digest(&tree(project_root)?))
}
