//! The desk's link to `mz-daemon` (DESIGN 22), its compile session, and the shared telemetry
//! region.
//!
//! On start an interactive desk attaches to the daemon serving its project, starting one when
//! none runs ([`DaemonLink::attach`]). Through it:
//! - applies take the daemon's edit lease, so the desk and `mz apply` fence each other;
//! - offline renders of the saved piece (Render & Play, freeze, the A side of A/B) run in the
//!   daemon's supervised workers, so a crashing plugin ends a worker, not the desk. The desk
//!   reads the worker's progress from the job's shm region.
//!
//! A desk without a daemon (none could be started, or the socket's daemon serves another
//! project) still runs external plugins in child processes for offline renders.
//!
//! The desk keeps one [`CompileSession`] per piece ([`SharedCompileSession`]), shared by its
//! file watcher and its store worker, so a recompile after an edit reuses what the edit did not
//! touch (DESIGN 29).
//!
//! [`ShmPublisher`] is the engine's side of `$XDG_RUNTIME_DIR/mz/telemetry.shm`: it creates the
//! runtime directory, becomes the region's writer when no other engine is, and otherwise reads
//! the other publisher's frame; its [`TelemetryRegion`] reaches the status line.

use muz_render::{RenderOutput, RenderRequest, VocalFallback, VocalPolicy};
use muz_score::{CompileSession, CompiledWorkspace};
use muz_workspace::attach::{self, DaemonRenderError};
use muz_workspace::{
    AttachError, AttachScope, ClientConfig, ClientError, DaemonChoice, DaemonMode, DaemonSpawn,
    Session, StopOptions, TelemetryRead, TelemetryShmReader, TelemetryShmWriter, attach_or_spawn,
    daemon_socket_path, stop_daemon,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

/// One compile session per piece, shared by the desk's watcher and store worker.
pub type SharedCompileSession = Arc<Mutex<CompileSession>>;

pub fn new_compile_session() -> SharedCompileSession {
    Arc::new(Mutex::new(CompileSession::new()))
}

/// Compiles `target` through `session`.
pub fn compile_with(
    session: &SharedCompileSession,
    target: &Path,
) -> Result<CompiledWorkspace, Vec<muz_types::Diagnostic>> {
    session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .compile_target(target)
}

/// How the desk finds, or starts, the daemon for its project.
#[derive(Clone, Debug)]
pub struct DaemonLinkConfig {
    pub socket: PathBuf,
    /// `false` (`mz desk --no-daemon`): never attach; applies are still refused while a daemon
    /// serves the project, because they would bypass its edit lease.
    pub attach: bool,
    /// How to start a daemon when none runs; `None` attaches only to a running one.
    pub spawn: Option<DaemonSpawn>,
    /// Who the desk is to other clients (`mz desk (pid 4242)`).
    pub label: String,
}

impl DaemonLinkConfig {
    /// The per-user socket, starting `mz-daemon` ([`DaemonSpawn::locate`]) when none runs.
    pub fn for_desk() -> Self {
        Self {
            socket: daemon_socket_path(None),
            attach: true,
            spawn: Some(DaemonSpawn::locate()),
            label: format!("mz desk (pid {})", std::process::id()),
        }
    }

    /// The same socket, without attaching (`--no-daemon`).
    pub fn detached(mut self) -> Self {
        self.attach = false;
        self.spawn = None;
        self
    }
}

/// The desk's attachment to the daemon serving its project. Each user opens its own
/// [`Session`] ([`DaemonLink::session`]), so a long render does not hold up an apply.
#[derive(Clone, Debug)]
pub struct DaemonLink {
    root: PathBuf,
    socket: PathBuf,
    label: String,
    spawned: Option<u32>,
}

impl DaemonLink {
    /// Attaches to the daemon serving `root`, starting one as `config` says when none runs.
    pub fn attach(root: &Path, config: &DaemonLinkConfig) -> Result<Self, AttachError> {
        let (session, spawned) = match &config.spawn {
            Some(spawn) => {
                let attached = attach_or_spawn(root, &config.socket, spawn, &config.label)?;
                (attached.session, attached.spawned)
            }
            None => {
                let choice = DaemonChoice {
                    mode: DaemonMode::Require,
                    socket: Some(config.socket.clone()),
                };
                let session = attach::attach(&choice, AttachScope::Edit(root), &config.label)?
                    .ok_or_else(|| AttachError::NotRunning {
                        socket: config.socket.clone(),
                    })?;
                (session, None)
            }
        };
        Ok(Self {
            root: session.root().to_owned(),
            socket: config.socket.clone(),
            label: config.label.clone(),
            spawned,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The daemon this desk started, if it started it.
    pub fn spawned(&self) -> Option<u32> {
        self.spawned
    }

    /// A new session with the daemon, labelled as this desk.
    pub fn session(&self) -> Result<Session, ClientError> {
        let config = ClientConfig {
            label: Some(self.label.clone()),
            ..ClientConfig::new(&self.socket)
        };
        Session::connect(&self.root, config)
    }

    /// The status line once attached.
    pub fn status_text(&self) -> String {
        match self.spawned {
            Some(pid) => format!("Started mz-daemon (pid {pid}); plugins render outside the desk"),
            None => "Attached to mz-daemon; plugins render outside the desk".to_owned(),
        }
    }
}

/// Refuses an in-process apply while a daemon serves `root` (it would bypass the daemon's edit
/// lease), as `mz apply --no-daemon` does.
pub fn refuse_lease_bypass(config: &DaemonLinkConfig, root: &Path) -> Result<(), AttachError> {
    let choice = DaemonChoice {
        mode: DaemonMode::Forbid,
        socket: Some(config.socket.clone()),
    };
    attach::attach(&choice, AttachScope::Edit(root), &config.label).map(|_| ())
}

/// Stops the daemon on `config`'s socket (forcing: running jobs are cancelled) and attaches
/// to a new one for `root`, which `config.spawn` starts. The error is the status line.
pub fn restart_daemon_link(root: &Path, config: &DaemonLinkConfig) -> Result<DaemonLink, String> {
    let force = StopOptions {
        force: true,
        ..StopOptions::default()
    };
    stop_daemon(&config.socket, force).map_err(|e| format!("Could not stop mz-daemon: {e}"))?;
    DaemonLink::attach(root, config).map_err(|e| unattached_text(&e))
}

/// The status line when the desk could not attach.
pub fn unattached_text(error: &AttachError) -> String {
    format!(
        "Daemon unavailable. Offline plugins use separate hosts. error[{}]: {error}",
        error.code()
    )
}

/// Whether `ws` is the piece as saved: every source file still has the text it was compiled
/// from. Only then can a daemon worker, which compiles the files itself, render it.
pub fn is_saved_piece(ws: &CompiledWorkspace) -> bool {
    !ws.source.files.is_empty()
        && ws.source.files.iter().all(|(path, text)| {
            std::fs::read_to_string(path).is_ok_and(|disk| disk == text.as_ref())
        })
}

/// An offline desk render in a daemon worker: the A/B, freeze and Render & Play renders, with
/// the same vocal policy as in-process (an audition: a failing external vocal backend lets
/// the built-in voice sing, with a warning). Progress goes to `progress_pct` (2..=99) and
/// `cancel` stops the worker.
///
/// `None` when the daemon cannot render it: the desk has no daemon, or `ws` is not the saved
/// piece (pending edits evaluated in memory). The caller runs the offline graph
/// locally with a separate child for each external plugin.
pub fn daemon_render(
    link: Option<&DaemonLink>,
    ws: &CompiledWorkspace,
    request: &RenderRequest,
    sample_rate: u32,
    cancel: &AtomicBool,
    progress_pct: &AtomicU8,
) -> Option<anyhow::Result<RenderOutput>> {
    daemon_job(
        link,
        ws,
        request,
        sample_rate,
        cancel,
        (progress_pct, None),
        None,
    )
    .map(|result| result.map(|r| r.output))
}

pub(crate) fn daemon_job(
    link: Option<&DaemonLink>,
    ws: &CompiledWorkspace,
    request: &RenderRequest,
    sample_rate: u32,
    cancel: &AtomicBool,
    (progress_pct, prepass): (&AtomicU8, Option<&AtomicBool>),
    analysis: Option<muz_proto::JobAnalysis>,
) -> Option<anyhow::Result<attach::DaemonRender>> {
    let link = link?;
    if !is_saved_piece(ws) {
        return None;
    }
    let vocals = VocalPolicy {
        fallback: VocalFallback::AllowBuiltin,
        ..Default::default()
    };
    let watch = |progress: Option<attach::DaemonRenderProgress>| {
        if let Some(p) = progress {
            if let Some(flag) = prepass {
                flag.store(p.progress.prepass, Ordering::Relaxed);
            }
            let pct = (p.progress.fraction() * 98.0).clamp(2.0, 99.0) as u8;
            progress_pct.store(pct, Ordering::Relaxed);
        }
        !cancel.load(Ordering::Relaxed)
    };
    let result = link
        .session()
        .map_err(|e| DaemonRenderError::Attach(AttachError::Client(e)))
        .and_then(|mut session| {
            attach::render_job_watched(
                &mut session,
                ws,
                None,
                vocals,
                request,
                sample_rate,
                analysis,
                &watch,
            )
        });
    Some(match result {
        Ok(rendered) => {
            for warning in &rendered.warnings {
                let d = warning.to_diagnostic();
                eprintln!("{}{}", d, crate::engine::warning_location(&d));
            }
            Ok(rendered)
        }
        Err(error) => {
            let diagnostic = error.to_diagnostic().to_string();
            Err(anyhow::Error::new(error).context(diagnostic))
        }
    })
}

/// The desk engine's use of the shared telemetry region.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TelemetryRegion {
    /// A silent session publishes no telemetry.
    Off,
    /// This desk writes the region.
    Publishing { path: PathBuf },
    /// Another engine writes the region; this desk read its last frame and tries again every
    /// [`ShmPublisher::RETRY`].
    OwnedElsewhere { path: PathBuf, playing: bool },
    /// The runtime directory or the region could not be created or read.
    Failed { path: PathBuf, error: String },
}

impl TelemetryRegion {
    /// The status line for this state, when it needs one.
    pub fn status_text(&self) -> Option<String> {
        match self {
            Self::Off | Self::Publishing { .. } => None,
            Self::OwnedElsewhere { path, playing } => Some(format!(
                "Another engine ({}) publishes {}; this desk's meters stay in the desk",
                if *playing { "playing" } else { "stopped" },
                path.display()
            )),
            Self::Failed { path, error } => Some(format!(
                "Meters are not shared at {}: {error}",
                path.display()
            )),
        }
    }
}

/// Writer side of the telemetry region for the desk engine: becomes the writer when no other
/// engine is and keeps its [`TelemetryRegion`] in `shared` for the UI. While it is not the
/// writer, a helper thread retries every [`Self::RETRY`] and hands the writer over, so the
/// engine's (real-time) thread never opens or maps the region itself after the first try.
pub struct ShmPublisher {
    generation: u64,
    writer: Option<TelemetryShmWriter>,
    /// The writer the retry thread acquired, while one is pending.
    handoff: Option<mpsc::Receiver<TelemetryShmWriter>>,
    /// Stops the retry thread when the publisher goes away.
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<TelemetryRegion>>,
}

impl ShmPublisher {
    pub const RETRY: Duration = Duration::from_secs(1);

    /// Tries to become the writer of the region at `path` at once, then every
    /// [`Self::RETRY`] off this thread.
    pub fn new(path: PathBuf, shared: Arc<Mutex<TelemetryRegion>>) -> Self {
        Self::with_retry(path, shared, Self::RETRY)
    }

    /// [`Self::new`], retrying every `retry`.
    pub fn with_retry(path: PathBuf, shared: Arc<Mutex<TelemetryRegion>>, retry: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let writer = acquire_region(&path, &shared);
        let handoff = if writer.is_some() {
            None
        } else {
            let (tx, rx) = mpsc::sync_channel(1);
            let (stop, shared) = (stop.clone(), shared.clone());
            let spawned = std::thread::Builder::new()
                .name("mz-desk-shm-retry".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(retry);
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        if let Some(writer) = acquire_region(&path, &shared) {
                            let _ = tx.send(writer);
                            return;
                        }
                    }
                });
            spawned.ok().map(|_| rx)
        };
        Self {
            generation: muz_workspace::live_process::worker_generation(),
            writer,
            handoff,
            stop,
            shared,
        }
    }

    pub fn region(&self) -> TelemetryRegion {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Publishes `frame` when this desk is the writer, taking over a writer the retry thread
    /// acquired.
    pub fn publish(&mut self, frame: &muz_proto::ShmTelemetrySnapshot) {
        if self.writer.is_none()
            && let Some(handoff) = &self.handoff
            && let Ok(writer) = handoff.try_recv()
        {
            self.writer = Some(writer);
            self.handoff = None;
        }
        if let Some(writer) = &mut self.writer {
            writer.publish(&muz_proto::ShmTelemetrySnapshot {
                generation: self.generation,
                ..*frame
            });
        }
    }
}

impl Drop for ShmPublisher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// One attempt to become the writer of the region at `path`; records the outcome in `shared`.
fn acquire_region(path: &Path, shared: &Mutex<TelemetryRegion>) -> Option<TelemetryShmWriter> {
    let path = path.to_owned();
    let (writer, region) = match TelemetryShmWriter::try_acquire(&path) {
        Ok(Some(writer)) => (Some(writer), TelemetryRegion::Publishing { path }),
        Ok(None) => {
            let region = match TelemetryShmReader::open(&path).and_then(|r| r.read()) {
                Ok(read) => TelemetryRegion::OwnedElsewhere {
                    path,
                    playing: matches!(read, TelemetryRead::Live(_)) && read.snapshot().playing != 0,
                },
                Err(e) => TelemetryRegion::Failed {
                    path,
                    error: e.to_string(),
                },
            };
            (None, region)
        }
        Err(e) => (
            None,
            TelemetryRegion::Failed {
                path,
                error: e.to_string(),
            },
        ),
    };
    let mut shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
    if *shared != region {
        *shared = region;
    }
    writer
}

#[cfg(test)]
#[allow(non_snake_case)]
mod W_attach_daemon_link_tests {
    use super::*;
    use crate::state::DeskState;
    use muz_proto::ShmTelemetrySnapshot;
    use std::os::unix::fs::PermissionsExt;

    fn shared() -> Arc<Mutex<TelemetryRegion>> {
        Arc::new(Mutex::new(TelemetryRegion::Off))
    }

    fn playing() -> ShmTelemetrySnapshot {
        ShmTelemetrySnapshot {
            playing: 1,
            ..ShmTelemetrySnapshot::default()
        }
    }

    #[test]
    fn W_attach_publisher_creates_the_runtime_dir_and_publishes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("run").join("mz");
        let path = dir.join("telemetry.shm");
        let mut publisher = ShmPublisher::new(path.clone(), shared());
        assert_eq!(
            publisher.region(),
            TelemetryRegion::Publishing { path: path.clone() }
        );
        assert_eq!(publisher.region().status_text(), None);
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        publisher.publish(&playing());
        let read = TelemetryShmReader::open(&path).unwrap().read().unwrap();
        assert_eq!(read.snapshot().playing, 1);
    }

    #[test]
    fn W_attach_publisher_reads_another_writer_and_takes_over_after_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("mz").join("telemetry.shm");
        let mut other = TelemetryShmWriter::create(&path).unwrap();
        other.publish(&playing());
        let region = shared();
        let retry = Duration::from_millis(20);
        let mut publisher = ShmPublisher::with_retry(path.clone(), region.clone(), retry);
        let owned = TelemetryRegion::OwnedElsewhere {
            path: path.clone(),
            playing: true,
        };
        assert_eq!(publisher.region(), owned);
        let text = owned.status_text().unwrap();
        assert!(text.contains("Another engine (playing)"), "{text}");

        // While the other writer lives, the retries leave it alone and publishing writes
        // nothing.
        std::thread::sleep(retry * 5);
        publisher.publish(&ShmTelemetrySnapshot::default());
        assert_eq!(*region.lock().unwrap(), owned);
        let read = TelemetryShmReader::open(&path).unwrap().read().unwrap();
        assert_eq!(read.snapshot().playing, 1);

        // Once it is gone, the retry thread takes the region and the next publish writes it.
        drop(other);
        let give_up = std::time::Instant::now() + Duration::from_secs(10);
        while publisher.writer.is_none() {
            assert!(std::time::Instant::now() < give_up, "never took over");
            std::thread::sleep(retry);
            publisher.publish(&ShmTelemetrySnapshot::default());
        }
        assert_eq!(
            *region.lock().unwrap(),
            TelemetryRegion::Publishing { path: path.clone() }
        );
        let read = TelemetryShmReader::open(&path).unwrap().read().unwrap();
        assert_eq!(read.snapshot().playing, 0);
    }

    #[test]
    fn W_attach_publisher_reports_a_runtime_dir_it_cannot_create() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("not-a-dir");
        std::fs::write(&file, b"").unwrap();
        let path = file.join("mz").join("telemetry.shm");
        let publisher = ShmPublisher::new(path.clone(), shared());
        let TelemetryRegion::Failed { path: failed, .. } = publisher.region() else {
            panic!("expected Failed, got {:?}", publisher.region());
        };
        assert_eq!(failed, path);
        let text = publisher.region().status_text().unwrap();
        assert!(text.starts_with("Meters are not shared at "), "{text}");
    }

    #[test]
    fn W_attach_desk_reports_telemetry_region_changes_on_the_status_line_once() {
        let mut st = DeskState::demo_session(true);
        let path = PathBuf::from("/run/user/0/mz/telemetry.shm");
        let failed = TelemetryRegion::Failed {
            path: path.clone(),
            error: "denied".into(),
        };
        assert!(st.note_telemetry_region(failed.clone()));
        assert_eq!(
            st.last_status,
            crate::theme::sanitize_status_text(&failed.status_text().unwrap())
        );
        assert_eq!(st.error_banner, None);
        st.set_status("something else");
        assert!(!st.note_telemetry_region(failed));
        assert_eq!(st.last_status, "something else");
        assert!(st.note_telemetry_region(TelemetryRegion::Publishing { path }));
        assert_eq!(st.last_status, "something else");
    }
}
