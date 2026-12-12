//! `mz-daemon`: one process per project root that serves `mz desk` and CLI invocations over a
//! Unix socket, fences collaboration writes with leases, and runs renders, checks and plugin
//! scans in supervised worker processes.
//!
//! Client identity is bound to the connection: the first request on a connection that names a
//! `client_id` (normally `Hello`) binds it, a connection cannot act as another client, and a
//! client id can be bound to only one live connection. When a connection closes — cleanly or
//! because the client crashed — its binding and every lease it holds are released.
//!
//! Leases: the edit lease and the transport lease are independent, each with its own epoch.
//! Fenced commands (`StageChange`, `ApplyChange`, `RebaseChanges`) require the caller to hold
//! the edit lease and carry the edit-lease epoch; acquiring or releasing the transport lease
//! never invalidates them. The transport-lease holder is the client that runs the audio engine.
use crate::{
    CollaborationStore, SupervisedWorkerPool,
    shm::{ensure_runtime_dir, publish_idle_if_unowned},
    store::operations::{Operation, Pending},
};
use anyhow::Result;
use muz_proto::*;
use muz_score::CompileSession;
use muz_types::FencedCommand;
use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, OpenOptions, Permissions, TryLockError},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) const FRAME_LIMIT: usize = 16 * 1024 * 1024;

/// Daemon-assigned identity of one accepted connection.
pub type ConnectionId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LeaseKind {
    Edit,
    Transport,
}
impl fmt::Display for LeaseKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Edit => "edit",
            Self::Transport => "transport",
        })
    }
}

/// Session and lease refusals that are not `FenceError`s.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DaemonError {
    #[error("client {client_id} is bound to another live connection")]
    ClientIdInUse { client_id: u64 },
    #[error("connection is bound to client {bound}; request names client {claimed}")]
    ClientMismatch { bound: u64, claimed: u64 },
    #[error("{lease} lease required")]
    LeaseRequired { lease: LeaseKind },
    #[error("{lease} lease held by client {holder_client_id}")]
    LeaseHeld {
        lease: LeaseKind,
        holder_client_id: u64,
    },
    #[error("unsupported protocol {received}; daemon speaks {supported}")]
    Protocol { supported: u32, received: u32 },
    #[error("request is not a collaboration request")]
    NotCollaboration,
    /// A fenced command reused an op id this client already spent on a different command.
    /// It is refused rather than reported as a duplicate, which would drop it silently.
    #[error("client {client_id} already used op id {op_id} for a different command")]
    OpIdReused { client_id: u64, op_id: u64 },
}

/// Wire error codes carried in `DaemonResponse::Error::code`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    StaleRevision,
    StaleLeaseEpoch,
    ActiveAgentLease,
    DirtySourceTreeMismatch,
    OpIdReused,
    LeaseRequired,
    LeaseHeld,
    ClientIdInUse,
    ClientMismatch,
    Protocol,
    /// The worker process died (signal or non-zero exit) or its pipe broke.
    WorkerCrashed,
    WorkerTimeout,
    /// The job panicked inside the worker; the worker reported it and exited.
    WorkerPanicked,
    /// The worker answered with something that is not a response frame.
    WorkerProtocol,
    WorkerSpawn,
    /// The client went away while its job ran; the worker was stopped.
    WorkerCancelled,
    /// The job ran and returned an error (compile error, missing file, ...).
    TargetFailed,
    /// A render job's sources differ from the ones its client compiled.
    SourcesChanged,
    /// An external plugin alias or path could not be resolved.
    PluginResolve,
    /// An external plugin resolved but could not be loaded or inspected.
    PluginInspect,
    /// A `Compile` client resolves library modules with other settings than the daemon.
    CompileEnvironment,
    /// The compiler panicked on a `Compile`; the daemon dropped that piece's session.
    CompilePanicked,
    /// `Shutdown` without `force` while jobs run.
    Busy,
    /// A job arrived after `Shutdown`.
    ShuttingDown,
    /// Malformed or unsupported request, or an untyped store error. Typed store errors
    /// travel as `Other` with their `StoreError::code()`.
    Request,
    Other(String),
}
impl ErrorCode {
    pub fn as_str(&self) -> &str {
        match self {
            Self::StaleRevision => "fence.stale_revision",
            Self::StaleLeaseEpoch => "fence.stale_lease_epoch",
            Self::ActiveAgentLease => "fence.active_agent_lease",
            Self::DirtySourceTreeMismatch => "fence.dirty_source_tree_mismatch",
            Self::OpIdReused => "fence.op_id_reused",
            Self::LeaseRequired => "lease.required",
            Self::LeaseHeld => "lease.held",
            Self::ClientIdInUse => "client.id_in_use",
            Self::ClientMismatch => "client.mismatch",
            Self::Protocol => "daemon.protocol",
            Self::WorkerCrashed => "worker.crashed",
            Self::WorkerTimeout => "worker.timeout",
            Self::WorkerPanicked => "worker.panicked",
            Self::WorkerProtocol => "worker.protocol",
            Self::WorkerSpawn => "worker.spawn",
            Self::WorkerCancelled => "worker.cancelled",
            Self::TargetFailed => "target.failed",
            Self::SourcesChanged => "render.sources_changed",
            Self::PluginResolve => "plugin.resolve",
            Self::PluginInspect => "plugin.inspect",
            Self::CompileEnvironment => "compile.environment",
            Self::CompilePanicked => "compile.panicked",
            Self::Busy => "daemon.busy",
            Self::ShuttingDown => "daemon.shutting_down",
            Self::Request => "daemon.request",
            Self::Other(code) => code,
        }
    }
    pub fn parse(code: &str) -> Self {
        [
            Self::StaleRevision,
            Self::StaleLeaseEpoch,
            Self::ActiveAgentLease,
            Self::DirtySourceTreeMismatch,
            Self::OpIdReused,
            Self::LeaseRequired,
            Self::LeaseHeld,
            Self::ClientIdInUse,
            Self::ClientMismatch,
            Self::Protocol,
            Self::WorkerCrashed,
            Self::WorkerTimeout,
            Self::WorkerPanicked,
            Self::WorkerProtocol,
            Self::WorkerSpawn,
            Self::WorkerCancelled,
            Self::TargetFailed,
            Self::SourcesChanged,
            Self::PluginResolve,
            Self::PluginInspect,
            Self::CompileEnvironment,
            Self::CompilePanicked,
            Self::Busy,
            Self::ShuttingDown,
            Self::Request,
        ]
        .into_iter()
        .find(|known| known.as_str() == code)
        .unwrap_or_else(|| Self::Other(code.to_owned()))
    }
    pub(crate) fn of(err: &anyhow::Error) -> Self {
        if let Some(fence) = err.downcast_ref::<FenceError>() {
            return match fence {
                FenceError::StaleRevision { .. } => Self::StaleRevision,
                FenceError::StaleLeaseEpoch { .. } => Self::StaleLeaseEpoch,
                FenceError::ActiveAgentLease { .. } => Self::ActiveAgentLease,
                FenceError::DirtySourceTreeMismatch => Self::DirtySourceTreeMismatch,
            };
        }
        // Store refusals keep their own typed code (`store.collision`, `store.param_anchor`, ...).
        if let Some(store) = err.downcast_ref::<crate::store::StoreError>() {
            return Self::Other(store.code().to_owned());
        }
        match err.downcast_ref::<DaemonError>() {
            Some(DaemonError::ClientIdInUse { .. }) => Self::ClientIdInUse,
            Some(DaemonError::ClientMismatch { .. }) => Self::ClientMismatch,
            Some(DaemonError::LeaseRequired { .. }) => Self::LeaseRequired,
            Some(DaemonError::LeaseHeld { .. }) => Self::LeaseHeld,
            Some(DaemonError::Protocol { .. }) => Self::Protocol,
            Some(DaemonError::OpIdReused { .. }) => Self::OpIdReused,
            Some(DaemonError::NotCollaboration) | None => Self::Request,
        }
    }
}
impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(crate) fn error_response(err: anyhow::Error) -> DaemonResponse {
    let code = ErrorCode::of(&err);
    let message = format!("{err:#}");
    // A store error's text starts with its code, which travels in `code` already.
    let message = match message.strip_prefix(&format!("{code}: ")) {
        Some(rest) if matches!(code, ErrorCode::Other(_)) => rest.to_owned(),
        _ => message,
    };
    DaemonResponse::Error {
        code: code.as_str().into(),
        message,
    }
}

/// Why `DaemonServer::bind` refused.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// Another daemon holds `<socket>.lock`, so it owns the socket path.
    #[error("daemon already listening on `{}`", socket.display())]
    AlreadyRunning { socket: PathBuf },
    #[error("`{}` exists and is not a socket", path.display())]
    NotASocket { path: PathBuf },
}

/// What a closed connection gave up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Disconnected {
    pub client_id: Option<u64>,
    pub released: Vec<LeaseKind>,
}

struct Lease {
    holder: Option<u64>,
    epoch: u64,
}

/// Identity of a fenced command apart from its fence: a retry after a reconnect carries a
/// newer lease epoch and possibly a newer expected revision, but the same command.
fn command_fingerprint(request: &DaemonRequest) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut request = request.clone();
    if let DaemonRequest::StageChange { fence, .. }
    | DaemonRequest::ApplyChange { fence, .. }
    | DaemonRequest::RebaseChanges { fence, .. } = &mut request
    {
        fence.lease_epoch = 0;
        fence.expected_revision = 0;
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&request)?)
    ))
}

/// The collaboration state machine shared by the daemon and in-process sessions.
pub struct DaemonState {
    edit: Lease,
    transport: Lease,
    revision: u64,
    clients: HashMap<ConnectionId, u64>,
    /// What each bound client said it is in `Hello`.
    labels: HashMap<u64, String>,
    root: PathBuf,
    store: CollaborationStore,
}
impl DaemonState {
    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let store = CollaborationStore::open(&root)?;
        // Epochs start from the clock so that a restarted daemon never repeats one.
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
        Ok(Self {
            revision: store.revision()?,
            store,
            root,
            edit: Lease {
                holder: None,
                epoch,
            },
            transport: Lease {
                holder: None,
                epoch,
            },
            clients: HashMap::new(),
            labels: HashMap::new(),
        })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// Epoch of the edit lease; fenced commands must carry it.
    pub fn lease_epoch(&self) -> u64 {
        self.edit.epoch
    }
    pub fn transport_epoch(&self) -> u64 {
        self.transport.epoch
    }
    pub fn edit_lease_holder(&self) -> Option<u64> {
        self.edit.holder
    }
    pub fn transport_lease_holder(&self) -> Option<u64> {
        self.transport.holder
    }
    pub fn client_of(&self, conn: ConnectionId) -> Option<u64> {
        self.clients.get(&conn).copied()
    }
    /// The labels connected clients gave in `Hello`, sorted.
    pub fn client_labels(&self) -> Vec<String> {
        let mut labels: Vec<String> = self.labels.values().cloned().collect();
        labels.sort();
        labels
    }
    /// The label a bound client gave in `Hello`.
    pub fn client_label(&self, client_id: u64) -> Option<&str> {
        self.labels.get(&client_id).map(String::as_str)
    }
    /// Names the holder of `kind` for a refusal: its label when it gave one.
    fn held_by(&self, kind: LeaseKind, holder: u64) -> String {
        match self.labels.get(&holder) {
            Some(label) => format!("{kind} lease held by {label} (client {holder})"),
            None => format!("{kind} lease held by client {holder}"),
        }
    }
    /// The refusal of `kind` to a client other than `holder`, naming the holder.
    fn refusal(&self, kind: LeaseKind, holder_client_id: u64) -> anyhow::Error {
        let error: anyhow::Error = match kind {
            LeaseKind::Edit => FenceError::ActiveAgentLease { holder_client_id }.into(),
            LeaseKind::Transport => DaemonError::LeaseHeld {
                lease: kind,
                holder_client_id,
            }
            .into(),
        };
        error.context(self.held_by(kind, holder_client_id))
    }
    fn lease(&mut self, kind: LeaseKind) -> &mut Lease {
        match kind {
            LeaseKind::Edit => &mut self.edit,
            LeaseKind::Transport => &mut self.transport,
        }
    }
    fn bind(&mut self, conn: ConnectionId, client_id: u64) -> Result<(), DaemonError> {
        if let Some(&bound) = self.clients.get(&conn) {
            return if bound == client_id {
                Ok(())
            } else {
                Err(DaemonError::ClientMismatch {
                    bound,
                    claimed: client_id,
                })
            };
        }
        if self.clients.values().any(|&c| c == client_id) {
            return Err(DaemonError::ClientIdInUse { client_id });
        }
        self.clients.insert(conn, client_id);
        Ok(())
    }
    /// Ends `conn`'s binding and releases every lease its client holds.
    pub fn disconnect(&mut self, conn: ConnectionId) -> Disconnected {
        let Some(client_id) = self.clients.remove(&conn) else {
            return Disconnected::default();
        };
        self.labels.remove(&client_id);
        let mut released = Vec::new();
        for kind in [LeaseKind::Edit, LeaseKind::Transport] {
            let lease = self.lease(kind);
            if lease.holder == Some(client_id) {
                lease.holder = None;
                lease.epoch += 1;
                released.push(kind);
            }
        }
        Disconnected {
            client_id: Some(client_id),
            released,
        }
    }
    fn grant(&mut self, kind: LeaseKind) -> DaemonResponse {
        DaemonResponse::LeaseGranted {
            lease_epoch: self.lease(kind).epoch,
            revision: self.revision,
        }
    }
    fn acquire(&mut self, kind: LeaseKind, client_id: u64) -> Result<DaemonResponse> {
        let holder = self.lease(kind).holder;
        match holder {
            Some(holder_client_id) if holder_client_id != client_id => {
                Err(self.refusal(kind, holder_client_id))
            }
            Some(_) => Ok(self.grant(kind)),
            None => {
                let lease = self.lease(kind);
                lease.epoch += 1;
                lease.holder = Some(client_id);
                Ok(self.grant(kind))
            }
        }
    }
    fn release(&mut self, kind: LeaseKind, client_id: u64, epoch: u64) -> Result<()> {
        let lease = self.lease(kind);
        if lease.holder != Some(client_id) {
            return Err(DaemonError::LeaseRequired { lease: kind }.into());
        }
        if lease.epoch != epoch {
            return Err(FenceError::StaleLeaseEpoch {
                active: lease.epoch,
                received: epoch,
            }
            .into());
        }
        lease.holder = None;
        lease.epoch += 1;
        Ok(())
    }
    fn fenced(
        &mut self,
        fence: FencedCommand,
        fingerprint: String,
        action: impl FnOnce(Pending<'_>) -> Result<DaemonResponse>,
    ) -> Result<DaemonResponse> {
        let operation = match self
            .store
            .operation(fence.client_id, fence.op_id, fingerprint)?
        {
            Operation::Duplicate => {
                return Ok(DaemonResponse::FenceOutcome(
                    FenceVerdict::IdempotentDuplicateIgnored,
                ));
            }
            Operation::Reused => {
                return Err(DaemonError::OpIdReused {
                    client_id: fence.client_id,
                    op_id: fence.op_id,
                }
                .into());
            }
            Operation::New(pending) => pending,
        };
        self.revision = operation.revision();
        match self.edit.holder {
            Some(holder) if holder == fence.client_id => {}
            Some(holder_client_id) => {
                return Err(self.refusal(LeaseKind::Edit, holder_client_id));
            }
            None => {
                return Err(DaemonError::LeaseRequired {
                    lease: LeaseKind::Edit,
                }
                .into());
            }
        }
        validate_fenced_command(fence, self.edit.epoch, self.revision, &[])?;
        let response = action(operation)?;
        self.revision = self.store.revision()?;
        Ok(response)
    }
    /// Handles one collaboration request arriving on `conn`.
    pub fn handle(&mut self, conn: ConnectionId, request: DaemonRequest) -> Result<DaemonResponse> {
        use DaemonRequest::*;
        if let Hello { protocol, .. } = request
            && protocol != DAEMON_PROTOCOL_VERSION
        {
            return Err(DaemonError::Protocol {
                supported: DAEMON_PROTOCOL_VERSION,
                received: protocol,
            }
            .into());
        }
        if let Some(client_id) = claimed_client(&request) {
            self.bind(conn, client_id)?;
        }
        if let Hello {
            client_id,
            label: Some(label),
            ..
        } = &request
        {
            self.labels.insert(*client_id, label.clone());
        }
        let fingerprint = match request {
            StageChange { .. } | ApplyChange { .. } | RebaseChanges { .. } => {
                command_fingerprint(&request)?
            }
            _ => String::new(),
        };
        self.revision = self.store.revision()?;
        let accepted = DaemonResponse::FenceOutcome(FenceVerdict::Accepted);
        Ok(match request {
            Hello { client_id, .. } => DaemonResponse::Welcome {
                client_id,
                protocol: DAEMON_PROTOCOL_VERSION,
                pid: std::process::id(),
                lease_epoch: self.edit.epoch,
                revision: self.revision,
                root: self.root.to_string_lossy().into_owned(),
            },
            Ping => DaemonResponse::Pong {
                revision: self.revision,
                lease_epoch: self.edit.epoch,
            },
            AcquireTransportLease { client_id } => self.acquire(LeaseKind::Transport, client_id)?,
            AcquireEditLease { client_id } => self.acquire(LeaseKind::Edit, client_id)?,
            ReleaseEditLease {
                client_id,
                lease_epoch,
            } => {
                self.release(LeaseKind::Edit, client_id, lease_epoch)?;
                DaemonResponse::LeaseReleased {
                    revision: self.revision,
                }
            }
            ReleaseTransportLease {
                client_id,
                lease_epoch,
            } => {
                self.release(LeaseKind::Transport, client_id, lease_epoch)?;
                DaemonResponse::TransportLeaseReleased
            }
            StageChange { fence, change } => self.fenced(fence, fingerprint, |pending| {
                pending.stage(&change)?;
                Ok(accepted)
            })?,
            ApplyChange { fence, change_ulid } => self.fenced(fence, fingerprint, |pending| {
                pending.apply(&change_ulid)?;
                Ok(accepted)
            })?,
            RebaseChanges {
                fence,
                new_tree_digest,
            } => self.fenced(fence, fingerprint, |pending| {
                let (rebased_ulids, conflicted_ulids) = pending.rebase(&new_tree_digest)?;
                Ok(DaemonResponse::RebaseCompleted {
                    rebased_ulids,
                    conflicted_ulids,
                })
            })?,
            // Notes, requests and answers are immutable, ULID-named records: writing one cannot
            // conflict with an edit, so they need no lease. A retried identical write succeeds.
            RecordNote { note } => {
                let existing = |s: &Self| find(s.store.list_notes(), |r| r.ulid == note.ulid);
                write_once(self, self.store.write_note(&note), existing, &note)?;
                accepted
            }
            RecordRequest { request } => {
                let existing = |s: &Self| find(s.store.list_requests(), |r| r.ulid == request.ulid);
                write_once(self, self.store.write_request(&request), existing, &request)?;
                accepted
            }
            RecordAnswer { answer } => {
                let existing = |s: &Self| find(s.store.list_answers(), |r| r.ulid == answer.ulid);
                write_once(self, self.store.write_answer(&answer), existing, &answer)?;
                accepted
            }
            ListCollaborationRecords => self.store.snapshot()?,
            CheckTarget { .. }
            | RenderTarget { .. }
            | ScanPlugins { .. }
            | RunGates { .. }
            | Render(_)
            | InspectPlugin { .. }
            | Compile { .. }
            | LaunchLive { .. }
            | Status
            | Shutdown { .. } => {
                return Err(DaemonError::NotCollaboration.into());
            }
        })
    }
}

fn find<T>(records: Result<Vec<T>>, pred: impl Fn(&T) -> bool) -> Option<T> {
    records.ok()?.into_iter().find(pred)
}

/// Accepts a failed create-once write when an identical record is already stored.
fn write_once<T: PartialEq>(
    state: &DaemonState,
    written: Result<()>,
    existing: impl FnOnce(&DaemonState) -> Option<T>,
    record: &T,
) -> Result<()> {
    match written {
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
                && existing(state).as_ref() == Some(record) =>
        {
            Ok(())
        }
        other => other,
    }
}

fn claimed_client(request: &DaemonRequest) -> Option<u64> {
    use DaemonRequest::*;
    match request {
        Hello { client_id, .. }
        | AcquireTransportLease { client_id }
        | AcquireEditLease { client_id }
        | ReleaseEditLease { client_id, .. }
        | ReleaseTransportLease { client_id, .. } => Some(*client_id),
        StageChange { fence, .. } | ApplyChange { fence, .. } | RebaseChanges { fence, .. } => {
            Some(fence.client_id)
        }
        _ => None,
    }
}

/// Requests only a running daemon serves: worker jobs, and compiles through its sessions.
pub(crate) fn is_daemon_only(request: &DaemonRequest) -> bool {
    is_worker_job(request)
        || matches!(
            request,
            DaemonRequest::Compile { .. } | DaemonRequest::LaunchLive { .. }
        )
}

pub(crate) fn is_worker_job(request: &DaemonRequest) -> bool {
    matches!(
        request,
        DaemonRequest::CheckTarget { .. }
            | DaemonRequest::RunGates { .. }
            | DaemonRequest::RenderTarget { .. }
            | DaemonRequest::ScanPlugins { .. }
            | DaemonRequest::Render(_)
            | DaemonRequest::InspectPlugin { .. }
    )
}

struct Service {
    /// A live supervisor pins the listener lock through reaping, even if
    /// shutdown times out. Idle connections must not prevent rebinding.
    owner: Weak<File>,
    root: PathBuf,
    socket: PathBuf,
    state: Mutex<DaemonState>,
    pool: SupervisedWorkerPool,
    compiles: CompileSessions,
    telemetry_path: PathBuf,
    next_connection: AtomicU64,
    /// Set by `Shutdown`: the accept loop ends and new jobs are refused.
    stopping: AtomicBool,
    /// Worker jobs and compiles running now.
    jobs: AtomicU32,
    /// Live workers exit on stop, without blocking an ordinary restart.
    live_jobs: AtomicU32,
    /// Each open connection's `closed` flag; a forced `Shutdown` sets them all, which cancels
    /// the connections' running jobs.
    connections: Mutex<HashMap<ConnectionId, Arc<AtomicBool>>>,
}

/// Counts one running job in `Service::jobs` while alive.
struct JobGuard<'a>(&'a AtomicU32);
impl<'a> JobGuard<'a> {
    fn new(jobs: &'a AtomicU32) -> Self {
        jobs.fetch_add(1, Ordering::SeqCst);
        Self(jobs)
    }
}
impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How long a stopping daemon waits for its jobs to end before it exits anyway.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(10);
impl Service {
    fn state(&self) -> MutexGuard<'_, DaemonState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// `None` once the connection has closed: its requests must not act any more.
    fn handle(
        &self,
        conn: ConnectionId,
        closed: &AtomicBool,
        request: DaemonRequest,
    ) -> Option<DaemonResponse> {
        let stopped = || DaemonResponse::Error {
            code: ErrorCode::ShuttingDown.as_str().into(),
            message: "mz-daemon is shutting down".into(),
        };
        if self.stopping.load(Ordering::SeqCst) {
            return Some(stopped());
        }
        match &request {
            DaemonRequest::Status => return Some(DaemonResponse::Status(self.status())),
            DaemonRequest::Shutdown { force } => return Some(self.shutdown(*force)),
            _ => {}
        }
        if let DaemonRequest::Compile { path, context } = &request {
            if closed.load(Ordering::SeqCst) {
                return None;
            }
            let _job = JobGuard::new(&self.jobs);
            return Some(self.compiles.compile(&self.root, path, context));
        }
        if is_worker_job(&request) {
            if closed.load(Ordering::SeqCst) {
                return None;
            }
            let _job = JobGuard::new(&self.jobs);
            // A job whose client has gone is stopped: nobody would read its result.
            return Some(self.pool.execute_cancellable(&self.root, &request, closed));
        }
        let releases_transport = matches!(request, DaemonRequest::ReleaseTransportLease { .. });
        let response = {
            let mut state = self.state();
            if closed.load(Ordering::SeqCst) {
                return None;
            }
            // A request already queued when the listener retired must not
            // cross the ownership handoff while waiting for this mutex.
            if self.stopping.load(Ordering::SeqCst) {
                return Some(stopped());
            }
            state.handle(conn, request).unwrap_or_else(error_response)
        };
        if releases_transport && response == DaemonResponse::TransportLeaseReleased {
            self.engine_gone();
        }
        Some(response)
    }
    fn status(&self) -> DaemonStatus {
        DaemonStatus {
            pid: std::process::id(),
            protocol: DAEMON_PROTOCOL_VERSION,
            root: self.root.to_string_lossy().into_owned(),
            clients: self.state().client_labels(),
            jobs: self.jobs.load(Ordering::SeqCst),
        }
    }
    /// Starts stopping, unless jobs run and `force` is not set. A forced stop cancels every
    /// connection's running job. The accept loop is woken once the answer is sent.
    fn shutdown(&self, force: bool) -> DaemonResponse {
        let jobs = self.jobs.load(Ordering::SeqCst);
        if jobs > 0 && !force {
            let clients = self.state().client_labels();
            let verb = if jobs == 1 { "job is" } else { "jobs are" };
            let client_list = if clients.is_empty() {
                "none named".to_owned()
            } else {
                clients.join(", ")
            };
            return DaemonResponse::Error {
                code: ErrorCode::Busy.as_str().into(),
                message: format!(
                    "refusing to stop while {jobs} {verb} running (connected clients: \
                     {client_list}); pass --force to cancel"
                ),
            };
        }
        self.stopping.store(true, Ordering::SeqCst);
        if force {
            for closed in self.connections().values() {
                closed.store(true, Ordering::SeqCst);
            }
        }
        DaemonResponse::ShuttingDown {
            pid: std::process::id(),
        }
    }
    fn connections(&self) -> MutexGuard<'_, HashMap<ConnectionId, Arc<AtomicBool>>> {
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
    /// Unblocks the accept loop so that it sees `stopping`.
    fn wake(&self) {
        let _ = UnixStream::connect(&self.socket);
    }
    /// Waits up to [`SHUTDOWN_DRAIN`] for running jobs to end.
    fn drain(&self, include_offline: bool) {
        let deadline = Instant::now() + SHUTDOWN_DRAIN;
        while ((include_offline && self.jobs.load(Ordering::SeqCst) > 0)
            || self.live_jobs.load(Ordering::SeqCst) > 0)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
    }
    fn close(&self, conn: ConnectionId, closed: &AtomicBool) {
        let gone = {
            let mut state = self.state();
            closed.store(true, Ordering::SeqCst);
            state.disconnect(conn)
        };
        if gone.released.contains(&LeaseKind::Transport) {
            self.engine_gone();
        }
    }
    /// The engine owner went away: replace a frozen "playing" frame with an idle one, unless
    /// some engine still owns the telemetry region.
    fn engine_gone(&self) {
        let _ = publish_idle_if_unowned(&self.telemetry_path);
    }
    fn live_epoch(
        &self,
        conn: ConnectionId,
        client_id: u64,
        lease_epoch: u64,
    ) -> Result<live::Epoch> {
        let state = self.state();
        if state.client_of(conn) != Some(client_id)
            || state.transport_lease_holder() != Some(client_id)
        {
            return Err(DaemonError::LeaseRequired {
                lease: LeaseKind::Transport,
            }
            .into());
        }
        if state.transport_epoch() != lease_epoch {
            return Err(FenceError::StaleLeaseEpoch {
                active: state.transport_epoch(),
                received: lease_epoch,
            }
            .into());
        }
        Ok(live::Epoch {
            client_id,
            lease_epoch,
            generation: crate::live_process::next_generation()?,
        })
    }
    fn connection(self: Arc<Self>, stream: UnixStream) {
        let conn = self.next_connection.fetch_add(1, Ordering::Relaxed);
        let closed = Arc::new(AtomicBool::new(false));
        let Ok(mut writer) = stream.try_clone() else {
            return;
        };
        self.connections().insert(conn, closed.clone());
        // Requests are handled in order on a second thread so that a closed connection is
        // noticed (and its leases released) even while a long worker job is running.
        let (tx, rx) = mpsc::channel::<Result<DaemonRequest, String>>();
        let handler = {
            let service = self.clone();
            let closed = closed.clone();
            thread::spawn(move || {
                for request in rx {
                    let response = match request {
                        Ok(request) => match service.handle(conn, &closed, request) {
                            Some(response) => response,
                            None => break,
                        },
                        Err(message) => DaemonResponse::Error {
                            code: ErrorCode::Request.as_str().into(),
                            message,
                        },
                    };
                    let stopping = matches!(response, DaemonResponse::ShuttingDown { .. });
                    let sent = send(&mut writer, &response);
                    if stopping {
                        service.wake();
                    }
                    if sent.is_err() {
                        break;
                    }
                }
            })
        };
        let mut reader = BufReader::new(stream);
        let mut upgrade = None;
        while let Ok(Some(frame)) = read_frame(&mut reader) {
            let request = serde_json::from_slice(&frame).map_err(|e| e.to_string());
            if let Ok(DaemonRequest::LaunchLive {
                client_id,
                lease_epoch,
            }) = request
            {
                // The next read belongs to the worker. Reject pipelined bytes,
                // including any that read_frame buffered past the request.
                if reader.buffer().is_empty() {
                    upgrade = Some((client_id, lease_epoch));
                }
                break;
            }
            if tx.send(request).is_err() {
                break;
            }
        }
        if upgrade.is_none() {
            self.close(conn, &closed);
        }
        drop(tx);
        let handled = handler.join();
        if let Some((client_id, lease_epoch)) = upgrade {
            // Drain preceding requests before validating the fence. No other
            // connection can release this lease. Reap before granting it anew.
            let _live = JobGuard::new(&self.live_jobs);
            if handled.is_ok()
                && !self.stopping.load(Ordering::SeqCst)
                && let Some(_owner) = self.owner.upgrade()
            {
                let stream = reader.get_mut();
                let launch = self
                    .live_epoch(conn, client_id, lease_epoch)
                    .and_then(|epoch| {
                        let program = std::env::current_exe()?.with_file_name("mz");
                        let child =
                            crate::live_process::Supervisor::spawn(&program, epoch, stream)?;
                        Ok((epoch, child))
                    });
                match launch {
                    Ok((epoch, child)) => {
                        if send(stream, &DaemonResponse::LiveStarted(epoch)).is_ok() {
                            child.run(stream, || {
                                self.stopping.load(Ordering::SeqCst)
                                    || closed.load(Ordering::SeqCst)
                            });
                        }
                    }
                    Err(error) => {
                        let _ = send(stream, &error_response(error));
                    }
                }
            }
            self.close(conn, &closed);
        }
        self.connections().remove(&conn);
    }
}

/// How many pieces the daemon keeps a compile session for; the least recently compiled one
/// is dropped beyond that.
pub const COMPILE_SESSIONS: usize = 8;

/// Variables whose value changes where `use "std/..."` and `use "packs/..."` resolve.
const COMPILE_ENVIRONMENT: [&str; 4] = ["MZ_STD_DIR", "XDG_DATA_HOME", "XDG_CACHE_HOME", "HOME"];

/// One long-lived [`CompileSession`] per piece the daemon's clients compile (DESIGN 29). The
/// daemon serves one project, but a project may hold several pieces; each keeps its own
/// session because a session drops the memo of files its last compile did not load.
#[derive(Default)]
struct CompileSessions {
    /// Least recently used first.
    entries: Mutex<Vec<(PathBuf, Arc<Mutex<CompileSession>>)>>,
}
impl CompileSessions {
    fn entries(&self) -> MutexGuard<'_, Vec<(PathBuf, Arc<Mutex<CompileSession>>)>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn targets(&self) -> Vec<PathBuf> {
        self.entries()
            .iter()
            .map(|(target, _)| target.clone())
            .collect()
    }
    fn session(&self, target: &Path) -> Arc<Mutex<CompileSession>> {
        let mut entries = self.entries();
        let entry = match entries.iter().position(|(t, _)| t == target) {
            Some(i) => entries.remove(i),
            None => (target.to_owned(), Arc::default()),
        };
        let session = entry.1.clone();
        entries.push(entry);
        if entries.len() > COMPILE_SESSIONS {
            entries.remove(0);
        }
        session
    }
    fn forget(&self, target: &Path) {
        self.entries().retain(|(t, _)| t != target);
    }
    /// Compiles `path` (relative to the client's working directory) inside `root` through its
    /// session. Library modules resolve with the daemon's environment, so a client whose
    /// resolution settings differ is refused rather than given other modules than its own.
    fn compile(&self, root: &Path, path: &str, context: &JobContext) -> DaemonResponse {
        let refuse = |code: ErrorCode, message: String| DaemonResponse::Error {
            code: code.as_str().into(),
            message,
        };
        let differing: Vec<&str> = COMPILE_ENVIRONMENT
            .into_iter()
            .filter(|name| {
                let client = context.env.iter().find(|(n, _)| n == name);
                let daemon = std::env::var_os(name);
                client.map(|(_, v)| std::ffi::OsStr::new(v)) != daemon.as_deref()
            })
            .collect();
        if !differing.is_empty() {
            return refuse(
                ErrorCode::CompileEnvironment,
                format!(
                    "daemon uses a different {} than this client to resolve library modules",
                    differing.join(", ")
                ),
            );
        }
        let target = Path::new(&context.cwd).join(path);
        let target = match target.canonicalize() {
            Ok(target) => target,
            Err(e) => return refuse(ErrorCode::Request, format!("{}: {e}", target.display())),
        };
        if !target.starts_with(root) {
            return refuse(
                ErrorCode::Request,
                format!(
                    "{} is outside the project {} this daemon serves",
                    target.display(),
                    root.display()
                ),
            );
        }
        let session = self.session(&target);
        let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
        let compiled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session.compile_target(&target)
        }));
        let compiled = match compiled {
            Ok(compiled) => compiled,
            Err(payload) => {
                drop(session);
                self.forget(&target);
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                return refuse(ErrorCode::CompilePanicked, message);
            }
        };
        let report = session.last_report();
        let recompiled = RecompileSummary {
            reparsed_files: report.reparsed_files.clone(),
            analysis_recomputed: report
                .analysis_recomputed
                .iter()
                .map(|d| format!("{}: {} {}", d.file, d.kind, d.name))
                .collect(),
            patches_recomputed: report
                .patches_recomputed
                .iter()
                .map(|p| format!("{}: {}", p.file, p.name))
                .collect(),
            part_bodies_recomputed: report
                .part_bodies_recomputed
                .iter()
                .map(|b| format!("{}: {} in {}", b.file, b.part, b.place))
                .collect(),
            dropped_files: report.dropped_files.clone(),
        };
        let (ok, diagnostics, source_digest) = match compiled {
            Ok(ws) => (
                true,
                ws.warnings.clone(),
                Some(crate::attach::source_digest(&ws)),
            ),
            Err(errors) => (false, errors, None),
        };
        DaemonResponse::Compiled(CompileOutcome {
            target: target.to_string_lossy().into_owned(),
            ok,
            diagnostics,
            source_digest,
            recompiled,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame exceeds {FRAME_LIMIT} bytes or is not newline-terminated")]
    Malformed,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub(crate) fn read_frame(
    stream: &mut BufReader<UnixStream>,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut frame = Vec::new();
    let n = stream
        .take(FRAME_LIMIT as u64 + 1)
        .read_until(b'\n', &mut frame)?;
    if n == 0 {
        return Ok(None);
    }
    if n > FRAME_LIMIT || frame.last() != Some(&b'\n') {
        return Err(FrameError::Malformed);
    }
    Ok(Some(frame))
}
pub(crate) fn send(stream: &mut UnixStream, msg: &impl serde::Serialize) -> Result<(), FrameError> {
    let mut bytes = serde_json::to_vec(msg)?;
    if bytes.len() >= FRAME_LIMIT {
        return Err(FrameError::Malformed);
    }
    bytes.push(b'\n');
    Ok(stream.write_all(&bytes)?)
}

pub struct DaemonServer {
    listener: UnixListener,
    socket: PathBuf,
    service: Arc<Service>,
    _lock: Arc<File>,
}
impl DaemonServer {
    /// Binds `socket` for the project at `root`.
    ///
    /// Ownership rule: the daemon that holds the exclusive lock on `<socket>.lock` owns the
    /// socket path. A second daemon gets `BindError::AlreadyRunning`; the lock holder removes
    /// a socket left behind by a daemon that died. The runtime directory is created (0700) if
    /// missing. The telemetry region is never held: see `crate::shm`.
    pub fn bind(root: &Path, socket: &Path, pool: SupervisedWorkerPool) -> Result<Self> {
        let dir = socket.parent().unwrap_or(Path::new("."));
        ensure_runtime_dir(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(socket.with_extension("lock"))?;
        match lock.try_lock() {
            Ok(()) => {
                // The lock holder's pid, so that `mz daemon stop` can signal a daemon that
                // cannot take a `Shutdown` request.
                lock.set_len(0)?;
                writeln!(&lock, "{}", std::process::id())?;
            }
            Err(TryLockError::WouldBlock) => {
                return Err(BindError::AlreadyRunning {
                    socket: socket.to_owned(),
                }
                .into());
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let lock = Arc::new(lock);
        let state = DaemonState::open(root)?;
        let root = state.root().to_owned();
        match fs::symlink_metadata(socket) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(socket)?,
            Ok(_) => {
                return Err(BindError::NotASocket {
                    path: socket.to_owned(),
                }
                .into());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let listener = UnixListener::bind(socket)?;
        fs::set_permissions(socket, Permissions::from_mode(0o600))?;
        let telemetry_path = dir.join("telemetry.shm");
        publish_idle_if_unowned(&telemetry_path)?;
        Ok(Self {
            listener,
            socket: socket.to_owned(),
            service: Arc::new(Service {
                owner: Arc::downgrade(&lock),
                root,
                socket: socket.to_owned(),
                state: Mutex::new(state),
                pool,
                compiles: CompileSessions::default(),
                telemetry_path,
                next_connection: AtomicU64::new(1),
                stopping: AtomicBool::new(false),
                jobs: AtomicU32::new(0),
                live_jobs: AtomicU32::new(0),
                connections: Mutex::new(HashMap::new()),
            }),
            _lock: lock,
        })
    }
    pub fn socket(&self) -> &Path {
        &self.socket
    }
    pub fn worker_crash_count(&self) -> u64 {
        self.service.pool.worker_crash_count()
    }
    /// `(edit, transport)` lease holders.
    pub fn lease_holders(&self) -> (Option<u64>, Option<u64>) {
        let state = self.service.state();
        (state.edit_lease_holder(), state.transport_lease_holder())
    }
    pub fn serve_connection(&self) -> io::Result<thread::JoinHandle<()>> {
        let (stream, _) = self.listener.accept()?;
        let service = self.service.clone();
        thread::Builder::new().spawn(move || service.connection(stream))
    }
    /// Serves until a `Shutdown` request, then waits for running jobs to end.
    pub fn serve(&self) -> io::Result<()> {
        loop {
            if self.service.stopping.load(Ordering::SeqCst) {
                self.service.drain(true);
                return Ok(());
            }
            match self.serve_connection() {
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
    /// Serves on a background thread until the returned handle is shut down or dropped.
    pub fn spawn(self) -> io::Result<DaemonHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let socket = self.socket.clone();
        let service = self.service.clone();
        let thread = {
            let stop = stop.clone();
            thread::Builder::new().spawn(move || {
                while let Ok((stream, _)) = self.listener.accept() {
                    if stop.load(Ordering::SeqCst) || self.service.stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let service = self.service.clone();
                    let _ = thread::Builder::new().spawn(move || service.connection(stream));
                }
                drop(self);
            })?
        };
        Ok(DaemonHandle {
            stop,
            socket,
            service,
            thread: Some(thread),
        })
    }
}
impl Drop for DaemonServer {
    fn drop(&mut self) {
        // Direct serve_connection callers and the background accept loop
        // can both drop the listener while its client threads are alive.
        self.service.stopping.store(true, Ordering::SeqCst);
        // Finish any collaboration write that passed the locked stop check.
        drop(self.service.state());
        self.service.drain(false);
        let _ = fs::remove_file(&self.socket);
    }
}

/// A daemon serving on a background thread (see `DaemonServer::spawn`).
pub struct DaemonHandle {
    stop: Arc<AtomicBool>,
    socket: PathBuf,
    service: Arc<Service>,
    thread: Option<thread::JoinHandle<()>>,
}
impl DaemonHandle {
    pub fn socket(&self) -> &Path {
        &self.socket
    }
    pub fn worker_crash_count(&self) -> u64 {
        self.service.pool.worker_crash_count()
    }
    /// `(edit, transport)` lease holders.
    pub fn lease_holders(&self) -> (Option<u64>, Option<u64>) {
        let state = self.service.state();
        (state.edit_lease_holder(), state.transport_lease_holder())
    }
    /// Canonical pieces the daemon keeps a compile session for, least recently used first.
    pub fn compile_session_targets(&self) -> Vec<PathBuf> {
        self.service.compiles.targets()
    }
    /// Fence accepted sessions and stop live playback before rebinding.
    /// Already running offline jobs finish on their own threads.
    pub fn shutdown(mut self) {
        self.stop_now();
    }
    fn stop_now(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.service.stopping.store(true, Ordering::SeqCst);
            self.stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.socket);
            let _ = thread.join();
        }
    }
}
impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.stop_now();
    }
}
