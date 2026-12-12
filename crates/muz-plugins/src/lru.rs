//! Bounded content-addressed disk LRU shared by the stem and vocal caches.
//!
//! Each entry is `<sha256>.<ext>` plus `<sha256>.meta.json`. Mutations hold an
//! advisory lock on the directory, and only files following those names are ever
//! removed.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const META_SUFFIX: &str = ".meta.json";
const TEMP_PREFIX: &str = ".mz-tmp-";
const LOCK_NAME: &str = ".mz-lock";
const META_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Meta {
    version: u32,
    /// Size of the data file.
    bytes: u64,
    /// Monotonic nanosecond stamp of the latest read or write.
    last_access_ns: u64,
    sha256: String,
    /// Cache-specific description of the entry.
    tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<serde_json::Value>,
}

pub(crate) struct Entry {
    pub(crate) data: Vec<u8>,
    pub(crate) tag: String,
    pub(crate) details: Option<serde_json::Value>,
    pub(crate) path: PathBuf,
}

/// `$XDG_CACHE_HOME/mz/<leaf>`, falling back to `$HOME/.cache/mz/<leaf>`.
pub(crate) fn default_cache_dir(leaf: &str) -> Option<PathBuf> {
    cache_dir_from(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        leaf,
    )
}

fn cache_dir_from(xdg: Option<&OsStr>, home: Option<&OsStr>, leaf: &str) -> Option<PathBuf> {
    // The XDG specification ignores relative values.
    let absolute = |value: Option<&OsStr>| value.map(PathBuf::from).filter(|p| p.is_absolute());
    absolute(xdg)
        .or_else(|| absolute(home).map(|h| h.join(".cache")))
        .map(|base| base.join("mz").join(leaf))
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Length-prefixed hash of the key fields, so no two field lists collide.
pub(crate) fn key_digest(fields: &[&[u8]]) -> String {
    let mut material = Vec::new();
    for field in fields {
        material.extend_from_slice(&(field.len() as u64).to_le_bytes());
        material.extend_from_slice(field);
    }
    hex_digest(&material)
}

fn is_key(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn next_stamp() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    LAST.fetch_max(now, Ordering::Relaxed);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// Released when the file handle closes.
struct DirLock(#[allow(dead_code)] File);

#[derive(Debug)]
pub(crate) struct DiskLru {
    root: PathBuf,
    max_bytes: u64,
    extension: &'static str,
    read_only: bool,
}

impl DiskLru {
    /// Opens (creating if needed) a cache and trims it to its budget.
    pub(crate) fn open(root: PathBuf, max_bytes: u64, extension: &'static str) -> io::Result<Self> {
        let mut cache = Self {
            root,
            max_bytes,
            extension,
            read_only: false,
        };
        let init = || -> io::Result<()> {
            fs::create_dir_all(&cache.root)?;
            let _lock = cache.lock()?;
            cache.evict_locked()?;
            Ok(())
        };
        if let Err(err) = init() {
            if !matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) {
                return Err(err);
            }
            // Even the lock may be unwritable. Readers verify the size and
            // SHA-256 of atomically published data before serving a hit.
            cache.read_only = true;
        }
        Ok(cache)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    fn lock(&self) -> io::Result<DirLock> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join(LOCK_NAME))?;
        loop {
            // SAFETY: `file` owns a valid descriptor.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(DirLock(file));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn data_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}.{}", self.extension))
    }

    fn meta_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}{META_SUFFIX}"))
    }

    fn read_meta(&self, key: &str) -> Option<Meta> {
        let meta: Meta = serde_json::from_slice(&fs::read(self.meta_path(key)).ok()?).ok()?;
        (meta.version == META_VERSION).then_some(meta)
    }

    fn write_atomic(&self, target: &Path, bytes: &[u8]) -> io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let temp = self.root.join(format!(
            "{TEMP_PREFIX}{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = fs::write(&temp, bytes).and_then(|()| fs::rename(&temp, target));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn remove_locked(&self, key: &str) -> io::Result<()> {
        for path in [self.meta_path(key), self.data_path(key)] {
            match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Returns a verified entry and marks it most recently used. Damaged
    /// entries are removed and reported as misses.
    pub(crate) fn get(&self, key: &str) -> io::Result<Option<Entry>> {
        let _lock = (!self.read_only).then(|| self.lock()).transpose()?;
        let Some(mut meta) = self.read_meta(key) else {
            return Ok(None);
        };
        let path = self.data_path(key);
        let data = match fs::read(&path) {
            Ok(data) if data.len() as u64 == meta.bytes && hex_digest(&data) == meta.sha256 => data,
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {
                if !self.read_only {
                    let _ = self.remove_locked(key);
                }
                return Ok(None);
            }
        };
        meta.last_access_ns = next_stamp();
        let tag = meta.tag.clone();
        // A read-only cache still serves hits.
        if !self.read_only {
            let _ = self.write_atomic(&self.meta_path(key), &serde_json::to_vec(&meta)?);
        }
        Ok(Some(Entry {
            data,
            tag,
            path,
            details: meta.details,
        }))
    }

    /// Stores or replaces an entry, then evicts the least recently used ones
    /// until the budget holds. Returns `None` for an entry larger than the whole
    /// budget, after dropping any older version of it.
    pub(crate) fn put(&self, key: &str, data: &[u8], tag: &str) -> io::Result<Option<PathBuf>> {
        self.put_with_details(key, data, tag, None)
    }

    pub(crate) fn put_with_details(
        &self,
        key: &str,
        data: &[u8],
        tag: &str,
        details: Option<serde_json::Value>,
    ) -> io::Result<Option<PathBuf>> {
        if self.read_only {
            return Ok(None);
        }
        debug_assert!(is_key(key));
        let meta = serde_json::to_vec(&Meta {
            details,
            version: META_VERSION,
            bytes: data.len() as u64,
            last_access_ns: next_stamp(),
            sha256: hex_digest(data),
            tag: tag.to_owned(),
        })?;
        let _lock = self.lock()?;
        self.remove_locked(key)?;
        if (data.len() as u64).saturating_add(meta.len() as u64) > self.max_bytes {
            return Ok(None);
        }
        let path = self.data_path(key);
        self.write_atomic(&path, data)?;
        self.write_atomic(&self.meta_path(key), &meta)?;
        self.evict_locked()?;
        Ok(path.exists().then_some(path))
    }

    pub(crate) fn remove(&self, key: &str) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        let _lock = self.lock()?;
        self.remove_locked(key)
    }

    /// Bytes held by data and metadata files.
    pub(crate) fn total_bytes(&self) -> io::Result<u64> {
        let _lock = (!self.read_only).then(|| self.lock()).transpose()?;
        self.evict_locked()
    }

    /// Removes debris and the oldest entries; returns the remaining size.
    fn evict_locked(&self) -> io::Result<u64> {
        let data_suffix = format!(".{}", self.extension);
        // key -> (has data, has metadata)
        let mut files: BTreeMap<String, (bool, bool)> = BTreeMap::new();
        for entry in fs::read_dir(&self.root)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(TEMP_PREFIX) {
                // Writers hold the lock, so any temporary here was abandoned.
                if !self.read_only {
                    let _ = fs::remove_file(self.root.join(name));
                }
            } else if let Some(key) = name.strip_suffix(META_SUFFIX).filter(|k| is_key(k)) {
                files.entry(key.to_owned()).or_default().1 = true;
            } else if let Some(key) = name.strip_suffix(&data_suffix).filter(|k| is_key(k)) {
                files.entry(key.to_owned()).or_default().0 = true;
            }
        }
        let mut entries = Vec::new();
        let mut total = 0_u64;
        for (key, (has_data, has_meta)) in files {
            match self.read_meta(&key).filter(|_| has_data && has_meta) {
                Some(meta) => {
                    let size = fs::metadata(self.data_path(&key))?.len()
                        + fs::metadata(self.meta_path(&key))?.len();
                    total = total.saturating_add(size);
                    entries.push((meta.last_access_ns, key, size));
                }
                None if self.read_only => (),
                None => self.remove_locked(&key)?,
            }
        }
        if self.read_only {
            return Ok(total);
        }
        entries.sort();
        for (_, key, size) in entries {
            if total <= self.max_bytes {
                break;
            }
            self.remove_locked(&key)?;
            total -= size;
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_cache_serves_verified_entries_without_mutation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskLru::open(dir.path().into(), 4096, "bin").unwrap();
        let key = key_digest(&[b"test"]);
        let path = cache.put(&key, b"sound", "test").unwrap().unwrap();
        let lock = dir.path().join(LOCK_NAME);
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let mut reader = DiskLru::open(dir.path().into(), 4096, "bin").unwrap();
        // Root can still open a read-only file for writing.
        if OpenOptions::new().write(true).open(lock).is_ok() {
            reader.read_only = true;
        }
        assert!(reader.read_only);
        assert!(reader.total_bytes().unwrap() > 0);
        let meta = fs::read(cache.meta_path(&key)).unwrap();
        assert_eq!(reader.get(&key).unwrap().unwrap().data, b"sound");
        assert!(reader.put(&key, b"other", "test").unwrap().is_none());
        assert_eq!(fs::read(cache.meta_path(&key)).unwrap(), meta);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&path, b"noise").unwrap();
        assert!(reader.get(&key).unwrap().is_none());
        assert!(path.exists());
    }

    #[test]
    fn xdg_cache_resolution() {
        let os = OsStr::new;
        assert_eq!(
            cache_dir_from(Some(os("/x")), Some(os("/h")), "stems"),
            Some("/x/mz/stems".into())
        );
        assert_eq!(
            cache_dir_from(Some(os("relative")), Some(os("/h")), "vocals"),
            Some("/h/.cache/mz/vocals".into())
        );
        assert_eq!(cache_dir_from(None, None, "stems"), None);
    }

    #[test]
    fn eviction_spares_unmanaged_files_and_drops_damage() {
        let dir = tempfile::tempdir().unwrap();
        let foreign = dir.path().join("keep.bin");
        fs::write(&foreign, vec![0; 4096]).unwrap();
        let orphan = dir.path().join(format!("{}.bin", key_digest(&[b"orphan"])));
        fs::write(&orphan, b"x").unwrap();
        let cache = DiskLru::open(dir.path().into(), 2000, "bin").unwrap();
        assert!(foreign.exists() && !orphan.exists());

        let key = key_digest(&[b"a"]);
        let path = cache.put(&key, b"payload", "t").unwrap().unwrap();
        assert_eq!(cache.get(&key).unwrap().unwrap().data, b"payload");
        fs::write(&path, b"damaged").unwrap();
        assert!(cache.get(&key).unwrap().is_none());
        assert!(!path.exists() && foreign.exists());
    }

    #[test]
    fn key_fields_do_not_run_together() {
        assert_ne!(key_digest(&[b"ab", b"c"]), key_digest(&[b"a", b"bc"]));
    }
}
