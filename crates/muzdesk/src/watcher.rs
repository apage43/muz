//! Debounced `notify::RecommendedWatcher` monitoring open `.mz` sources and
//! `.muzdesk/{notes,requests,answers,changes}` for auto-follow hot-reload or
//! `● rev ready · Switch` badge updates.

use muz_score::{CompiledWorkspace, compile_target};
use notify::event::{AccessKind, AccessMode, EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use rune::Waker;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Return `true` only for filesystem events that represent actual mutations.
///
/// `notify`'s Linux inotify backend enables `IN_OPEN` and `IN_ATTRIB` by default;
/// ignoring read-only opens/closes and metadata-only events breaks the infinite
/// self-triggering reload loop when `compile_target` or `.muzdesk/` scans read files.
fn is_mutation_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Name(_) | ModifyKind::Any)
            | EventKind::Access(AccessKind::Close(AccessMode::Write))
    )
}

fn collect_mz_paths(
    watch_dir: &Path,
    compile_path: &Path,
    tracked_files: &BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    let mut paths = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(watch_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "mz") {
                paths.insert(p.canonicalize().unwrap_or(p));
            }
        }
    }
    if compile_path.is_file() && compile_path.extension().is_some_and(|e| e == "mz") {
        paths.insert(
            compile_path
                .canonicalize()
                .unwrap_or_else(|_| compile_path.to_path_buf()),
        );
    }
    for p in tracked_files {
        if p.is_file() && p.extension().is_some_and(|e| e == "mz") {
            paths.insert(p.canonicalize().unwrap_or_else(|_| p.clone()));
        }
    }
    paths.into_iter().collect()
}

fn fingerprint_mz_sources(
    watch_dir: &Path,
    compile_path: &Path,
    tracked_files: &BTreeSet<PathBuf>,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for path in collect_mz_paths(watch_dir, compile_path, tracked_files) {
        let path_bytes = path.as_os_str().as_encoded_bytes();
        hasher.update((path_bytes.len() as u64).to_le_bytes());
        hasher.update(path_bytes);
        match std::fs::read(&path) {
            Ok(bytes) => {
                hasher.update([1u8]);
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
            }
            Err(_) => {
                hasher.update([0u8]);
            }
        }
    }
    hasher.finalize().into()
}

/// Events pushed from the background file watcher thread to `DeskState::poll`.
#[derive(Debug)]
pub enum WatchEvent {
    Compiled(Box<CompiledWorkspace>),
    CompileError(String),
    CollabChanged,
}

#[derive(Clone)]
pub struct WorkspaceWatcher {
    inner: Arc<WatcherInner>,
}

impl std::fmt::Debug for WorkspaceWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceWatcher").finish_non_exhaustive()
    }
}

struct WatcherInner {
    rx: Mutex<mpsc::Receiver<WatchEvent>>,
    stop: Arc<AtomicBool>,
    _watcher: Mutex<Option<RecommendedWatcher>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for WatcherInner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        *self._watcher.lock().unwrap() = None;
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

impl WorkspaceWatcher {
    /// Start watching `watch_dir` (and compiling `compile_path` on `.mz` modifications)
    /// with a 150ms debounce window.
    pub fn start(
        watch_dir: PathBuf,
        compile_path: PathBuf,
        waker: Option<Waker>,
    ) -> anyhow::Result<Self> {
        Self::start_with_tracked_files(watch_dir, compile_path, Vec::new(), waker)
    }

    /// Start watching `watch_dir` while seeding the `.mz` content-change fingerprint
    /// (and subdirectory watches inside `watch_dir`) with `initial_files`.
    pub fn start_with_tracked_files(
        watch_dir: PathBuf,
        compile_path: PathBuf,
        initial_files: Vec<PathBuf>,
        waker: Option<Waker>,
    ) -> anyhow::Result<Self> {
        let (raw_tx, raw_rx) = mpsc::channel::<notify::Result<Event>>();
        let (out_tx, out_rx) = mpsc::channel::<WatchEvent>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = raw_tx.send(res);
        })?;
        watcher.watch(&watch_dir, RecursiveMode::NonRecursive)?;
        let desk_dir = watch_dir.join(".muzdesk");
        if desk_dir.is_dir() {
            let _ = watcher.watch(&desk_dir, RecursiveMode::Recursive);
        }

        let canonical_watch_dir = watch_dir
            .canonicalize()
            .unwrap_or_else(|_| watch_dir.clone());
        let mut tracked_files: BTreeSet<PathBuf> = BTreeSet::new();
        let mut watched_extra_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for f in initial_files {
            if f.extension().is_some_and(|e| e == "mz") {
                let canon = f.canonicalize().unwrap_or(f);
                if let Some(parent) = canon.parent()
                    && parent != canonical_watch_dir
                    && parent.starts_with(&canonical_watch_dir)
                    && watched_extra_dirs.insert(parent.to_path_buf())
                {
                    let _ = watcher.watch(parent, RecursiveMode::NonRecursive);
                }
                tracked_files.insert(canon);
            }
        }

        // Snapshot initial `.mz` contents synchronously after registering watches so
        // edits arriving right after `start()` always differ from this baseline.
        let mut last_mz_fingerprint =
            fingerprint_mz_sources(&watch_dir, &compile_path, &tracked_files);

        let thread = std::thread::Builder::new()
            .name("mz-desk-watcher".into())
            .spawn(move || {
                let debounce = Duration::from_millis(150);
                let mut pending_mz: Option<Instant> = None;
                let mut pending_collab: Option<Instant> = None;

                while !stop_bg.load(Ordering::Relaxed) {
                    match raw_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(Ok(ev)) => {
                            if !is_mutation_event(&ev.kind) {
                                continue;
                            }
                            for p in &ev.paths {
                                if p.extension().is_some_and(|e| e == "mz") {
                                    pending_mz = Some(Instant::now());
                                } else if p
                                    .components()
                                    .any(|c| c.as_os_str() == ".muzdesk")
                                {
                                    pending_collab = Some(Instant::now());
                                }
                            }
                        }
                        Ok(Err(_)) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }

                    let now = Instant::now();
                    if let Some(t) = pending_mz
                        && now.duration_since(t) >= debounce
                    {
                        pending_mz = None;
                        let current_fp =
                            fingerprint_mz_sources(&watch_dir, &compile_path, &tracked_files);
                        if current_fp == last_mz_fingerprint {
                            continue;
                        }
                        last_mz_fingerprint = current_fp;
                        match compile_target(&compile_path) {
                            Ok(ws) => {
                                let mut added_tracked = false;
                                for f in &ws.loaded_files {
                                    if f.extension().is_some_and(|e| e == "mz") {
                                        let canon =
                                            f.canonicalize().unwrap_or_else(|_| f.clone());
                                        if tracked_files.insert(canon) {
                                            added_tracked = true;
                                        }
                                    }
                                }
                                if added_tracked {
                                    last_mz_fingerprint = fingerprint_mz_sources(
                                        &watch_dir,
                                        &compile_path,
                                        &tracked_files,
                                    );
                                }
                                let _ = out_tx.send(WatchEvent::Compiled(Box::new(ws)));
                            }
                            Err(diags) => {
                                let msg = diags
                                    .first()
                                    .map(|d| d.message.clone())
                                    .unwrap_or_else(|| "recompile failed".into());
                                let _ = out_tx.send(WatchEvent::CompileError(msg));
                            }
                        }
                        if let Some(w) = &waker {
                            w();
                        }
                    }

                    if let Some(t) = pending_collab
                        && now.duration_since(t) >= debounce
                    {
                        pending_collab = None;
                        let _ = out_tx.send(WatchEvent::CollabChanged);
                        if let Some(w) = &waker {
                            w();
                        }
                    }
                }
            })?;

        Ok(Self {
            inner: Arc::new(WatcherInner {
                rx: Mutex::new(out_rx),
                stop,
                _watcher: Mutex::new(Some(watcher)),
                thread: Mutex::new(Some(thread)),
            }),
        })
    }

    pub fn drain(&self) -> Vec<WatchEvent> {
        let mut out = Vec::new();
        if let Ok(rx) = self.inner.rx.lock() {
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, MetadataKind, RemoveKind, RenameMode};

    #[test]
    fn mutation_event_filter_ignores_read_only_and_metadata() {
        assert!(!is_mutation_event(&EventKind::Access(AccessKind::Open(
            AccessMode::Any
        ))));
        assert!(!is_mutation_event(&EventKind::Access(AccessKind::Open(
            AccessMode::Read
        ))));
        assert!(!is_mutation_event(&EventKind::Access(AccessKind::Close(
            AccessMode::Read
        ))));
        assert!(!is_mutation_event(&EventKind::Access(AccessKind::Other)));
        assert!(!is_mutation_event(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Any)
        )));
        assert!(!is_mutation_event(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::AccessTime)
        )));

        assert!(is_mutation_event(&EventKind::Create(CreateKind::File)));
        assert!(is_mutation_event(&EventKind::Remove(RemoveKind::File)));
        assert!(is_mutation_event(&EventKind::Modify(ModifyKind::Data(
            DataChange::Content
        ))));
        assert!(is_mutation_event(&EventKind::Modify(ModifyKind::Name(
            RenameMode::Both
        ))));
        assert!(is_mutation_event(&EventKind::Modify(ModifyKind::Any)));
        assert!(is_mutation_event(&EventKind::Access(AccessKind::Close(
            AccessMode::Write
        ))));
    }

    #[test]
    fn watcher_ignores_read_only_opens_and_triggers_on_actual_writes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let piece_path = tmp.path().join("piece.mz");
        let notes_dir = tmp.path().join(".muzdesk/notes");
        std::fs::create_dir_all(&notes_dir).unwrap();
        let note_path = notes_dir.join("01TESTNOTE.toml");

        let v1 = r#"piece watch_demo
meter 4/4
tempo 120bpm
key C major
form main:2
harmony main = | C | G |
part bass in main : Mono {
  score {
    | c2:w | g2:w |
  }
}
track bass_trk = bass -> synth.studio(cutoff = 900Hz) -> master @ -3.0dB
"#;
        let v2 = v1.replace("tempo 120bpm", "tempo 128bpm");

        std::fs::write(&piece_path, v1).unwrap();
        std::fs::write(
            &note_path,
            "ulid = \"01TESTNOTE\"\nbase_revision = 0\nbody = \"initial\"\nattached_changes = []\n",
        )
        .unwrap();

        let watcher = WorkspaceWatcher::start(
            tmp.path().to_path_buf(),
            piece_path.clone(),
            None,
        )
        .unwrap();

        // Read-only opens (including running compile_target) must NEVER emit events.
        for _ in 0..3 {
            let _ = std::fs::read_to_string(&piece_path).unwrap();
            let _ = std::fs::read_to_string(&note_path).unwrap();
            let _ = compile_target(&piece_path).unwrap();
        }
        std::thread::sleep(Duration::from_millis(350));
        assert!(
            watcher.drain().is_empty(),
            "read-only opens of .mz and .muzdesk/ must not trigger watcher events"
        );

        // No-op rewrite with identical bytes must be suppressed by the .mz content guard.
        std::fs::write(&piece_path, v1).unwrap();
        std::thread::sleep(Duration::from_millis(350));
        assert!(
            watcher.drain().is_empty(),
            "identical-content .mz rewrite must not emit redundant WatchEvent::Compiled"
        );

        // Actual .mz edit must trigger WatchEvent::Compiled once, with no self-triggering loop.
        std::fs::write(&piece_path, &v2).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_compiled = false;
        while Instant::now() < deadline {
            for ev in watcher.drain() {
                if matches!(ev, WatchEvent::Compiled(_)) {
                    got_compiled = true;
                }
            }
            if got_compiled {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(got_compiled, "actual .mz write must emit WatchEvent::Compiled");

        // Waiting past another debounce window must NOT re-trigger after compile_target read the file.
        std::thread::sleep(Duration::from_millis(350));
        assert!(
            watcher.drain().is_empty(),
            "compile_target reading .mz must not self-trigger a second WatchEvent::Compiled"
        );

        // Actual .muzdesk/ write must trigger WatchEvent::CollabChanged, and subsequent reads must not.
        std::fs::write(
            &note_path,
            "ulid = \"01TESTNOTE\"\nbase_revision = 0\nbody = \"updated\"\nattached_changes = []\n",
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_collab = false;
        while Instant::now() < deadline {
            for ev in watcher.drain() {
                if matches!(ev, WatchEvent::CollabChanged) {
                    got_collab = true;
                }
            }
            if got_collab {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(
            got_collab,
            "actual .muzdesk/ write must emit WatchEvent::CollabChanged"
        );

        let _ = std::fs::read_to_string(&note_path).unwrap();
        std::thread::sleep(Duration::from_millis(350));
        assert!(
            watcher.drain().is_empty(),
            "reading .muzdesk/ after CollabChanged must not self-trigger another CollabChanged"
        );
    }
}
