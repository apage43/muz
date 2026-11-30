//! Debounced `notify::RecommendedWatcher` monitoring open `.mz` sources and
//! `.muzdesk/{notes,requests,answers,changes}` for auto-follow hot-reload or
//! `● rev ready · Switch` badge updates.

use muz_score::{CompiledWorkspace, compile_target};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use rune::Waker;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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

        let thread = std::thread::Builder::new()
            .name("mz-desk-watcher".into())
            .spawn(move || {
                let debounce = Duration::from_millis(150);
                let mut pending_mz: Option<Instant> = None;
                let mut pending_collab: Option<Instant> = None;

                while !stop_bg.load(Ordering::Relaxed) {
                    match raw_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(Ok(ev)) => {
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
                        match compile_target(&compile_path) {
                            Ok(ws) => {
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
