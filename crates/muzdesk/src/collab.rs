//! `.muzdesk/{notes,requests,answers,changes}` snapshots and the background scanner that
//! keeps the store open, lock and directory scans off the UI thread.
//!
//! The collaboration store is the single source of truth for the revision and for which
//! change records are still pending: a snapshot never lists applied or superseded records.

use muz_proto::{AnswerRecord, ChangeRecord, NoteRecord, RequestRecord};
use muz_workspace::CollaborationStore;
use rune::Waker;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// Why a snapshot could not read the store-owned part of `.muzdesk/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollabStoreError {
    pub stage: CollabStoreStage,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollabStoreStage {
    Open,
    Revision,
    PendingChanges,
}

/// Revision and pending change records as the store reports them.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreView {
    pub revision: u64,
    /// Neither applied nor superseded, oldest first.
    pub pending_changes: Vec<ChangeRecord>,
}

/// One consistent read of a project's collaboration directory.
#[derive(Clone, Debug, PartialEq)]
pub struct CollabSnapshot {
    /// Value of the scanner's mutation epoch when the read started (`0` for direct loads).
    pub epoch: u64,
    pub store: Result<StoreView, CollabStoreError>,
    /// Newest first.
    pub notes: Vec<NoteRecord>,
    /// Oldest first.
    pub requests: Vec<RequestRecord>,
    pub answers: Vec<AnswerRecord>,
    /// Note, request and answer files that could not be read or parsed (relative to the
    /// project root). Never dropped silently: the desk reports them.
    pub unreadable: Vec<PathBuf>,
}

fn read_store_view(root: &Path) -> Result<StoreView, CollabStoreError> {
    let fail = |stage| {
        move |e: anyhow::Error| CollabStoreError {
            stage,
            detail: e.to_string(),
        }
    };
    let store = CollaborationStore::open(root).map_err(fail(CollabStoreStage::Open))?;
    let revision = store.revision().map_err(fail(CollabStoreStage::Revision))?;
    let pending_changes = store
        .list_pending_changes()
        .map_err(fail(CollabStoreStage::PendingChanges))?;
    Ok(StoreView {
        revision,
        pending_changes,
    })
}

/// Read `.muzdesk/` under `root`. Returns `None` when the project has no collaboration
/// directory yet (nothing is created by reading).
pub fn load_collab_snapshot(root: &Path) -> Option<CollabSnapshot> {
    let desk_dir = root.join(".muzdesk");
    if !desk_dir.is_dir() {
        return None;
    }
    let store = read_store_view(root);
    let mut unreadable = Vec::new();
    let mut notes = load_toml_dir::<NoteRecord>(root, "notes", &mut unreadable);
    notes.sort_by(|a, b| b.ulid.cmp(&a.ulid));
    let mut requests = load_toml_dir::<RequestRecord>(root, "requests", &mut unreadable);
    requests.sort_by(|a, b| a.ulid.cmp(&b.ulid));
    let answers = load_toml_dir::<AnswerRecord>(root, "answers", &mut unreadable);
    Some(CollabSnapshot {
        epoch: 0,
        store,
        notes,
        requests,
        answers,
        unreadable,
    })
}

/// Records of one kind under `.muzdesk/<kind>/`. A missing directory holds no records; a
/// directory or file that cannot be read, or a file that does not parse, is listed in
/// `unreadable` instead of being skipped silently.
fn load_toml_dir<T: serde::de::DeserializeOwned>(
    root: &Path,
    kind: &str,
    unreadable: &mut Vec<PathBuf>,
) -> Vec<T> {
    let rel_dir = Path::new(".muzdesk").join(kind);
    let read = match std::fs::read_dir(root.join(&rel_dir)) {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            unreadable.push(rel_dir);
            return Vec::new();
        }
    };
    let mut entries: Vec<PathBuf> = Vec::new();
    for entry in read {
        match entry {
            Ok(entry) if entry.path().extension().is_some_and(|e| e == "toml") => {
                entries.push(entry.path());
            }
            Ok(_) => {}
            Err(_) => unreadable.push(rel_dir.clone()),
        }
    }
    entries.sort();
    let mut records = Vec::with_capacity(entries.len());
    for path in entries {
        match std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| toml::from_str::<T>(&raw).ok())
        {
            Some(record) => records.push(record),
            None => unreadable.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf()),
        }
    }
    records
}

/// Background `.muzdesk/` scanner: reads a [`CollabSnapshot`] every `interval` and whenever
/// [`CollabScanner::request`] is called, and hands over only snapshots that differ from the
/// previous one.
#[derive(Clone)]
pub struct CollabScanner {
    inner: Arc<ScannerInner>,
}

impl std::fmt::Debug for CollabScanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollabScanner").finish_non_exhaustive()
    }
}

struct ScannerInner {
    rx: Mutex<mpsc::Receiver<CollabSnapshot>>,
    kick: Mutex<mpsc::Sender<()>>,
    stop: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ScannerInner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(kick) = self.kick.lock() {
            let _ = kick.send(());
        }
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

impl CollabScanner {
    pub fn start(root: PathBuf, interval: Duration, waker: Option<Waker>) -> std::io::Result<Self> {
        let (out_tx, out_rx) = mpsc::channel::<CollabSnapshot>();
        let (kick_tx, kick_rx) = mpsc::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        let epoch = Arc::new(AtomicU64::new(0));
        let (stop_bg, epoch_bg) = (stop.clone(), epoch.clone());
        let thread = std::thread::Builder::new()
            .name("mz-desk-collab".into())
            .spawn(move || {
                let mut last: Option<CollabSnapshot> = None;
                let mut rescan_now = false;
                loop {
                    if !rescan_now {
                        match kick_rx.recv_timeout(interval) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    rescan_now = false;
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    // Collapse a burst of requests into one scan.
                    while kick_rx.try_recv().is_ok() {}
                    let started_at = epoch_bg.load(Ordering::Acquire);
                    let Some(mut snap) = load_collab_snapshot(&root) else {
                        continue;
                    };
                    snap.epoch = started_at;
                    // A scan that raced a local store mutation is stale: read again at once.
                    if epoch_bg.load(Ordering::Acquire) != started_at {
                        rescan_now = true;
                        continue;
                    }
                    if last.as_ref() == Some(&snap) {
                        continue;
                    }
                    last = Some(snap.clone());
                    if out_tx.send(snap).is_err() {
                        break;
                    }
                    if let Some(w) = &waker {
                        w();
                    }
                }
            })?;
        Ok(Self {
            inner: Arc::new(ScannerInner {
                rx: Mutex::new(out_rx),
                kick: Mutex::new(kick_tx),
                stop,
                epoch,
                thread: Mutex::new(Some(thread)),
            }),
        })
    }

    /// Scan now instead of waiting for the next interval.
    pub fn request(&self) {
        if let Ok(kick) = self.inner.kick.lock() {
            let _ = kick.send(());
        }
    }

    /// Record that this process just changed the store, so snapshots read before now are
    /// stale and must not overwrite what the caller already holds in memory.
    pub fn note_local_mutation(&self) {
        self.inner.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Newest snapshot that was read entirely after the last local mutation, if any arrived.
    /// Dropping a stale snapshot asks for a fresh scan at once, so what it would have shown
    /// is not left waiting for the next interval.
    pub fn take_latest(&self) -> Option<CollabSnapshot> {
        let current = self.inner.epoch.load(Ordering::Acquire);
        let mut latest = None;
        let mut dropped_stale = false;
        if let Ok(rx) = self.inner.rx.lock() {
            while let Ok(snap) = rx.try_recv() {
                if snap.epoch == current {
                    latest = Some(snap);
                } else {
                    dropped_stale = true;
                }
            }
        }
        if dropped_stale && latest.is_none() {
            self.request();
        }
        latest
    }
}
