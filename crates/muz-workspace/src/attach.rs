//! Daemon attach for one-shot commands (DESIGN 22).
//!
//! `mz apply`, `mz render`, `mz check --audio`, `mz stems` and `mz devices inspect` run through
//! a running `mz-daemon` when it serves the project, and in their own process otherwise
//! ([`DaemonMode::Auto`]). [`DaemonMode::Require`] (`--daemon`) makes the absence of a daemon an
//! error; [`DaemonMode::Forbid`] (`--no-daemon`) never uses one.
//!
//! A render through the daemon is the same `muz-render` request the command would run
//! in-process, executed by a supervised worker with the client's working directory and
//! environment ([`JobContext`]). The worker writes the captured audio into a directory the
//! client created; the client reads it back into a [`RenderOutput`] and carries on exactly as
//! after an in-process render. The worker refuses to render sources other than the ones the
//! client compiled ([`source_digest`]).
use crate::{
    ClientConfig, ClientError, ErrorCode, Session,
    client::{DaemonInfo, probe},
    daemon_socket_path, generate_ulid,
};
use muz_graph::StereoBuffer;
use muz_proto::{
    CompileOutcome, DaemonRequest, DaemonResponse, JobCache, JobContext, JobExactness, JobOnly,
    JobScope, JobSelection, JobVocalFallback, JobWarning, PluginInspection, RenderFailure,
    RenderJob, RenderedCaptures,
};
use muz_render::{
    Checkpoints, Exactness, RenderOnly, RenderOutput, RenderRequest, RenderScope, RenderWarning,
    SectionMode, Selection, StemCaching, VocalFallback, VocalPolicy,
};
use muz_score::CompiledWorkspace;
use muz_types::DiagCode;
use muz_types::GateMetric;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt, fs,
    io::{self, BufReader, BufWriter, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    time::Duration,
};

/// How long attaching waits for a daemon to answer `Hello`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether a command may, must or must not run through the daemon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DaemonMode {
    /// In this process (`--no-daemon`, and library callers that do not ask).
    #[default]
    Forbid,
    /// Through the daemon when one serves the project, in this process otherwise.
    Auto,
    /// Through the daemon; its absence is [`AttachError::NotRunning`] (`--daemon`).
    Require,
}

/// A [`DaemonMode`] and the socket to look for the daemon on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DaemonChoice {
    pub mode: DaemonMode,
    /// `None`: `$XDG_RUNTIME_DIR/mz/daemon.sock`.
    pub socket: Option<PathBuf>,
}
impl DaemonChoice {
    pub fn new(mode: DaemonMode) -> Self {
        Self { mode, socket: None }
    }
    pub fn socket(&self) -> PathBuf {
        self.socket
            .clone()
            .unwrap_or_else(|| daemon_socket_path(None))
    }
}

/// What a command needs the daemon to serve.
#[derive(Clone, Copy, Debug)]
pub enum AttachScope<'a> {
    /// A render of this `.mz` file: the daemon's root must contain it.
    Render(&'a Path),
    /// Edits to the collaboration store at this root: the daemon must serve exactly it.
    Edit(&'a Path),
    /// Work that belongs to no project (inspecting a plugin): any daemon serves it.
    Any,
}

/// Why a command could not run where it was asked to.
#[derive(Debug)]
pub enum AttachError {
    /// `--daemon`, and no daemon listens on the socket.
    NotRunning { socket: PathBuf },
    /// `--daemon`, and the daemon on the socket serves another project.
    OtherProject {
        socket: PathBuf,
        daemon_root: PathBuf,
        wanted: PathBuf,
    },
    /// `--no-daemon` on an edit while a daemon serves the project: applying around it would
    /// bypass its edit lease.
    LeaseBypass { root: PathBuf, socket: PathBuf },
    /// `--daemon` for work that only runs in-process (`what`).
    InProcessOnly { what: &'static str },
    /// The daemon read other sources than the ones this process compiled.
    SourcesChanged { path: String, detail: String },
    /// Talking to the daemon failed, or a worker job failed outside the render pipeline.
    Client(ClientError),
    /// A capture file could not be created or read.
    Capture { path: PathBuf, error: io::Error },
    /// This process's working directory cannot be handed to a worker.
    WorkingDirectory(io::Error),
    /// No daemon ran and starting one failed: the runtime directory, the log or the program.
    Spawn { program: PathBuf, error: io::Error },
    /// A daemon was started but did not answer on `socket` within `waited`.
    SpawnedNotReady {
        program: PathBuf,
        socket: PathBuf,
        waited: Duration,
        /// How it ended, when it exited.
        exit: Option<String>,
        /// The end of its log.
        log_tail: String,
    },
}
impl AttachError {
    pub fn code(&self) -> DiagCode {
        match self {
            Self::NotRunning { .. } => DiagCode::E0540,
            Self::OtherProject { .. } => DiagCode::E0541,
            Self::LeaseBypass { .. } => DiagCode::E0542,
            Self::InProcessOnly { .. } => DiagCode::E0543,
            Self::SourcesChanged { .. } => DiagCode::E0544,
            Self::Client(_) => DiagCode::E0545,
            Self::Capture { .. } => DiagCode::E0546,
            Self::WorkingDirectory(_) => DiagCode::E0547,
            Self::Spawn { .. } => DiagCode::E0548,
            Self::SpawnedNotReady { .. } => DiagCode::E0549,
        }
    }
}
impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning { socket } => write!(
                f,
                "`--daemon` requires a running daemon; none is listening on `{}`",
                socket.display()
            ),
            Self::OtherProject {
                socket,
                daemon_root,
                wanted,
            } => write!(
                f,
                "daemon on `{}` serves `{}`, not `{}`",
                socket.display(),
                daemon_root.display(),
                wanted.display()
            ),
            Self::LeaseBypass { root, socket } => write!(
                f,
                "daemon on `{}` serves `{}`; applying with `--no-daemon` would bypass its edit lease",
                socket.display(),
                root.display()
            ),
            Self::InProcessOnly { what } => write!(f, "{what} runs in this process only"),
            Self::SourcesChanged { path, detail } => {
                write!(
                    f,
                    "the daemon's worker compiled other sources for `{path}` than this process \
                     (a file changed during the render, or the daemon resolves library modules \
                     elsewhere): {detail}"
                )
            }
            Self::Client(error) => write!(f, "daemon: {error}"),
            Self::Capture { path, error } => {
                write!(f, "daemon render capture `{}`: {error}", path.display())
            }
            Self::WorkingDirectory(error) => {
                write!(f, "cannot send working directory to daemon: {error}")
            }
            Self::Spawn { program, error } => {
                write!(f, "could not start `{}`: {error}", program.display())
            }
            Self::SpawnedNotReady {
                program,
                socket,
                waited,
                exit,
                log_tail,
            } => {
                write!(
                    f,
                    "{} did not answer on {} within {waited:?}",
                    program.display(),
                    socket.display()
                )?;
                if let Some(exit) = exit {
                    write!(f, "; it {exit}")?;
                }
                if !log_tail.is_empty() {
                    write!(f, "\n{log_tail}")?;
                }
                Ok(())
            }
        }
    }
}
impl std::error::Error for AttachError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Client(error) => Some(error),
            Self::Capture { error, .. }
            | Self::WorkingDirectory(error)
            | Self::Spawn { error, .. } => Some(error),
            _ => None,
        }
    }
}
impl From<ClientError> for AttachError {
    fn from(error: ClientError) -> Self {
        Self::Client(error)
    }
}

fn absolute(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_owned())
}

/// Connects to the daemon for `scope` as `choice` says: `Ok(None)` means run in-process.
/// `label` names this client to others (`mz apply (pid 4242)`).
pub fn attach(
    choice: &DaemonChoice,
    scope: AttachScope<'_>,
    label: &str,
) -> Result<Option<Session>, AttachError> {
    let socket = choice.socket();
    if choice.mode == DaemonMode::Forbid {
        // Leases live in the daemon: editing its project around it would ignore them.
        if let AttachScope::Edit(root) = scope
            && let Ok(Some(info)) = probe(&socket, PROBE_TIMEOUT)
            && absolute(root) == info.root
        {
            return Err(AttachError::LeaseBypass {
                root: info.root,
                socket,
            });
        }
        return Ok(None);
    }
    let required = choice.mode == DaemonMode::Require;
    let Some(info) = probe(&socket, PROBE_TIMEOUT)? else {
        return if required {
            Err(AttachError::NotRunning { socket })
        } else {
            Ok(None)
        };
    };
    let (serves, wanted) = match scope {
        AttachScope::Render(path) => {
            let path = absolute(path);
            (path.starts_with(&info.root), path)
        }
        AttachScope::Edit(root) => {
            let root = absolute(root);
            (root == info.root, root)
        }
        AttachScope::Any => (true, info.root.clone()),
    };
    if !serves {
        return if required {
            Err(AttachError::OtherProject {
                socket,
                daemon_root: info.root,
                wanted,
            })
        } else {
            Ok(None)
        };
    }
    let config = ClientConfig {
        label: Some(label.to_owned()),
        ..ClientConfig::new(socket)
    };
    Ok(Some(Session::connect(&info.root, config)?))
}

/// How a long-lived client (`mz desk`) starts `mz-daemon` when none is running.
#[derive(Clone, Debug)]
pub struct DaemonSpawn {
    /// The daemon program; `args` come first, then the project root and the socket.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// How long a started daemon has to answer.
    pub ready_timeout: Duration,
}
impl DaemonSpawn {
    /// `$MZ_DAEMON` when set, else `mz-daemon` next to this executable, else `mz-daemon` on
    /// `PATH`.
    pub fn locate() -> Self {
        let program = std::env::var_os("MZ_DAEMON")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let exe = std::env::current_exe().ok()?;
                let sibling = exe.parent()?.join("mz-daemon");
                sibling.is_file().then_some(sibling)
            })
            .unwrap_or_else(|| PathBuf::from("mz-daemon"));
        Self::program(program)
    }
    pub fn program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            ready_timeout: SPAWN_READY_TIMEOUT,
        }
    }
}

/// How long a started daemon has to answer by default.
pub const SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// A session with the daemon that serves a project.
#[derive(Debug)]
pub struct Attached {
    pub session: Session,
    /// The process id of the daemon this call started, when it started one.
    pub spawned: Option<u32>,
}

/// Connects to the daemon serving `root` on `socket`, starting one with `spawn` when nothing
/// listens there. A daemon that serves another project is [`AttachError::OtherProject`]: a
/// socket has one daemon, and it is not replaced. The runtime directory is created (0700) as
/// needed; the started daemon leaves this process's session, writes its output to
/// `<socket>.log`, and keeps running after this process exits.
pub fn attach_or_spawn(
    root: &Path,
    socket: &Path,
    spawn: &DaemonSpawn,
    label: &str,
) -> Result<Attached, AttachError> {
    let root = absolute(root);
    let config = ClientConfig {
        label: Some(label.to_owned()),
        ..ClientConfig::new(socket)
    };
    let serving = |info: DaemonInfo| -> Result<Session, AttachError> {
        if info.root != root {
            return Err(AttachError::OtherProject {
                socket: socket.to_owned(),
                daemon_root: info.root,
                wanted: root.clone(),
            });
        }
        Ok(Session::connect(&root, config.clone())?)
    };
    if let Some(info) = probe(socket, PROBE_TIMEOUT)? {
        return Ok(Attached {
            session: serving(info)?,
            spawned: None,
        });
    }
    let failed = |error: io::Error| AttachError::Spawn {
        program: spawn.program.clone(),
        error,
    };
    let dir = socket.parent().unwrap_or(Path::new("."));
    crate::shm::ensure_runtime_dir(dir)
        .map_err(|e| failed(io::Error::new(e.kind(), format!("{}: {e}", dir.display()))))?;
    let log_path = socket.with_extension("log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(|e| {
            failed(io::Error::new(
                e.kind(),
                format!("{}: {e}", log_path.display()),
            ))
        })?;
    let log_start = log.metadata().map_or(0, |m| m.len());
    let mut command = std::process::Command::new(&spawn.program);
    command
        .args(&spawn.args)
        .arg(&root)
        .arg(socket)
        .current_dir(&root)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().map_err(failed)?)
        .stderr(log);
    // SAFETY: `setsid` is async-signal-safe; the daemon leaves this terminal's session, so
    // a Ctrl-C meant for this process does not stop it.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(failed)?;
    let pid = child.id();
    // Reaped in the background, so a daemon that exits never lingers as a zombie.
    let (exited_tx, exited) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("mz-daemon-reaper".into())
        .spawn(move || {
            let _ = exited_tx.send(child.wait());
        })
        .map_err(failed)?;
    let started = std::time::Instant::now();
    let mut exit = None;
    loop {
        if let Some(info) = probe(socket, PROBE_TIMEOUT)? {
            // A daemon that won a race with ours (ours then exits "already serves") is as good.
            return Ok(Attached {
                session: serving(info)?,
                spawned: exit.is_none().then_some(pid),
            });
        }
        if exit.is_none()
            && let Ok(status) = exited.try_recv()
        {
            exit = Some(match status {
                Ok(status) => format!("exited ({status})"),
                Err(e) => format!("could not be waited for ({e})"),
            });
            // One more probe for a daemon that won the race, then give up.
            continue;
        }
        if exit.is_some() || started.elapsed() >= spawn.ready_timeout {
            let log_tail = fs::read(&log_path)
                .map(|bytes| {
                    let bytes = &bytes[(log_start as usize).min(bytes.len())..];
                    let bytes = &bytes[bytes.len().saturating_sub(2048)..];
                    String::from_utf8_lossy(bytes).trim_end().to_owned()
                })
                .unwrap_or_default();
            return Err(AttachError::SpawnedNotReady {
                program: spawn.program.clone(),
                socket: socket.to_owned(),
                waited: started.elapsed(),
                exit,
                log_tail,
            });
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Environment variables a worker job takes from its client: the XDG base directories, `HOME`,
/// `PATH` and every `MZ_*` variable (pack, cache, plugin and vocal settings).
pub fn is_forwarded_var(name: &str) -> bool {
    matches!(
        name,
        "HOME" | "PATH" | "XDG_DATA_HOME" | "XDG_CACHE_HOME" | "XDG_CONFIG_HOME"
    ) || name.starts_with("MZ_")
}

/// This process's working directory and forwarded environment.
pub fn current_job_context() -> io::Result<JobContext> {
    let cwd = std::env::current_dir()?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "working directory is not UTF-8")
        })?
        .to_owned();
    let env = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| is_forwarded_var(name))
        .collect();
    Ok(JobContext { cwd, env })
}

/// The context a worker job runs in, for the jobs that carry one.
pub fn job_context(request: &DaemonRequest) -> Option<&JobContext> {
    match request {
        DaemonRequest::Render(job) => Some(&job.context),
        DaemonRequest::InspectPlugin { context, .. } | DaemonRequest::Compile { context, .. } => {
            Some(context)
        }
        _ => None,
    }
}

/// Moves a worker into its client's working directory.
pub(crate) fn enter_job_context(context: &JobContext) -> io::Result<()> {
    if !context.cwd.is_empty() && std::env::current_dir()? != Path::new(&context.cwd) {
        std::env::set_current_dir(&context.cwd)?;
    }
    Ok(())
}

/// Digest of every source file a compile read, by path.
pub fn source_digest(ws: &CompiledWorkspace) -> String {
    let mut hash = Sha256::new();
    for (path, text) in &ws.source.files {
        for bytes in [path.as_os_str().as_bytes(), text.as_bytes()] {
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
    }
    format!("{:x}", hash.finalize())
}

fn job_selection(selection: &Selection) -> JobSelection {
    match selection {
        Selection::None => JobSelection::None,
        Selection::All => JobSelection::All,
        Selection::Only(ids) => JobSelection::Only(ids.iter().cloned().collect()),
    }
}
fn selection(job: &JobSelection) -> Selection {
    match job {
        JobSelection::None => Selection::None,
        JobSelection::All => Selection::All,
        JobSelection::Only(ids) => Selection::Only(ids.iter().cloned().collect()),
    }
}
fn job_cache(dir: Option<&Path>, default: bool) -> JobCache {
    match dir {
        Some(dir) => JobCache::Dir(absolute(dir).to_string_lossy().into_owned()),
        None if default => JobCache::Default,
        None => JobCache::Off,
    }
}
fn mode(preview: bool) -> SectionMode {
    if preview {
        SectionMode::Preview
    } else {
        SectionMode::Exact
    }
}

/// The render job for `request` on `ws`, writing into `capture_dir`.
pub fn render_job(
    ws: &CompiledWorkspace,
    tail_s: Option<f64>,
    vocals: VocalPolicy,
    request: &RenderRequest,
    capture_dir: &Path,
    context: JobContext,
) -> RenderJob {
    let scope = match &request.scope {
        RenderScope::Full => JobScope::Full,
        RenderScope::Section { id, mode } => JobScope::Section {
            id: id.clone(),
            preview: *mode == SectionMode::Preview,
        },
        RenderScope::Span { frames, mode } => JobScope::Span {
            start_frame: frames.start,
            end_frame: frames.end,
            preview: *mode == SectionMode::Preview,
        },
    };
    let checkpoints = match &request.checkpoints {
        Checkpoints::Default => job_cache(None, true),
        Checkpoints::Dir(dir) => job_cache(Some(dir), true),
        Checkpoints::Off => job_cache(None, false),
    };
    let stem_cache = match &request.stem_cache {
        StemCaching::Default => job_cache(None, true),
        StemCaching::Dir(dir) => job_cache(Some(dir), true),
        StemCaching::Off => job_cache(None, false),
    };
    let only = match &request.only {
        RenderOnly::Everything => JobOnly::Everything,
        RenderOnly::Tracks(ids) => JobOnly::Tracks(ids.iter().cloned().collect()),
        RenderOnly::Captures => JobOnly::Captures,
    };
    RenderJob {
        analysis: None,
        path: ws.source.target_path.to_string_lossy().into_owned(),
        source_digest: source_digest(ws),
        tail_s,
        vocal_fresh: vocals.fresh,
        vocal_preview: vocals.preview,
        vocal_fallback: match vocals.fallback {
            VocalFallback::Error => JobVocalFallback::Error,
            VocalFallback::AllowBuiltin => JobVocalFallback::AllowBuiltin,
            VocalFallback::ForceBuiltin => JobVocalFallback::ForceBuiltin,
        },
        scope,
        only,
        stems: job_selection(&request.stems),
        buses: job_selection(&request.buses),
        nodes: request.nodes.clone(),
        checkpoints,
        receipt: request.receipt,
        overrides: request.overrides.clone(),
        fresh_stem_cache: request.fresh_stem_cache,
        stem_cache,
        capture_dir: capture_dir.to_string_lossy().into_owned(),
        context,
        sample_rate: muz_render::DEFAULT_SAMPLE_RATE,
    }
}

/// The vocal policy a render job asks for.
pub(crate) fn vocal_policy(job: &RenderJob) -> VocalPolicy {
    VocalPolicy {
        fresh: job.vocal_fresh,
        preview: job.vocal_preview,
        fallback: match job.vocal_fallback {
            JobVocalFallback::Error => VocalFallback::Error,
            JobVocalFallback::AllowBuiltin => VocalFallback::AllowBuiltin,
            JobVocalFallback::ForceBuiltin => VocalFallback::ForceBuiltin,
        },
    }
}

/// The render request a render job carries (inverse of [`render_job`]).
pub(crate) fn render_request(job: &RenderJob) -> RenderRequest {
    let mut request = match &job.scope {
        JobScope::Full => RenderRequest::full(),
        JobScope::Section { id, preview } => RenderRequest::section(id.clone(), mode(*preview)),
        JobScope::Span {
            start_frame,
            end_frame,
            preview,
        } => RenderRequest {
            scope: RenderScope::Span {
                frames: *start_frame..*end_frame,
                mode: mode(*preview),
            },
            ..RenderRequest::full()
        },
    };
    request.only = match &job.only {
        JobOnly::Everything => RenderOnly::Everything,
        JobOnly::Tracks(ids) => RenderOnly::Tracks(ids.iter().cloned().collect()),
        JobOnly::Captures => RenderOnly::Captures,
    };
    request.stems = selection(&job.stems);
    request.buses = selection(&job.buses);
    request.nodes = job.nodes.clone();
    request.checkpoints = match &job.checkpoints {
        JobCache::Default => Checkpoints::Default,
        JobCache::Dir(dir) => Checkpoints::Dir(dir.into()),
        JobCache::Off => Checkpoints::Off,
    };
    request.receipt = job.receipt;
    request.overrides.clone_from(&job.overrides);
    request.fresh_stem_cache = job.fresh_stem_cache;
    request.stem_cache = match &job.stem_cache {
        JobCache::Default => StemCaching::Default,
        JobCache::Dir(dir) => StemCaching::Dir(dir.into()),
        JobCache::Off => StemCaching::Off,
    };
    request
}

pub(crate) fn job_warning(warning: &RenderWarning) -> JobWarning {
    let d = warning.to_diagnostic();
    JobWarning {
        code: d.code,
        message: d.message,
        source: (!d.file.is_empty()).then_some((d.file, d.span)),
    }
}

const CAPTURE_MAGIC: &[u8; 8] = b"MZCAP001";

/// Writes one stereo capture: magic, frame count, then the left and the right channel as
/// little-endian `f32`, so the reader gets the exact samples back.
pub(crate) fn write_capture(path: &Path, (left, right): &StereoBuffer) -> io::Result<()> {
    if left.len() != right.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "channels differ in length",
        ));
    }
    let mut out = BufWriter::new(fs::File::create_new(path)?);
    out.write_all(CAPTURE_MAGIC)?;
    out.write_all(&(left.len() as u64).to_le_bytes())?;
    for sample in left.iter().chain(right) {
        out.write_all(&sample.to_le_bytes())?;
    }
    out.into_inner()
        .map_err(io::IntoInnerError::into_error)?
        .sync_all()
}

fn read_capture(path: &Path) -> io::Result<StereoBuffer> {
    let file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut input = BufReader::new(file);
    let mut header = [0u8; 16];
    input.read_exact(&mut header)?;
    let invalid = |what| io::Error::new(io::ErrorKind::InvalidData, what);
    if &header[..8] != CAPTURE_MAGIC {
        return Err(invalid("not a capture file"));
    }
    let frames = u64::from_le_bytes(header[8..].try_into().unwrap());
    if size != 16 + frames * 8 {
        return Err(invalid("capture file has the wrong length"));
    }
    let mut channel = || -> io::Result<Vec<f32>> {
        let mut bytes = vec![0u8; frames as usize * 4];
        input.read_exact(&mut bytes)?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect())
    };
    let left = channel()?;
    let right = channel()?;
    Ok((left, right))
}

/// Writes every buffer of `output` into `dir`; returns the job's answer.
pub(crate) fn write_captures(
    dir: &Path,
    output: &RenderOutput,
    warnings: Vec<JobWarning>,
    analysis: Option<Vec<muz_types::GateMetric>>,
) -> io::Result<RenderedCaptures> {
    let write = |name: String, buffer: &StereoBuffer| -> io::Result<String> {
        let path = dir.join(name);
        write_capture(&path, buffer)?;
        Ok(path.to_string_lossy().into_owned())
    };
    let named = |kind: &str, buffers: &BTreeMap<String, StereoBuffer>| {
        buffers
            .iter()
            .enumerate()
            .map(|(i, (id, buffer))| Ok((id.clone(), write(format!("{kind}-{i}.f32"), buffer)?)))
            .collect::<io::Result<Vec<_>>>()
    };
    let result = match analysis {
        Some(rows) => muz_proto::RenderedResult::Metrics(rows),
        None => muz_proto::RenderedResult::Master(write("master.f32".into(), &output.master)?),
    };
    Ok(RenderedCaptures {
        receipt: output.receipt.clone(),
        result,
        section: output.section.clone(),
        start_frame: output.start_frame,
        end_frame: output.end_frame,
        tail_frames: output.tail_frames,
        exactness: match output.exactness {
            Exactness::Exact { from_checkpoint } => JobExactness::Exact { from_checkpoint },
            Exactness::Preview { from_frame } => JobExactness::Preview { from_frame },
        },
        checkpoints_written: output.checkpoints_written as u64,
        warnings,
        lost_events: output.lost_events.clone(),
        stems: named("stem", &output.stems)?,
        buses: named("bus", &output.buses)?,
        nodes: output
            .nodes
            .iter()
            .enumerate()
            .map(|(i, (node, buffer))| Ok((*node, write(format!("node-{i}.f32"), buffer)?)))
            .collect::<io::Result<Vec<_>>>()?,
    })
}

/// A private directory for one job's captures, removed with everything in it when dropped.
/// It lives under `$XDG_CACHE_HOME/mz/daemon-captures/`, on disk rather than in the runtime
/// directory: a long piece's stems take gigabytes.
pub struct CaptureDir(PathBuf);
impl CaptureDir {
    pub fn create() -> io::Result<Self> {
        let base = crate::xdg_cache_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("mz"))
            .join("daemon-captures");
        fs::create_dir_all(&base)?;
        let dir = base.join(generate_ulid());
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
    fn load(&self, path: &str) -> Result<StereoBuffer, AttachError> {
        let path = Path::new(path);
        let capture = |error| AttachError::Capture {
            path: path.to_owned(),
            error,
        };
        if path.parent() != Some(self.0.as_path()) {
            return Err(capture(io::Error::new(
                io::ErrorKind::InvalidData,
                "outside the job's capture directory",
            )));
        }
        read_capture(path).map_err(capture)
    }
}
impl Drop for CaptureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A render the daemon ran: the output, as an in-process render returns it (its `warnings` are
/// empty), and the pipeline's warnings, prepare warnings first.
#[derive(Debug)]
pub struct DaemonRender {
    pub metrics: Vec<muz_types::GateMetric>,
    pub output: RenderOutput,
    pub warnings: Vec<JobWarning>,
}

/// Why a render through the daemon produced no output.
#[derive(Debug)]
pub enum DaemonRenderError {
    /// The render pipeline refused, as it would have in-process.
    Failed(Box<RenderFailure>),
    Attach(AttachError),
    /// The watcher of [`render_watched`] stopped the render; the daemon stopped its worker.
    Cancelled,
}
impl DaemonRenderError {
    /// The diagnostic code: the render error's or the attach error's.
    pub fn code(&self) -> DiagCode {
        match self {
            Self::Failed(failure) => failure.code,
            Self::Attach(error) => error.code(),
            Self::Cancelled => DiagCode::E0545,
        }
    }
    /// The failure as an unplaced diagnostic.
    pub fn to_diagnostic(&self) -> muz_types::Diagnostic {
        muz_types::Diagnostic::unplaced(self.code(), self.to_string())
    }
    /// The `render.non_finite` failed-check row for a check of `section`, like
    /// `RenderError::as_failed_check`.
    pub fn as_failed_check(&self, section: Option<&str>) -> Option<GateMetric> {
        let Self::Failed(failure) = self else {
            return None;
        };
        let mut metric = failure.failed_check.clone()?;
        metric.section = section.map(str::to_owned);
        Some(metric)
    }
}
impl fmt::Display for DaemonRenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(failure) => f.write_str(&failure.message),
            Self::Attach(error) => error.fmt(f),
            Self::Cancelled => f.write_str("render cancelled"),
        }
    }
}
impl std::error::Error for DaemonRenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Failed(_) | Self::Cancelled => None,
            Self::Attach(error) => error.source(),
        }
    }
}
impl From<AttachError> for DaemonRenderError {
    fn from(error: AttachError) -> Self {
        Self::Attach(error)
    }
}

/// The file in a render job's capture directory where the worker publishes its progress.
///
/// It is a telemetry region (`muz_workspace::shm`) with the worker as its writer: `playing`
/// is 1 while the render runs, `current_frame` is the timeline frame reached and
/// `current_tick` the frame where the render ends at the latest (range end plus the longest
/// tail).
pub const RENDER_PROGRESS_FILE: &str = "progress.shm";

/// How often [`render_watched`] reads the worker's progress.
const PROGRESS_POLL: Duration = Duration::from_millis(25);

/// One read of a daemon render's progress region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaemonRenderProgress {
    pub progress: muz_render::RenderProgress,
    /// The worker still owns the region. `false` while the last frame says it is rendering
    /// means the worker died mid-render.
    pub worker_alive: bool,
}

/// Reads the progress a render worker publishes in `capture_dir` ([`RENDER_PROGRESS_FILE`]).
/// `Ok(None)` before the worker published anything.
pub fn read_render_progress(capture_dir: &Path) -> io::Result<Option<DaemonRenderProgress>> {
    let reader = match crate::TelemetryShmReader::open(&capture_dir.join(RENDER_PROGRESS_FILE)) {
        Ok(reader) => reader,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let read = match reader.read() {
        Ok(read) => read,
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(None),
        Err(e) => return Err(e),
    };
    let frame = read.snapshot();
    Ok(Some(DaemonRenderProgress {
        progress: muz_render::RenderProgress {
            prepass: frame.playing == 2,
            frame: frame.current_frame,
            last_frame: frame.current_tick.max(0) as u64,
        },
        worker_alive: matches!(read, crate::TelemetryRead::Live(_)),
    }))
}

/// Runs `request` on `ws` (with `tail_s` and `vocals` as the in-process render would apply
/// them) at `sample_rate` in the daemon's worker and reads the captures back, reading the
/// worker's progress while it runs and handing each read to `watch`. When `watch` returns `false` the render is cancelled: the connection is closed, the daemon
/// stops the worker, and the result is [`DaemonRenderError::Cancelled`].
pub fn render_watched(
    session: &mut Session,
    ws: &CompiledWorkspace,
    tail_s: Option<f64>,
    vocals: VocalPolicy,
    request: &RenderRequest,
    sample_rate: u32,
    watch: &(dyn Fn(Option<DaemonRenderProgress>) -> bool + Sync),
) -> Result<DaemonRender, DaemonRenderError> {
    render_job_watched(
        session,
        ws,
        tail_s,
        vocals,
        request,
        sample_rate,
        None,
        watch,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn render_job_watched(
    session: &mut Session,
    ws: &CompiledWorkspace,
    tail_s: Option<f64>,
    vocals: VocalPolicy,
    request: &RenderRequest,
    sample_rate: u32,
    analysis: Option<muz_proto::JobAnalysis>,
    watch: &(dyn Fn(Option<DaemonRenderProgress>) -> bool + Sync),
) -> Result<DaemonRender, DaemonRenderError> {
    let captures = CaptureDir::create().map_err(|error| AttachError::Capture {
        path: crate::xdg_cache_dir().unwrap_or_default(),
        error,
    })?;
    let context = current_job_context().map_err(AttachError::WorkingDirectory)?;
    let measuring = analysis.is_some();
    let job = RenderJob {
        analysis,
        sample_rate,
        ..render_job(ws, tail_s, vocals, request, captures.path(), context)
    };
    let path = job.path.clone();
    let interrupt = session.interrupter().map_err(AttachError::Client)?;
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let done = std::sync::atomic::AtomicBool::new(false);
    let answer = std::thread::scope(|scope| {
        scope.spawn(|| {
            use std::sync::atomic::Ordering::SeqCst;
            while !done.load(SeqCst) {
                let progress = read_render_progress(captures.path()).ok().flatten();
                if !watch(progress) {
                    cancelled.store(true, SeqCst);
                    if let Some(interrupt) = &interrupt {
                        interrupt.interrupt();
                    }
                    return;
                }
                std::thread::sleep(PROGRESS_POLL);
            }
        });
        let answer = session.request(&DaemonRequest::Render(job));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        answer
    });
    if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(DaemonRenderError::Cancelled);
    }
    let rendered = match answer {
        Ok(DaemonResponse::Rendered(rendered))
            if matches!(&rendered.result, muz_proto::RenderedResult::Metrics(_)) == measuring =>
        {
            rendered
        }
        Ok(DaemonResponse::RenderFailed(failure)) => {
            return Err(DaemonRenderError::Failed(Box::new(failure)));
        }
        Ok(other) => {
            return Err(
                AttachError::Client(ClientError::UnexpectedResponse(Box::new(other))).into(),
            );
        }
        Err(ClientError::Daemon {
            code: ErrorCode::SourcesChanged,
            message,
        }) => {
            return Err(AttachError::SourcesChanged {
                path,
                detail: message,
            }
            .into());
        }
        Err(error) => return Err(AttachError::Client(error).into()),
    };
    Ok(read_captures(&captures, rendered)?)
}

/// Reads back what [`write_captures`] wrote and answered.
fn read_captures(
    captures: &CaptureDir,
    rendered: RenderedCaptures,
) -> Result<DaemonRender, AttachError> {
    let named = |pairs: &[(String, String)]| {
        pairs
            .iter()
            .map(|(id, path)| Ok((id.clone(), captures.load(path)?)))
            .collect::<Result<BTreeMap<_, _>, AttachError>>()
    };
    let (master, metrics) = match rendered.result {
        muz_proto::RenderedResult::Metrics(rows) => (Default::default(), rows),
        muz_proto::RenderedResult::Master(path) => (captures.load(&path)?, Vec::new()),
    };
    let output = RenderOutput {
        receipt: rendered.receipt,
        section: rendered.section,
        master,
        stems: named(&rendered.stems)?,
        buses: named(&rendered.buses)?,
        nodes: rendered
            .nodes
            .iter()
            .map(|(node, path)| Ok((*node, captures.load(path)?)))
            .collect::<Result<_, AttachError>>()?,
        start_frame: rendered.start_frame,
        end_frame: rendered.end_frame,
        tail_frames: rendered.tail_frames,
        exactness: match rendered.exactness {
            JobExactness::Exact { from_checkpoint } => Exactness::Exact { from_checkpoint },
            JobExactness::Preview { from_frame } => Exactness::Preview { from_frame },
        },
        checkpoints_written: rendered.checkpoints_written as usize,
        warnings: Vec::new(),
        lost_events: rendered.lost_events,
    };
    Ok(DaemonRender {
        metrics,
        output,
        warnings: rendered.warnings,
    })
}

/// Loads the external plugin `reference` (an alias, or a path relative to this process's
/// working directory) in the daemon's worker and lists its parameters. Resolution and loading
/// failures are `ClientError::Daemon` with `ErrorCode::PluginResolve` / `PluginInspect`.
pub fn inspect_plugin(
    session: &mut Session,
    reference: &str,
) -> Result<PluginInspection, AttachError> {
    let context = current_job_context().map_err(AttachError::WorkingDirectory)?;
    match session.request(&DaemonRequest::InspectPlugin {
        reference: reference.to_owned(),
        context,
    })? {
        DaemonResponse::PluginInspected(inspection) => Ok(inspection),
        other => Err(ClientError::UnexpectedResponse(Box::new(other)).into()),
    }
}

/// Compiles `path` through the daemon's compile session for it: a recompile after an edit
/// reuses what the edit did not touch. Compile errors are an outcome (`ok == false`), not an
/// `Err`.
pub fn compile(session: &mut Session, path: &Path) -> Result<CompileOutcome, AttachError> {
    let context = current_job_context().map_err(AttachError::WorkingDirectory)?;
    match session.request(&DaemonRequest::Compile {
        path: path.to_string_lossy().into_owned(),
        context,
    })? {
        DaemonResponse::Compiled(outcome) => Ok(outcome),
        other => Err(ClientError::UnexpectedResponse(Box::new(other)).into()),
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "W_attach_tests.rs"]
mod W_attach_tests;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "W_attach_session_tests.rs"]
mod W_attach_session_tests;

#[test]
fn checkpoint_location_survives_the_worker_reply() {
    let warning = RenderWarning::Checkpoint {
        issue: muz_graph::CheckpointIssue {
            path: PathBuf::new(),
            kind: muz_graph::CheckpointIssueKind::NotCheckpointable {
                node: muz_types::NodeId(7),
            },
        },
        owner: Some("bus `room`, device `room.insert`".into()),
        source: Some((
            "mixer.mz".into(),
            muz_types::ByteSpan { start: 40, end: 69 },
        )),
    };
    let bytes = serde_json::to_vec(&job_warning(&warning)).unwrap();
    let reply: JobWarning = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply.to_diagnostic(), warning.to_diagnostic());
}

/// The desk decides from these whether it may save a daemon's render.
#[test]
fn lost_events_survive_the_worker_reply() {
    let captures = CaptureDir::create().unwrap();
    let output = RenderOutput {
        receipt: None,
        section: None,
        master: Default::default(),
        stems: Default::default(),
        buses: Default::default(),
        nodes: Default::default(),
        start_frame: 0,
        end_frame: 0,
        tail_frames: 0,
        exactness: Exactness::Exact {
            from_checkpoint: None,
        },
        checkpoints_written: 0,
        warnings: Vec::new(),
        lost_events: [(muz_types::NodeId(7), 5)].into(),
    };
    let reply = write_captures(captures.path(), &output, Vec::new(), None).unwrap();
    let reply = serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
    let read = read_captures(&captures, reply).unwrap();
    assert_eq!(read.output.lost_events, output.lost_events);
}
