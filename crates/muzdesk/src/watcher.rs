//! Debounced `notify::RecommendedWatcher` monitoring open `.mz` sources and
//! `.muzdesk/{notes,requests,answers,changes}` for auto-follow hot-reload or
//! `● rev ready · Switch` badge updates.

#[cfg(test)]
use crate::daemon_link::new_compile_session;
use crate::daemon_link::{SharedCompileSession, compile_with};
use crate::state::PreparedSource;
#[cfg(test)]
use muz_score::compile_target;
use notify::event::{AccessKind, AccessMode, EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use rune::Waker;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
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
        if p.is_file() {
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
    /// The source changed and recompiled; prepared for display on the watcher thread.
    Compiled(Box<PreparedSource>),
    CompileError(Vec<muz_types::Diagnostic>),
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

/// A point in the watcher's event stream: released once the watcher has observed the
/// creation of the file `name` in the watched directory, and every event before it.
struct Barrier {
    name: std::ffi::OsString,
    reply: mpsc::Sender<()>,
}

/// The watcher thread's state: what changed and has not been handled yet.
struct WatchLoop {
    watch_dir: PathBuf,
    compile_path: PathBuf,
    tracked_files: BTreeSet<PathBuf>,
    watched_dirs: BTreeSet<PathBuf>,
    watcher: RecommendedWatcher,
    last_mz_fingerprint: [u8; 32],
    pending_mz: Option<Instant>,
    pending_collab: Option<Instant>,
    out_tx: mpsc::Sender<WatchEvent>,
    waker: Option<Waker>,
    /// Recompiles reuse what an edit did not touch (DESIGN 29). Shared with the desk worker
    /// of the same piece.
    session: SharedCompileSession,
}

impl WatchLoop {
    const DEBOUNCE: Duration = Duration::from_millis(150);

    fn observe(&mut self, ev: &Event) {
        if !is_mutation_event(&ev.kind) {
            return;
        }
        for p in &ev.paths {
            if p.extension().is_some_and(|e| e == "mz") || self.tracked_files.contains(p) {
                self.pending_mz = Some(Instant::now());
            } else if p.components().any(|c| c.as_os_str() == ".muzdesk") {
                self.pending_collab = Some(Instant::now());
            }
        }
    }

    /// Handle changes whose debounce window has passed (all of them when `force`).
    fn run_due(&mut self, now: Instant, force: bool) {
        let due = |t: Option<Instant>| {
            t.is_some_and(|t| force || now.duration_since(t) >= Self::DEBOUNCE)
        };
        if due(self.pending_mz) {
            self.pending_mz = None;
            self.recompile();
        }
        if due(self.pending_collab) {
            self.pending_collab = None;
            let _ = self.out_tx.send(WatchEvent::CollabChanged);
            self.wake();
        }
    }

    fn wake(&self) {
        if let Some(w) = &self.waker {
            w();
        }
    }

    fn update_tracked_files(&mut self, files: impl IntoIterator<Item = PathBuf>) {
        let mut tracked = BTreeSet::new();
        for file in files {
            let canonical = file.canonicalize().unwrap_or_else(|_| file.clone());
            if !file.starts_with(&self.watch_dir)
                && file
                    .components()
                    .chain(canonical.components())
                    .any(|component| {
                        matches!(component.as_os_str().to_str(), Some("std" | "packs"))
                    })
            {
                continue;
            }
            tracked.insert(file);
            tracked.insert(canonical);
        }
        let dirs: BTreeSet<_> = tracked
            .iter()
            .filter_map(|file| file.parent())
            .map(|parent| {
                parent
                    .canonicalize()
                    .unwrap_or_else(|_| parent.to_path_buf())
            })
            .filter(|parent| *parent != self.watch_dir)
            .collect();
        for removed in self.watched_dirs.difference(&dirs) {
            let _ = self.watcher.unwatch(removed);
        }
        let mut watched = BTreeSet::new();
        for dir in dirs {
            if self.watched_dirs.contains(&dir)
                || self
                    .watcher
                    .watch(&dir, RecursiveMode::NonRecursive)
                    .is_ok()
            {
                watched.insert(dir);
            }
        }
        self.tracked_files = tracked;
        self.watched_dirs = watched;
    }

    fn recompile(&mut self) {
        let current_fp =
            fingerprint_mz_sources(&self.watch_dir, &self.compile_path, &self.tracked_files);
        if current_fp == self.last_mz_fingerprint {
            return;
        }
        self.last_mz_fingerprint = current_fp;
        self.compile();
    }

    fn compile(&mut self) {
        match compile_with(&self.session, &self.compile_path) {
            Ok(ws) => {
                self.update_tracked_files(ws.source.loaded_files.iter().cloned());
                self.last_mz_fingerprint = fingerprint_mz_sources(
                    &self.watch_dir,
                    &self.compile_path,
                    &self.tracked_files,
                );
                // An edit during compilation must still be picked up even when it
                // changed an import whose directory was registered just now.
                if self.sources_changed(&ws.source.files) {
                    self.pending_mz = Some(Instant::now());
                    self.last_mz_fingerprint = [0; 32];
                }
                let _ = self
                    .out_tx
                    .send(WatchEvent::Compiled(Box::new(PreparedSource::prepare(ws))));
            }
            Err(diags) => {
                let _ = self.out_tx.send(WatchEvent::CompileError(diags));
            }
        }
        self.wake();
    }

    fn sources_changed(&self, sources: &muz_score::SourceFiles) -> bool {
        sources
            .iter()
            .filter(|(path, _)| self.tracked_files.contains(*path))
            .any(|(path, expected)| {
                std::fs::read(path).ok().as_deref() != Some(expected.as_bytes())
            })
            || (self.compile_path.is_dir()
                && collect_mz_paths(&self.watch_dir, &self.compile_path, &BTreeSet::new())
                    .iter()
                    .any(|file| !self.tracked_files.contains(file)))
    }
}

struct WatcherInner {
    rx: Mutex<mpsc::Receiver<WatchEvent>>,
    barriers: Mutex<mpsc::Sender<Barrier>>,
    watch_dir: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Drop for WatcherInner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl WorkspaceWatcher {
    /// Start watching `watch_dir` (and compiling `compile_path` on `.mz` modifications)
    /// with a 150ms debounce window.
    #[cfg(test)]
    pub fn start(
        watch_dir: PathBuf,
        compile_path: PathBuf,
        waker: Option<Waker>,
    ) -> anyhow::Result<Self> {
        Self::start_with_session(
            watch_dir,
            compile_path,
            BTreeMap::new(),
            waker,
            new_compile_session(),
        )
    }

    pub fn start_with_session(
        watch_dir: PathBuf,
        compile_path: PathBuf,
        initial_sources: muz_score::SourceFiles,
        waker: Option<Waker>,
        session: SharedCompileSession,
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

        let barrier_dir = watch_dir.clone();
        let (ctl_tx, ctl_rx) = mpsc::channel::<Barrier>();
        let mut state = WatchLoop {
            watch_dir,
            compile_path,
            tracked_files: BTreeSet::new(),
            watched_dirs: BTreeSet::new(),
            watcher,
            last_mz_fingerprint: [0; 32],
            pending_mz: None,
            pending_collab: None,
            out_tx,
            waker,
            session,
        };
        std::thread::Builder::new()
            .name("mz-desk-watcher".into())
            .spawn(move || {
                state.update_tracked_files(initial_sources.keys().cloned());
                state.last_mz_fingerprint = fingerprint_mz_sources(
                    &state.watch_dir,
                    &state.compile_path,
                    &state.tracked_files,
                );
                if !initial_sources.is_empty() && state.sources_changed(&initial_sources) {
                    state.compile();
                }
                let mut barriers: Vec<Barrier> = Vec::new();
                while !stop_bg.load(Ordering::Relaxed) {
                    let received = raw_rx.recv_timeout(Duration::from_millis(50));
                    // A barrier is registered before its file is written, so it is in this
                    // channel by the time its event arrives.
                    barriers.extend(ctl_rx.try_iter());
                    let mut reached = Vec::new();
                    match received {
                        Ok(Ok(ev)) => {
                            if let Some(i) = barriers.iter().position(|b| {
                                ev.paths
                                    .iter()
                                    .any(|p| p.file_name() == Some(b.name.as_os_str()))
                            }) {
                                reached.push(barriers.swap_remove(i));
                            } else {
                                state.observe(&ev);
                            }
                        }
                        Ok(Err(_)) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    // Every event queued before a barrier's has been observed: run what they
                    // asked for now instead of waiting out the debounce, then release it.
                    state.run_due(Instant::now(), !reached.is_empty());
                    for b in reached {
                        let _ = b.reply.send(());
                    }
                }
            })?;

        Ok(Self {
            inner: Arc::new(WatcherInner {
                rx: Mutex::new(out_rx),
                barriers: Mutex::new(ctl_tx),
                watch_dir: barrier_dir,
                stop,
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
    /// Wait until the watcher has observed every file event that happened before this call
    /// and handled what they asked for (debounce windows are cut short), so the next
    /// [`Self::drain`] returns everything they produced. Creates and removes one empty
    /// `.mz-watch-barrier-*` file in the watched directory. Returns `false` when the
    /// watcher did not see it within `timeout`.
    pub fn barrier(&self, timeout: Duration) -> bool {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name =
            std::ffi::OsString::from(format!(".mz-watch-barrier-{}-{n}", std::process::id()));
        let path = self.inner.watch_dir.join(&name);
        let (reply, released) = mpsc::channel();
        let registered = self
            .inner
            .barriers
            .lock()
            .map(|tx| tx.send(Barrier { name, reply }).is_ok())
            .unwrap_or(false);
        if !registered || std::fs::write(&path, b"").is_err() {
            return false;
        }
        let seen = released.recv_timeout(timeout).is_ok();
        let _ = std::fs::remove_file(&path);
        seen
    }
}

#[derive(Clone, Debug)]
pub struct LibraryWatcher(Arc<LibraryWatchFlags>);

#[derive(Debug, Default)]
struct LibraryWatchFlags {
    changed: AtomicBool,
}

impl LibraryWatcher {
    pub fn start(
        dirs: BTreeMap<PathBuf, std::time::SystemTime>,
        waker: Option<Waker>,
    ) -> anyhow::Result<Self> {
        let (send, receive) = mpsc::channel::<notify::Result<Event>>();
        let mut watcher = notify::recommended_watcher(move |event| {
            let _ = send.send(event);
        })?;
        let flags = Arc::new(LibraryWatchFlags::default());
        for (dir, scanned_at) in &dirs {
            let _ = watcher.watch(dir, RecursiveMode::NonRecursive);
            if dir
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .as_ref()
                != Some(scanned_at)
            {
                flags.changed.store(true, Ordering::Relaxed);
            }
        }
        let weak = Arc::downgrade(&flags);
        std::thread::Builder::new()
            .name("mz-library-watcher".into())
            .spawn(move || {
                let _watcher = watcher;
                let mut changed = None;
                while weak.strong_count() > 0 {
                    if let Ok(Ok(event)) = receive.recv_timeout(Duration::from_millis(50))
                        && library_mutation(&event, &dirs)
                    {
                        changed = Some(Instant::now());
                    }
                    if changed.is_some_and(|at| at.elapsed() >= WatchLoop::DEBOUNCE) {
                        changed = None;
                        let Some(flags) = weak.upgrade() else { break };
                        flags.changed.store(true, Ordering::Release);
                        if let Some(wake) = &waker {
                            wake();
                        }
                    }
                }
            })?;
        Ok(Self(flags))
    }

    pub fn take_changed(&self) -> bool {
        self.0.changed.swap(false, Ordering::AcqRel)
    }
}

fn library_mutation(event: &Event, dirs: &BTreeMap<PathBuf, std::time::SystemTime>) -> bool {
    use notify::event::{CreateKind, RemoveKind};
    if !is_mutation_event(&event.kind) {
        return false;
    }
    event.paths.iter().any(|path| {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        !name.starts_with('.')
            && !crate::library::SKIP_DIRS.contains(&name)
            && (path.extension().is_some_and(|ext| ext == "mz")
                || matches!(
                    event.kind,
                    EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
                )
                || (matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
                ) && (path.is_dir() || dirs.contains_key(path))))
    })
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

        let watcher =
            WorkspaceWatcher::start(tmp.path().to_path_buf(), piece_path.clone(), None).unwrap();
        // Each barrier returns once the watcher has seen every file event before it and run
        // what they asked for, so each drain below is complete: no sleeps, no timing windows.
        let settle = |watcher: &WorkspaceWatcher| {
            assert!(
                watcher.barrier(Duration::from_secs(30)),
                "the watcher saw its barrier file"
            );
            watcher.drain()
        };
        let compiled = |evs: &[WatchEvent]| {
            evs.iter()
                .filter(|e| matches!(e, WatchEvent::Compiled(_)))
                .count()
        };
        let collab = |evs: &[WatchEvent]| {
            evs.iter()
                .filter(|e| matches!(e, WatchEvent::CollabChanged))
                .count()
        };

        // Read-only opens (including running compile_target) must NEVER emit events.
        for _ in 0..3 {
            let _ = std::fs::read_to_string(&piece_path).unwrap();
            let _ = std::fs::read_to_string(&note_path).unwrap();
            let _ = compile_target(&piece_path).unwrap();
        }
        let evs = settle(&watcher);
        assert!(
            evs.is_empty(),
            "read-only opens of .mz and .muzdesk/ must not trigger watcher events: {evs:?}"
        );

        // No-op rewrite with identical bytes must be suppressed by the .mz content guard.
        std::fs::write(&piece_path, v1).unwrap();
        let evs = settle(&watcher);
        assert!(
            evs.is_empty(),
            "identical-content .mz rewrite must not emit redundant WatchEvent::Compiled: {evs:?}"
        );

        // Actual .mz edit must trigger WatchEvent::Compiled once, with no self-triggering loop.
        std::fs::write(&piece_path, &v2).unwrap();
        let evs = settle(&watcher);
        assert_eq!(
            compiled(&evs),
            1,
            "actual .mz write emits one Compiled: {evs:?}"
        );
        assert_eq!(evs.len(), 1, "{evs:?}");
        match &evs[0] {
            WatchEvent::Compiled(src) => assert!(
                src.workspace
                    .source
                    .files
                    .values()
                    .any(|text| text.contains("tempo 128bpm")),
                "compiled from the edited source"
            ),
            other => panic!("{other:?}"),
        }

        // The compile read the file; those reads came before the next barrier and must not
        // trigger a second compile.
        let evs = settle(&watcher);
        assert!(
            evs.is_empty(),
            "compile_target reading .mz must not self-trigger a second WatchEvent::Compiled: {evs:?}"
        );

        // Actual .muzdesk/ write must trigger WatchEvent::CollabChanged, and subsequent reads must not.
        std::fs::write(
            &note_path,
            "ulid = \"01TESTNOTE\"\nbase_revision = 0\nbody = \"updated\"\nattached_changes = []\n",
        )
        .unwrap();
        let evs = settle(&watcher);
        assert_eq!(
            collab(&evs),
            1,
            "actual .muzdesk/ write emits CollabChanged: {evs:?}"
        );
        assert_eq!(evs.len(), 1, "{evs:?}");

        let _ = std::fs::read_to_string(&note_path).unwrap();
        let evs = settle(&watcher);
        assert!(
            evs.is_empty(),
            "reading .muzdesk/ after CollabChanged must not self-trigger another CollabChanged: {evs:?}"
        );
    }
    #[test]
    fn watcher_grows_to_cover_imports_outside_the_piece() {
        let temp = tempfile::tempdir().unwrap();
        let piece = temp.path().join("piece");
        let shared = temp.path().join("shared");
        let extra = temp.path().join("extra");
        for dir in [&piece, &shared, &extra] {
            std::fs::create_dir(dir).unwrap();
        }
        let main = piece.join("piece.mz");
        let first = shared.join("first.mz");
        let second = extra.join("second.mz");
        let source = "piece probe\nmeter 4/4\ntempo 120bpm\nform main:1\nuse \"../shared/first\"\n";
        std::fs::write(&main, source).unwrap();
        std::fs::write(&first, "let first = 1\n").unwrap();
        std::fs::write(&second, "let second = 1\n").unwrap();
        let initial = compile_target(&main).unwrap();
        let watch = WorkspaceWatcher::start_with_session(
            piece,
            main,
            initial.source.files.clone(),
            None,
            new_compile_session(),
        )
        .unwrap();
        let barrier = || assert!(watch.barrier(Duration::from_secs(10)));
        barrier();
        assert!(watch.drain().is_empty());
        std::fs::write(&first, "use \"../extra/second\"\nlet first = 2\n").unwrap();
        barrier();
        assert!(
            watch
                .drain()
                .iter()
                .any(|event| matches!(event, WatchEvent::Compiled(_)))
        );
        std::fs::write(&second, "let second = 2\n").unwrap();
        barrier();
        assert!(
            watch
                .drain()
                .iter()
                .any(|event| matches!(event, WatchEvent::Compiled(source)
            if source.workspace.source.files.values().any(|src| src.contains("second = 2"))))
        );
    }
}
