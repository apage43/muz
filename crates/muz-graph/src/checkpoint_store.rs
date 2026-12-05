//! Bounded on-disk store of graph checkpoints for exact section renders.
//!
//! Layout: `<dir>/<graph key>/<timeline frame>.mzck`, both in fixed-width
//! hex. The graph key is derived from the planner's per-node prefix digests,
//! the scheduled events, the sample rate and the store's build salt, so a
//! checkpoint is only ever offered to a graph that would have produced it.
//! The graph sees device configuration and asset *paths*, not the contents
//! of the files behind them: a caller whose kernels read samples, impulse
//! responses or other files must fold their content into the executor's
//! source digests ([`crate::GraphExecutor::with_source_digests`]), or an edit
//! to such a file restores state rendered from the old one.
//! Files are written to a temporary name and renamed into place, carry a
//! checksum, and the least recently used ones are evicted once the store
//! exceeds its byte budget.

use muz_rt::SnapshotError;
use muz_types::NodeId;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use std::{fs, io};

const EXTENSION: &str = "mzck";
/// Temporary files older than this are leftovers of an interrupted write.
const STALE_TEMP: Duration = Duration::from_secs(600);

/// Something about the checkpoint store that did not affect the rendered
/// audio (an exact render falls back to rendering from an earlier frame) but
/// that the caller may want to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointIssue {
    /// File concerned, or the store directory.
    pub path: PathBuf,
    pub kind: CheckpointIssueKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckpointIssueKind {
    /// Reading, writing or listing failed.
    Io(io::ErrorKind),
    /// The file failed its checksum or could not be parsed. It was removed.
    Corrupt,
    /// The file is intact but does not fit this graph. It was removed.
    Mismatch,
    /// A kernel could not snapshot or restore its state, so this graph is
    /// rendered from the beginning and no checkpoint is written for it.
    Snapshot { node: NodeId, error: SnapshotError },
    /// The node's horizon says its state cannot be checkpointed exactly (an
    /// external plugin, for instance), so this graph is rendered from the
    /// beginning and no checkpoint is written for it.
    NotCheckpointable { node: NodeId },
}

/// A directory of checkpoints with a byte budget.
#[derive(Clone, Debug)]
pub struct CheckpointStore {
    dir: PathBuf,
    max_bytes: u64,
    salt: u64,
    /// `None` spaces checkpoints [`Self::DEFAULT_INTERVAL_SECONDS`] apart.
    interval_frames: Option<u64>,
}

impl CheckpointStore {
    /// Default spacing of checkpoints written along a render, in seconds.
    pub const DEFAULT_INTERVAL_SECONDS: u64 = 8;
    /// A budget suited to the user cache directory.
    pub const DEFAULT_MAX_BYTES: u64 = 1 << 30;

    /// Opens (creating it if needed) a store under `dir` holding at most
    /// `max_bytes` of checkpoints. The salt defaults to the identity of the
    /// running executable, so a rebuilt binary whose kernels may lay out
    /// their state differently never reads another build's checkpoints.
    pub fn open(dir: impl Into<PathBuf>, max_bytes: u64) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            max_bytes,
            salt: executable_identity(),
            interval_frames: None,
        })
    }

    /// `$XDG_CACHE_HOME/mz/checkpoints`, or `~/.cache/mz/checkpoints`.
    pub fn default_dir() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|dir| !dir.is_empty())
                    .map(|home| PathBuf::from(home).join(".cache"))
            })?;
        Some(base.join("mz").join("checkpoints"))
    }

    /// Replaces the build salt mixed into every graph key.
    pub fn with_salt(mut self, salt: u64) -> Self {
        self.salt = salt;
        self
    }

    /// Spacing of the checkpoints an exact render writes as it passes,
    /// rounded up to a whole processing block. Zero writes none on the way
    /// (a checkpoint at the range start is still written).
    pub fn with_interval_frames(mut self, frames: u64) -> Self {
        self.interval_frames = Some(frames);
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }
    pub fn salt(&self) -> u64 {
        self.salt
    }
    /// Checkpoint spacing at `sample_rate`, before rounding to a block.
    pub fn interval_frames(&self, sample_rate: u32) -> u64 {
        self.interval_frames
            .unwrap_or(u64::from(sample_rate) * Self::DEFAULT_INTERVAL_SECONDS)
    }

    pub(crate) fn entry_dir(&self, key: u64) -> PathBuf {
        self.dir.join(format!("{key:016x}"))
    }
    pub(crate) fn path(&self, key: u64, frame: u64) -> PathBuf {
        self.entry_dir(key)
            .join(format!("{frame:016x}.{EXTENSION}"))
    }

    /// Frames with a stored checkpoint for `key`, ascending.
    pub(crate) fn frames(&self, key: u64) -> io::Result<Vec<u64>> {
        let entries = match fs::read_dir(self.entry_dir(key)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut frames = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(stem) = name.strip_suffix(&format!(".{EXTENSION}"))
                && stem.len() == 16
                && let Ok(frame) = u64::from_str_radix(stem, 16)
            {
                frames.push(frame);
            }
        }
        frames.sort_unstable();
        Ok(frames)
    }

    /// Reads a checkpoint and marks it recently used.
    pub(crate) fn read(&self, key: u64, frame: u64) -> io::Result<Vec<u8>> {
        let path = self.path(key, frame);
        let bytes = fs::read(&path)?;
        if let Ok(file) = fs::File::options().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        Ok(bytes)
    }

    pub(crate) fn remove(&self, key: u64, frame: u64) {
        let _ = fs::remove_file(self.path(key, frame));
    }

    /// Writes a checkpoint atomically, then evicts least recently used files
    /// until the store fits its budget.
    pub(crate) fn write(&self, key: u64, frame: u64, bytes: &[u8]) -> io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = self.entry_dir(key);
        fs::create_dir_all(&dir)?;
        let temp = dir.join(format!(
            ".{frame:016x}.tmp-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            use io::Write;
            let mut file = fs::File::create(&temp)?;
            // No fsync: a file damaged by a crash fails its checksum and is
            // discarded on the next read.
            file.write_all(bytes)?;
            drop(file);
            fs::rename(&temp, self.path(key, frame))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result?;
        self.evict()
    }

    /// Bytes currently held, temporary files included.
    pub fn total_bytes(&self) -> io::Result<u64> {
        Ok(self.files()?.iter().map(|file| file.2).sum())
    }

    /// `(modified, path, bytes, temporary)` of every file in the store.
    fn files(&self) -> io::Result<Vec<(SystemTime, PathBuf, u64, bool)>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(inner) = fs::read_dir(entry.path()) else {
                continue;
            };
            for file in inner.flatten() {
                let Ok(meta) = file.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let name = file.file_name();
                let temporary = name.to_str().is_some_and(|name| name.contains(".tmp-"));
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                files.push((modified, file.path(), meta.len(), temporary));
            }
        }
        Ok(files)
    }

    fn evict(&self) -> io::Result<()> {
        let mut files = self.files()?;
        let now = SystemTime::now();
        let mut total: u64 = files.iter().map(|file| file.2).sum();
        // Leftovers of interrupted writes go first; a write in progress is young.
        files.retain(|(modified, path, len, temporary)| {
            let stale = *temporary
                && now
                    .duration_since(*modified)
                    .is_ok_and(|age| age > STALE_TEMP);
            if stale && fs::remove_file(path).is_ok() {
                total -= len;
            }
            !*temporary
        });
        if total <= self.max_bytes {
            return Ok(());
        }
        files.sort();
        for (_, path, len, _) in files {
            if total <= self.max_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total -= len;
                if let Some(parent) = path.parent() {
                    // Only succeeds once the directory is empty.
                    let _ = fs::remove_dir(parent);
                }
            }
        }
        Ok(())
    }
}

/// Path, length and modification time of the running executable.
fn executable_identity() -> u64 {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"muz-graph-build");
    hash.update(env!("CARGO_PKG_VERSION").as_bytes());
    if let Ok(exe) = std::env::current_exe() {
        hash.update(exe.to_string_lossy().as_bytes());
        if let Ok(meta) = fs::metadata(&exe) {
            hash.update(meta.len().to_le_bytes());
            if let Ok(since) = meta
                .modified()
                .unwrap_or(SystemTime::UNIX_EPOCH)
                .duration_since(SystemTime::UNIX_EPOCH)
            {
                hash.update(since.as_nanos().to_le_bytes());
            }
        }
    }
    u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap_or_default())
}
