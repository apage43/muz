//! Client side of `mz-daemon`.
//!
//! [`Session::attach`] connects to the daemon if one is running for the project and otherwise
//! falls back to running the same collaboration state machine ([`DaemonState`]) in-process,
//! recording why in [`Session::fallback`]. Both backends speak `muz_proto::DaemonRequest` /
//! `DaemonResponse`, so callers use one API.
//!
//! Retries: requests that are safe to repeat are retried on a fresh connection after a
//! transport failure or timeout. Fenced commands carry an op id that stays the same across
//! retries, and the session's client id stays the same across reconnects, so the daemon
//! answers a retry of an op it already applied with `IdempotentDuplicateIgnored` instead of
//! applying it twice. Each session numbers its ops from a random start, and the daemon refuses
//! (`fence.op_id_reused`) an op id that arrives again with a different command. A dropped connection loses its leases; fenced helpers re-acquire the
//! edit lease before retrying.
use crate::{
    daemon::{ConnectionId, DaemonState, ErrorCode, FrameError, LeaseKind, read_frame, send},
    daemon_socket_path,
    shm::{TelemetryRead, TelemetryShmReader, telemetry_shm_path},
};
use muz_proto::*;
use muz_types::FencedCommand;
use std::{
    hash::{BuildHasher, Hasher},
    io::{self, BufReader},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Worker jobs: the daemon's worker timeout (300 s) plus a margin.
pub const DEFAULT_JOB_TIMEOUT: Duration = Duration::from_secs(330);
/// `Render` jobs: the daemon's render-job limit plus a margin.
pub const DEFAULT_RENDER_TIMEOUT: Duration =
    Duration::from_secs(crate::worker::DEFAULT_RENDER_JOB_TIMEOUT.as_secs() + 30);
const IN_PROCESS_CONNECTION: ConnectionId = 0;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("no daemon is listening on `{}`", socket.display())]
    NotRunning { socket: PathBuf },
    /// `daemon` is `None` when the daemon could not even parse `Hello` (an older daemon).
    #[error("daemon on `{}` speaks protocol {daemon:?}; client speaks {client}", socket.display())]
    ProtocolMismatch {
        socket: PathBuf,
        daemon: Option<u32>,
        client: u32,
    },
    #[error("daemon serves `{}`, not `{}`", daemon_root.display(), requested_root.display())]
    WrongRoot {
        daemon_root: PathBuf,
        requested_root: PathBuf,
    },
    #[error("daemon did not respond within {0:?}")]
    Timeout(Duration),
    #[error("daemon closed the connection")]
    Disconnected,
    #[error("{code}: {message}")]
    Daemon { code: ErrorCode, message: String },
    #[error("unexpected daemon response {0:?}")]
    UnexpectedResponse(Box<DaemonResponse>),
    /// Renders, checks and plugin scans run only in the daemon's supervised workers.
    #[error("{request} requires a running daemon")]
    RequiresDaemon { request: &'static str },
    #[error(transparent)]
    Frame(FrameError),
    #[error(transparent)]
    Io(#[from] io::Error),
}
impl ClientError {
    /// The daemon's error code, for `ClientError::Daemon`.
    pub fn code(&self) -> Option<&ErrorCode> {
        match self {
            Self::Daemon { code, .. } => Some(code),
            _ => None,
        }
    }
    /// The connection is unusable (and its leases are gone); the request may not have run.
    pub fn is_transport(&self) -> bool {
        matches!(
            self,
            Self::Timeout(_) | Self::Disconnected | Self::Frame(_) | Self::Io(_)
        )
    }
    fn from_frame(err: FrameError, timeout: Duration) -> Self {
        match err {
            FrameError::Io(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Self::Timeout(timeout)
            }
            FrameError::Io(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Self::Disconnected
            }
            other => Self::Frame(other),
        }
    }
}
fn daemon_error(response: DaemonResponse) -> Result<DaemonResponse, ClientError> {
    match response {
        DaemonResponse::Error { code, message } => Err(ClientError::Daemon {
            code: ErrorCode::parse(&code),
            message,
        }),
        other => Ok(other),
    }
}

/// One raw connection to the daemon: frames requests and responses, nothing more.
pub struct DaemonClient {
    reader: BufReader<UnixStream>,
}
impl DaemonClient {
    pub fn connect(socket: &Path) -> io::Result<Self> {
        Ok(Self {
            reader: BufReader::new(UnixStream::connect(socket)?),
        })
    }
    /// Connects; a missing socket (or a socket path through a non-directory) or one nobody
    /// listens on (left by a daemon that died) is `ClientError::NotRunning`.
    pub fn connect_if_running(socket: &Path) -> Result<Self, ClientError> {
        match UnixStream::connect(socket) {
            Ok(stream) => Ok(Self {
                reader: BufReader::new(stream),
            }),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Err(ClientError::NotRunning {
                    socket: socket.to_owned(),
                })
            }
            Err(e) => Err(e.into()),
        }
    }
    /// Sends one request and waits up to `timeout` for its response. A daemon `Error`
    /// response is returned as `Ok`; see [`Self::call_checked`].
    pub fn call(
        &mut self,
        request: &DaemonRequest,
        timeout: Duration,
    ) -> Result<DaemonResponse, ClientError> {
        let stream = self.reader.get_mut();
        stream.set_write_timeout(Some(timeout))?;
        stream.set_read_timeout(Some(timeout))?;
        send(stream, request).map_err(|e| ClientError::from_frame(e, timeout))?;
        let frame = read_frame(&mut self.reader)
            .map_err(|e| ClientError::from_frame(e, timeout))?
            .ok_or(ClientError::Disconnected)?;
        serde_json::from_slice(&frame).map_err(|e| ClientError::Frame(e.into()))
    }
    /// Like [`Self::call`], with a daemon `Error` response turned into `ClientError::Daemon`.
    pub fn call_checked(
        &mut self,
        request: &DaemonRequest,
        timeout: Duration,
    ) -> Result<DaemonResponse, ClientError> {
        daemon_error(self.call(request, timeout)?)
    }
    /// [`Self::call`] with the default request timeout.
    pub fn request(&mut self, request: &DaemonRequest) -> anyhow::Result<DaemonResponse> {
        Ok(self.call(request, DEFAULT_REQUEST_TIMEOUT)?)
    }
}

/// Closes a session's connection from another thread, so a request blocked on it returns at
/// once and the daemon stops the job that request started (see [`Session::interrupter`]).
#[derive(Debug)]
pub struct SessionInterrupt(UnixStream);
impl SessionInterrupt {
    pub fn interrupt(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub socket: PathBuf,
    /// Control requests (leases, collaboration records).
    pub request_timeout: Duration,
    /// Checks, gate runs, plugin scans and `RenderTarget` renders.
    pub job_timeout: Duration,
    /// `Render` jobs.
    pub render_timeout: Duration,
    /// Extra attempts after a transport failure, for requests that are safe to repeat.
    pub retries: u32,
    /// Stable identity of this client; `None` picks a random one per session.
    pub client_id: Option<u64>,
    /// Who this client is (`mz apply (pid 4242)`); the daemon names it to clients its leases
    /// refuse.
    pub label: Option<String>,
}
impl ClientConfig {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            job_timeout: DEFAULT_JOB_TIMEOUT,
            render_timeout: DEFAULT_RENDER_TIMEOUT,
            retries: 2,
            client_id: None,
            label: None,
        }
    }
}
impl Default for ClientConfig {
    /// The per-user socket `$XDG_RUNTIME_DIR/mz/daemon.sock`.
    fn default() -> Self {
        Self::new(daemon_socket_path(None))
    }
}

/// Why a session runs in-process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// Nothing listens on the socket (missing, or left by a daemon that died).
    NotRunning,
    /// The daemon on the socket serves a different project.
    OtherRoot { daemon_root: PathBuf },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub kind: LeaseKind,
    pub epoch: u64,
}

/// Result of a fenced command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fenced<T> {
    Applied(T),
    /// The daemon had already applied this op id (an earlier attempt succeeded).
    DuplicateIgnored,
}

/// `(rebased_ulids, conflicted_ulids)` of a rebase.
pub type Rebased = (Vec<String>, Vec<String>);

#[derive(Clone, Debug, PartialEq)]
pub struct CollaborationRecords {
    pub notes: Vec<NoteRecord>,
    pub requests: Vec<RequestRecord>,
    pub answers: Vec<AnswerRecord>,
    pub changes: Vec<ChangeRecord>,
}

/// What a running daemon said about itself in `Welcome`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonInfo {
    pub root: PathBuf,
    pub protocol: u32,
    /// The daemon's process id.
    pub pid: u32,
    pub revision: u64,
    pub lease_epoch: u64,
}

enum Backend {
    Daemon(Option<DaemonClient>),
    InProcess(Box<DaemonState>),
}

pub struct Session {
    backend: Backend,
    config: ClientConfig,
    client_id: u64,
    root: PathBuf,
    fallback: Option<Fallback>,
    revision: u64,
    edit: Option<Lease>,
    transport: Option<Lease>,
    next_op: u64,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("daemon", &self.is_daemon())
            .field("client_id", &self.client_id)
            .field("root", &self.root)
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

pub(crate) fn random_u64() -> u64 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u128(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    hasher.finish()
}

/// Op ids start at a random point per session. The daemon remembers applied `(client_id,
/// op_id)` pairs, so two sessions that share a configured client id (successive runs of one
/// tool) must never number their commands alike.
fn first_op_id() -> u64 {
    (random_u64() >> 1).max(1)
}

fn hello(
    conn: &mut DaemonClient,
    socket: &Path,
    client_id: u64,
    label: Option<String>,
    timeout: Duration,
) -> Result<DaemonInfo, ClientError> {
    let request = DaemonRequest::Hello {
        client_id,
        protocol: DAEMON_PROTOCOL_VERSION,
        label,
    };
    let mismatch = |daemon| ClientError::ProtocolMismatch {
        socket: socket.to_owned(),
        daemon,
        client: DAEMON_PROTOCOL_VERSION,
    };
    match conn.call(&request, timeout) {
        Ok(DaemonResponse::Welcome {
            protocol,
            pid,
            lease_epoch,
            revision,
            root,
            ..
        }) => {
            if protocol != DAEMON_PROTOCOL_VERSION {
                return Err(mismatch(Some(protocol)));
            }
            Ok(DaemonInfo {
                root: root.into(),
                protocol,
                pid,
                revision,
                lease_epoch,
            })
        }
        Ok(DaemonResponse::Error { code, message }) => match ErrorCode::parse(&code) {
            ErrorCode::Protocol => Err(mismatch(None)),
            // A daemon that does not know `Hello` cannot parse it.
            ErrorCode::Request if message.contains("Hello") => Err(mismatch(None)),
            code => Err(ClientError::Daemon { code, message }),
        },
        Ok(other) => Err(ClientError::UnexpectedResponse(Box::new(other))),
        // Older daemons drop the connection on a request they cannot parse.
        Err(ClientError::Disconnected) => Err(mismatch(None)),
        Err(e) => Err(e),
    }
}

/// Asks the daemon on `socket`, if any, what it serves. `Ok(None)` when none is running.
pub fn probe(socket: &Path, timeout: Duration) -> Result<Option<DaemonInfo>, ClientError> {
    let mut conn = match DaemonClient::connect_if_running(socket) {
        Ok(conn) => conn,
        Err(ClientError::NotRunning { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    hello(&mut conn, socket, random_u64(), None, timeout).map(Some)
}

/// Reads the telemetry region in `runtime_dir` (default `$XDG_RUNTIME_DIR/mz`).
/// `ErrorKind::NotFound` when nothing has ever published there.
pub fn read_telemetry(runtime_dir: Option<&Path>) -> io::Result<TelemetryRead> {
    TelemetryShmReader::open(&telemetry_shm_path(runtime_dir))?.read()
}

fn request_name(request: &DaemonRequest) -> &'static str {
    match request {
        DaemonRequest::CheckTarget { .. } => "CheckTarget",
        DaemonRequest::RunGates { .. } => "RunGates",
        DaemonRequest::RenderTarget { .. } => "RenderTarget",
        DaemonRequest::ScanPlugins { .. } => "ScanPlugins",
        DaemonRequest::Render(_) => "Render",
        DaemonRequest::InspectPlugin { .. } => "InspectPlugin",
        DaemonRequest::Compile { .. } => "Compile",
        DaemonRequest::LaunchLive { .. } => "LaunchLive",
        _ => "request",
    }
}

/// Requests whose repetition after an unknown outcome is harmless. Renders are left to the
/// caller: one may still be running in the daemon and writing its output.
fn retry_safe(request: &DaemonRequest) -> bool {
    use DaemonRequest::*;
    matches!(
        request,
        Ping | Hello { .. }
            | CheckTarget { .. }
            | RunGates { .. }
            | ScanPlugins { .. }
            | InspectPlugin { .. }
            | Compile { .. }
            | ListCollaborationRecords
            | RecordNote { .. }
            | RecordRequest { .. }
            | RecordAnswer { .. }
    )
}

impl Session {
    /// The daemon if one is running for `root`, otherwise in-process (see [`Self::fallback`]).
    /// A daemon that speaks another protocol is an error, not a reason to fall back.
    pub fn attach(root: &Path, config: ClientConfig) -> Result<Self, ClientError> {
        match Self::connect(root, config.clone()) {
            Ok(session) => Ok(session),
            Err(ClientError::NotRunning { .. }) => {
                Self::in_process_because(root, config, Some(Fallback::NotRunning))
            }
            Err(ClientError::WrongRoot { daemon_root, .. }) => {
                Self::in_process_because(root, config, Some(Fallback::OtherRoot { daemon_root }))
            }
            Err(e) => Err(e),
        }
    }
    /// The daemon only: `NotRunning` or `WrongRoot` when it cannot serve `root`.
    pub fn connect(root: &Path, config: ClientConfig) -> Result<Self, ClientError> {
        let root = root.canonicalize()?;
        let mut session = Self {
            backend: Backend::Daemon(None),
            client_id: config.client_id.unwrap_or_else(random_u64),
            config,
            root,
            fallback: None,
            revision: 0,
            edit: None,
            transport: None,
            next_op: first_op_id(),
        };
        session.reconnect()?;
        Ok(session)
    }
    /// In-process only, without looking for a daemon.
    pub fn in_process(root: &Path, config: ClientConfig) -> Result<Self, ClientError> {
        Self::in_process_because(root, config, None)
    }
    fn in_process_because(
        root: &Path,
        config: ClientConfig,
        fallback: Option<Fallback>,
    ) -> Result<Self, ClientError> {
        let state = DaemonState::open(root).map_err(local_error)?;
        let mut session = Self {
            root: state.root().to_owned(),
            backend: Backend::InProcess(Box::new(state)),
            client_id: config.client_id.unwrap_or_else(random_u64),
            config,
            fallback,
            revision: 0,
            edit: None,
            transport: None,
            next_op: first_op_id(),
        };
        let request = DaemonRequest::Hello {
            client_id: session.client_id,
            protocol: DAEMON_PROTOCOL_VERSION,
            label: session.config.label.clone(),
        };
        if let DaemonResponse::Welcome { revision, .. } = session.call_once(&request)? {
            session.revision = revision;
        }
        Ok(session)
    }
    pub fn is_daemon(&self) -> bool {
        matches!(self.backend, Backend::Daemon(_))
    }
    pub fn fallback(&self) -> Option<&Fallback> {
        self.fallback.as_ref()
    }
    pub fn client_id(&self) -> u64 {
        self.client_id
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn edit_lease(&self) -> Option<Lease> {
        self.edit
    }
    pub fn transport_lease(&self) -> Option<Lease> {
        self.transport
    }
    /// Opens a fresh connection and binds this session's client id to it. Leases held on a
    /// previous connection are gone.
    fn reconnect(&mut self) -> Result<(), ClientError> {
        let Backend::Daemon(slot) = &mut self.backend else {
            return Ok(());
        };
        *slot = None;
        self.edit = None;
        self.transport = None;
        let socket = &self.config.socket;
        // The daemon notices a closed connection asynchronously; a reconnect can race it.
        let give_up = Instant::now() + Duration::from_secs(2);
        let (conn, info) = loop {
            let mut conn = DaemonClient::connect_if_running(socket)?;
            match hello(
                &mut conn,
                socket,
                self.client_id,
                self.config.label.clone(),
                self.config.request_timeout,
            ) {
                Err(ClientError::Daemon {
                    code: ErrorCode::ClientIdInUse,
                    ..
                }) if Instant::now() < give_up => thread::sleep(Duration::from_millis(10)),
                result => break (conn, result?),
            }
        };
        if info.root != self.root {
            return Err(ClientError::WrongRoot {
                daemon_root: info.root,
                requested_root: self.root.clone(),
            });
        }
        self.revision = info.revision;
        *slot = Some(conn);
        Ok(())
    }
    fn timeout_for(&self, request: &DaemonRequest) -> Duration {
        if matches!(request, DaemonRequest::Render(_)) {
            self.config.render_timeout
        } else if crate::daemon::is_worker_job(request) {
            self.config.job_timeout
        } else {
            self.config.request_timeout
        }
    }
    /// One attempt. A transport failure drops the connection (and with it every lease).
    fn call_once(&mut self, request: &DaemonRequest) -> Result<DaemonResponse, ClientError> {
        let timeout = self.timeout_for(request);
        match &mut self.backend {
            Backend::InProcess(state) => {
                if crate::daemon::is_daemon_only(request) {
                    return Err(ClientError::RequiresDaemon {
                        request: request_name(request),
                    });
                }
                daemon_error(
                    state
                        .handle(IN_PROCESS_CONNECTION, request.clone())
                        .unwrap_or_else(crate::daemon::error_response),
                )
            }
            Backend::Daemon(slot) => {
                if slot.is_none() {
                    self.reconnect()?;
                }
                let Backend::Daemon(Some(conn)) = &mut self.backend else {
                    unreachable!("reconnect fills the connection slot");
                };
                let result = conn.call_checked(request, timeout);
                if result.as_ref().is_err_and(ClientError::is_transport) {
                    self.backend = Backend::Daemon(None);
                    self.edit = None;
                    self.transport = None;
                }
                result
            }
        }
    }
    /// Sends `request`, retrying on a fresh connection after a transport failure when the
    /// request is safe to repeat. Fenced commands go through the typed helpers instead.
    pub fn request(&mut self, request: &DaemonRequest) -> Result<DaemonResponse, ClientError> {
        let mut attempt = 0;
        loop {
            match self.call_once(request) {
                Err(e)
                    if e.is_transport() && retry_safe(request) && attempt < self.config.retries =>
                {
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
    /// A handle that closes this session's current connection from another thread; `None`
    /// in-process. Connects first if the session has no connection. The leases held on the
    /// connection go with it.
    pub fn interrupter(&mut self) -> Result<Option<SessionInterrupt>, ClientError> {
        if matches!(self.backend, Backend::Daemon(None)) {
            self.reconnect()?;
        }
        match &self.backend {
            Backend::Daemon(Some(conn)) => {
                Ok(Some(SessionInterrupt(conn.reader.get_ref().try_clone()?)))
            }
            _ => Ok(None),
        }
    }
    pub fn ping(&mut self) -> Result<(u64, u64), ClientError> {
        match self.request(&DaemonRequest::Ping)? {
            DaemonResponse::Pong {
                revision,
                lease_epoch,
            } => {
                self.revision = revision;
                Ok((revision, lease_epoch))
            }
            other => Err(ClientError::UnexpectedResponse(Box::new(other))),
        }
    }
    fn acquire(&mut self, kind: LeaseKind) -> Result<Lease, ClientError> {
        let client_id = self.client_id;
        let request = match kind {
            LeaseKind::Edit => DaemonRequest::AcquireEditLease { client_id },
            LeaseKind::Transport => DaemonRequest::AcquireTransportLease { client_id },
        };
        // A lost connection loses no lease we did not already lose, so acquiring is retried.
        let mut attempt = 0;
        let response = loop {
            match self.call_once(&request) {
                Err(e) if e.is_transport() && attempt < self.config.retries => attempt += 1,
                result => break result?,
            }
        };
        let DaemonResponse::LeaseGranted {
            lease_epoch,
            revision,
        } = response
        else {
            return Err(ClientError::UnexpectedResponse(Box::new(response)));
        };
        self.revision = revision;
        let lease = Lease {
            kind,
            epoch: lease_epoch,
        };
        match kind {
            LeaseKind::Edit => self.edit = Some(lease),
            LeaseKind::Transport => self.transport = Some(lease),
        }
        Ok(lease)
    }
    fn release(&mut self, kind: LeaseKind) -> Result<(), ClientError> {
        let held = match kind {
            LeaseKind::Edit => self.edit.take(),
            LeaseKind::Transport => self.transport.take(),
        };
        let Some(lease) = held else {
            return Ok(());
        };
        let client_id = self.client_id;
        let request = match kind {
            LeaseKind::Edit => DaemonRequest::ReleaseEditLease {
                client_id,
                lease_epoch: lease.epoch,
            },
            LeaseKind::Transport => DaemonRequest::ReleaseTransportLease {
                client_id,
                lease_epoch: lease.epoch,
            },
        };
        match self.call_once(&request) {
            Ok(_) => Ok(()),
            // The connection is gone, and the daemon released the lease with it.
            Err(e) if e.is_transport() => Ok(()),
            Err(e) => Err(e),
        }
    }
    /// Holds the edit lease until released (fenced helpers otherwise take it per command).
    pub fn acquire_edit_lease(&mut self) -> Result<Lease, ClientError> {
        self.acquire(LeaseKind::Edit)
    }
    pub fn release_edit_lease(&mut self) -> Result<(), ClientError> {
        self.release(LeaseKind::Edit)
    }
    /// The transport lease marks this client as the one running the audio engine.
    pub fn acquire_transport_lease(&mut self) -> Result<Lease, ClientError> {
        self.acquire(LeaseKind::Transport)
    }
    pub fn release_transport_lease(&mut self) -> Result<(), ClientError> {
        self.release(LeaseKind::Transport)
    }
    /// A successful upgrade retires the request codec. Never retry a launch on
    /// a new connection, where this transport fence would no longer be valid.
    pub(crate) fn into_live_channel(mut self) -> anyhow::Result<(live::Epoch, UnixStream)> {
        let lease = self.acquire_transport_lease()?;
        let response = self.call_once(&DaemonRequest::LaunchLive {
            client_id: self.client_id,
            lease_epoch: lease.epoch,
        })?;
        let DaemonResponse::LiveStarted(epoch) = response else {
            anyhow::bail!("expected a live engine");
        };
        anyhow::ensure!(
            epoch.lease_epoch == lease.epoch && epoch.client_id == self.client_id,
            "live engine transport fence changed during startup"
        );
        let Backend::Daemon(Some(conn)) = self.backend else {
            anyhow::bail!("live engine lost the daemon connection");
        };
        anyhow::ensure!(
            conn.reader.buffer().is_empty(),
            "unexpected live handshake bytes"
        );
        Ok((epoch, conn.reader.into_inner()))
    }
    fn next_op_id(&mut self) -> u64 {
        let op = self.next_op;
        self.next_op += 1;
        op
    }
    /// Runs one fenced command under the edit lease, taking the lease for just this command
    /// if the session does not hold it. The op id is fixed before the first attempt, so a
    /// retry after a lost connection can never apply the command twice.
    fn fenced(
        &mut self,
        expected_revision: Option<u64>,
        make: impl Fn(FencedCommand) -> DaemonRequest,
    ) -> Result<DaemonResponse, ClientError> {
        let op_id = self.next_op_id();
        let temporary = self.edit.is_none();
        let mut attempt = 0;
        let result = loop {
            let lease = match self.edit {
                Some(lease) => lease,
                None => match self.acquire(LeaseKind::Edit) {
                    Ok(lease) => lease,
                    Err(e) => break Err(e),
                },
            };
            let fence = FencedCommand {
                client_id: self.client_id,
                lease_epoch: lease.epoch,
                expected_revision: expected_revision.unwrap_or(self.revision),
                op_id,
            };
            match self.call_once(&make(fence)) {
                Err(e) if attempt < self.config.retries && e.is_transport() => attempt += 1,
                Err(ClientError::Daemon {
                    code: ErrorCode::StaleLeaseEpoch | ErrorCode::LeaseRequired,
                    ..
                }) if attempt < self.config.retries => {
                    self.edit = None;
                    attempt += 1;
                }
                result => break result,
            }
        };
        if temporary {
            let released = self.release(LeaseKind::Edit);
            if result.is_ok() {
                released?;
            }
        }
        result
    }
    fn fenced_verdict<T>(
        response: DaemonResponse,
        applied: impl FnOnce(DaemonResponse) -> Result<T, ClientError>,
    ) -> Result<Fenced<T>, ClientError> {
        match response {
            DaemonResponse::FenceOutcome(FenceVerdict::IdempotentDuplicateIgnored) => {
                Ok(Fenced::DuplicateIgnored)
            }
            other => applied(other).map(Fenced::Applied),
        }
    }
    pub fn stage_change(&mut self, change: &ChangeRecord) -> Result<Fenced<()>, ClientError> {
        let response = self.fenced(Some(change.base_revision), |fence| {
            DaemonRequest::StageChange {
                fence,
                change: change.clone(),
            }
        })?;
        Self::fenced_verdict(response, accepted)
    }
    /// Applies a staged change; returns the workspace revision afterwards.
    pub fn apply_change(&mut self, change_ulid: &str) -> Result<u64, ClientError> {
        self.fenced(None, |fence| DaemonRequest::ApplyChange {
            fence,
            change_ulid: change_ulid.to_owned(),
        })
        .and_then(accepted)?;
        Ok(self.ping()?.0)
    }
    pub fn rebase_changes(
        &mut self,
        new_tree_digest: &str,
    ) -> Result<Fenced<Rebased>, ClientError> {
        let response = self.fenced(None, |fence| DaemonRequest::RebaseChanges {
            fence,
            new_tree_digest: new_tree_digest.to_owned(),
        })?;
        Self::fenced_verdict(response, |r| match r {
            DaemonResponse::RebaseCompleted {
                rebased_ulids,
                conflicted_ulids,
            } => Ok((rebased_ulids, conflicted_ulids)),
            other => Err(ClientError::UnexpectedResponse(Box::new(other))),
        })
    }
    pub fn record_note(&mut self, note: &NoteRecord) -> Result<(), ClientError> {
        self.request(&DaemonRequest::RecordNote { note: note.clone() })
            .and_then(accepted)
    }
    pub fn record_request(&mut self, request: &RequestRecord) -> Result<(), ClientError> {
        self.request(&DaemonRequest::RecordRequest {
            request: request.clone(),
        })
        .and_then(accepted)
    }
    pub fn record_answer(&mut self, answer: &AnswerRecord) -> Result<(), ClientError> {
        self.request(&DaemonRequest::RecordAnswer {
            answer: answer.clone(),
        })
        .and_then(accepted)
    }
    pub fn collaboration_records(&mut self) -> Result<CollaborationRecords, ClientError> {
        match self.request(&DaemonRequest::ListCollaborationRecords)? {
            DaemonResponse::CollaborationSnapshot {
                notes,
                requests,
                answers,
                changes,
            } => Ok(CollaborationRecords {
                notes,
                requests,
                answers,
                changes,
            }),
            other => Err(ClientError::UnexpectedResponse(Box::new(other))),
        }
    }
    /// The telemetry region next to the daemon socket.
    pub fn telemetry(&self) -> io::Result<TelemetryRead> {
        read_telemetry(self.config.socket.parent())
    }
}

fn accepted(response: DaemonResponse) -> Result<(), ClientError> {
    match response {
        DaemonResponse::FenceOutcome(_) => Ok(()),
        other => Err(ClientError::UnexpectedResponse(Box::new(other))),
    }
}

fn local_error(err: anyhow::Error) -> ClientError {
    ClientError::Daemon {
        code: ErrorCode::of(&err),
        message: format!("{err:#}"),
    }
}
