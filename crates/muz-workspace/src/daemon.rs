use crate::{CollaborationStore, SupervisedWorkerPool, TelemetryShmWriter};
use anyhow::{Result, ensure};
use muz_proto::*;
use muz_types::FencedCommand;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const FRAME_LIMIT: usize = 16 * 1024 * 1024;

pub struct DaemonState {
    pub transport_lease_holder: Option<u64>,
    pub edit_lease_holder: Option<u64>,
    pub lease_epoch: u64,
    pub revision: u64,
    retired_ops: VecDeque<(u64, u64)>,
    store: CollaborationStore,
}
impl DaemonState {
    pub fn open(root: &Path) -> Result<Self> {
        let store = CollaborationStore::open(root)?;
        Ok(Self {
            revision: store.revision()?,
            store,
            transport_lease_holder: None,
            edit_lease_holder: None,
            lease_epoch: SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64,
            retired_ops: VecDeque::new(),
        })
    }
    fn grant(&mut self) -> DaemonResponse {
        DaemonResponse::LeaseGranted {
            lease_epoch: self.lease_epoch,
            revision: self.revision,
        }
    }
    fn fenced(
        &mut self,
        fence: FencedCommand,
        action: impl FnOnce(&mut Self) -> Result<DaemonResponse>,
    ) -> Result<DaemonResponse> {
        let retired: Vec<_> = self
            .retired_ops
            .iter()
            .filter(|(id, _)| *id == fence.client_id)
            .map(|(_, op)| *op)
            .collect();
        let verdict = validate_fenced_command(fence, self.lease_epoch, self.revision, &retired)?;
        if verdict == FenceVerdict::IdempotentDuplicateIgnored {
            return Ok(DaemonResponse::FenceOutcome(verdict));
        }
        if let Some(holder_client_id) = self.edit_lease_holder.filter(|id| *id != fence.client_id) {
            return Err(FenceError::ActiveAgentLease { holder_client_id }.into());
        }
        let response = action(self)?;
        if self.retired_ops.len() == 1024 {
            self.retired_ops.pop_front();
        }
        self.retired_ops.push_back((fence.client_id, fence.op_id));
        Ok(response)
    }
    fn collaboration(&mut self, request: DaemonRequest) -> Result<DaemonResponse> {
        use DaemonRequest::*;
        self.revision = self.store.revision()?;
        let accepted = DaemonResponse::FenceOutcome(FenceVerdict::Accepted);
        Ok(match request {
            Ping => DaemonResponse::Pong {
                revision: self.revision,
                lease_epoch: self.lease_epoch,
            },
            AcquireTransportLease { client_id } => {
                if self.transport_lease_holder != Some(client_id) {
                    self.lease_epoch += 1;
                    self.transport_lease_holder = Some(client_id);
                }
                self.grant()
            }
            AcquireEditLease { client_id } => {
                if let Some(holder_client_id) = self.edit_lease_holder.filter(|h| *h != client_id) {
                    return Err(FenceError::ActiveAgentLease { holder_client_id }.into());
                }
                if self.edit_lease_holder.is_none() {
                    self.lease_epoch += 1;
                    self.edit_lease_holder = Some(client_id);
                }
                self.grant()
            }
            ReleaseEditLease {
                client_id,
                lease_epoch,
            } => {
                ensure!(
                    lease_epoch == self.lease_epoch,
                    FenceError::StaleLeaseEpoch {
                        active: self.lease_epoch,
                        received: lease_epoch
                    }
                );
                ensure!(self.edit_lease_holder == Some(client_id), "lease.required");
                self.edit_lease_holder = None;
                self.lease_epoch += 1;
                DaemonResponse::LeaseReleased {
                    revision: self.revision,
                }
            }
            StageChange { fence, change } => self.fenced(fence, |s| {
                ensure!(
                    change.base_revision == s.revision,
                    FenceError::StaleRevision {
                        current: s.revision,
                        received: change.base_revision
                    }
                );
                s.store.stage_change(&change)?;
                Ok(accepted)
            })?,
            ApplyChange { fence, change_ulid } => self.fenced(fence, |s| {
                s.revision = s.store.apply_staged_change(
                    &change_ulid,
                    fence.client_id,
                    s.edit_lease_holder,
                )?;
                Ok(accepted)
            })?,
            RebaseChanges {
                fence,
                new_tree_digest,
            } => self.fenced(fence, |s| {
                let (rebased_ulids, conflicted_ulids) = s.store.rebase_changes(&new_tree_digest)?;
                Ok(DaemonResponse::RebaseCompleted {
                    rebased_ulids,
                    conflicted_ulids,
                })
            })?,
            RecordNote { note } => {
                self.store.write_note(&note)?;
                accepted
            }
            RecordRequest { request } => {
                self.store.write_request(&request)?;
                accepted
            }
            RecordAnswer { answer } => {
                self.store.write_answer(&answer)?;
                accepted
            }
            ListCollaborationRecords => self.store.snapshot()?,
            _ => anyhow::bail!("daemon.request"),
        })
    }
}
fn error(err: anyhow::Error) -> DaemonResponse {
    let code = match err.downcast_ref::<FenceError>() {
        Some(FenceError::StaleRevision { .. }) => "fence.stale_revision",
        Some(FenceError::StaleLeaseEpoch { .. }) => "fence.stale_lease_epoch",
        Some(FenceError::ActiveAgentLease { .. }) => "fence.active_agent_lease",
        Some(FenceError::DirtySourceTreeMismatch) => "fence.dirty_source_tree_mismatch",
        None => "daemon.request",
    };
    DaemonResponse::Error {
        code: code.into(),
        message: err.to_string(),
    }
}
struct Service {
    root: PathBuf,
    state: Mutex<DaemonState>,
    pool: SupervisedWorkerPool,
}
impl Service {
    fn handle(&self, request: DaemonRequest) -> DaemonResponse {
        match &request {
            DaemonRequest::CheckTarget { .. }
            | DaemonRequest::RunGates { .. }
            | DaemonRequest::RenderTarget { .. }
            | DaemonRequest::ScanPlugins { .. } => self.pool.execute(&self.root, &request),
            _ => self
                .state
                .lock()
                .unwrap()
                .collaboration(request)
                .unwrap_or_else(error),
        }
    }
    fn connection(&self, stream: UnixStream) -> Result<()> {
        let mut reader = BufReader::new(stream);
        while let Some(request) = receive(&mut reader)? {
            send(reader.get_mut(), &self.handle(request))?;
        }
        Ok(())
    }
}

fn receive<T: serde::de::DeserializeOwned>(
    stream: &mut BufReader<UnixStream>,
) -> Result<Option<T>> {
    let mut frame = Vec::new();
    let n = stream
        .take(FRAME_LIMIT as u64 + 1)
        .read_until(b'\n', &mut frame)?;
    if n == 0 {
        return Ok(None);
    }
    ensure!(
        n <= FRAME_LIMIT && frame.last() == Some(&b'\n'),
        "daemon.frame"
    );
    Ok(Some(serde_json::from_slice(&frame)?))
}
fn send(stream: &mut UnixStream, msg: &impl serde::Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(msg)?;
    ensure!(bytes.len() < FRAME_LIMIT, "daemon.frame");
    bytes.push(b'\n');
    Ok(stream.write_all(&bytes)?)
}
pub struct DaemonServer {
    listener: UnixListener,
    socket: PathBuf,
    service: Arc<Service>,
    telemetry: TelemetryShmWriter,
    _lock: File,
}
impl DaemonServer {
    pub fn bind(root: &Path, socket: &Path, pool: SupervisedWorkerPool) -> Result<Self> {
        let dir = socket.parent().unwrap_or(Path::new("."));
        if !dir.as_os_str().is_empty() {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)?;
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(socket.with_extension("lock"))?;
        lock.try_lock()?;
        let root = root.canonicalize()?;
        let state = Mutex::new(DaemonState::open(&root)?);
        let telemetry = TelemetryShmWriter::create(&dir.join("telemetry.shm"))?;
        if fs::symlink_metadata(socket).is_ok_and(|m| m.file_type().is_socket()) {
            match UnixStream::connect(socket) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(socket)?,
                _ => return Err(io::Error::from(io::ErrorKind::AddrInUse).into()),
            }
        }
        let listener = UnixListener::bind(socket)?;
        fs::set_permissions(socket, Permissions::from_mode(0o600))?;
        Ok(Self {
            listener,
            socket: socket.to_owned(),
            service: Arc::new(Service { root, state, pool }),
            telemetry,
            _lock: lock,
        })
    }
    pub fn telemetry(&mut self) -> &mut TelemetryShmWriter {
        &mut self.telemetry
    }
    pub fn worker_crash_count(&self) -> u64 {
        self.service.pool.worker_crash_count()
    }
    pub fn serve_connection(&self) -> io::Result<thread::JoinHandle<()>> {
        let (stream, _) = self.listener.accept()?;
        let service = self.service.clone();
        thread::Builder::new().spawn(move || {
            let _ = service.connection(stream);
        })
    }
    pub fn serve(&self) -> io::Result<()> {
        loop {
            self.serve_connection()?;
        }
    }
}
impl Drop for DaemonServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}
pub struct DaemonClient(BufReader<UnixStream>);
impl DaemonClient {
    pub fn connect(socket: &Path) -> io::Result<Self> {
        Ok(Self(BufReader::new(UnixStream::connect(socket)?)))
    }
    pub fn request(&mut self, request: &DaemonRequest) -> Result<DaemonResponse> {
        send(self.0.get_mut(), request)?;
        receive(&mut self.0)?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof).into())
    }
}
