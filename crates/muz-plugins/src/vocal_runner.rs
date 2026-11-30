//! Vocal synthesis through a JSON-stdio backend process or the built-in voice,
//! memoized in a bounded LRU keyed by the request digest.

use crate::lru::{DiskLru, default_cache_dir, key_digest};
use crate::vocal_formant;
use muz_proto::{VocalSynthRequest, VocalSynthResponse};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// Environment variable naming the backend command.
pub const VOCAL_BACKEND_ENV: &str = "MZ_VOCAL_BACKEND";
pub const DEFAULT_VOCAL_CACHE_BYTES: u64 = 2 << 30;
pub const DEFAULT_BACKEND_TIMEOUT: Duration = Duration::from_secs(900);
/// Longest render accepted, in seconds.
const MAX_SECONDS: u64 = 3600;
const MAX_NOTES: usize = 100_000;
const MAX_RESPONSE_LINE: u64 = 1 << 20;
const STDERR_TAIL: usize = 4096;
/// Time allowed for a backend to exit after answering.
const EXIT_GRACE: Duration = Duration::from_secs(10);
const EXTENSION: &str = "wav";
const EXTERNAL_TAG: &str = "external";

#[derive(Debug)]
pub enum VocalError {
    InvalidRequest,
    NoCacheDir,
    Io(io::Error),
    Spawn {
        program: PathBuf,
        source: io::Error,
    },
    Timeout,
    /// The backend exited or closed `stdout` without a response.
    NoResponse {
        status: Option<ExitStatus>,
        stderr: String,
    },
    /// The backend answered `ok: false`.
    Backend {
        error: Option<String>,
    },
    MissingAudioPath,
    Wav(hound::Error),
    UnsupportedWav {
        channels: u16,
        bits_per_sample: u16,
    },
    SampleRateMismatch {
        expected: u32,
        found: u32,
    },
}

impl std::fmt::Display for VocalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for VocalError {}

impl From<io::Error> for VocalError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<hound::Error> for VocalError {
    fn from(error: hound::Error) -> Self {
        Self::Wav(error)
    }
}

/// Which engine produced a render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VocalSource {
    ExternalBackend,
    BuiltinFormant,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VocalRenderOutput {
    pub sample_rate: u32,
    /// Both channels hold exactly `total_frames` samples.
    pub left: Vec<f32>,
    pub right: Vec<f32>,
    pub source: VocalSource,
    pub cache_hit: bool,
    /// The cached WAV, absent when it could not be stored. It remains subject to
    /// later eviction.
    pub audio_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VocalBackend {
    Builtin,
    Command {
        program: PathBuf,
        args: Vec<OsString>,
        timeout: Duration,
    },
}

impl VocalBackend {
    /// Reads `$MZ_VOCAL_BACKEND`; unset or blank selects the built-in voice.
    pub fn from_env() -> Self {
        std::env::var_os(VOCAL_BACKEND_ENV).map_or(Self::Builtin, |v| Self::parse(&v))
    }

    /// An existing file is run as is (spaces allowed); anything else is split on
    /// whitespace into a program and arguments. No shell is involved.
    pub fn parse(value: &OsStr) -> Self {
        let command = |program: PathBuf, args| Self::Command {
            program,
            args,
            timeout: DEFAULT_BACKEND_TIMEOUT,
        };
        if Path::new(value).is_file() {
            return command(value.into(), Vec::new());
        }
        let Some(text) = value.to_str() else {
            return command(value.into(), Vec::new());
        };
        let mut words = text.split_whitespace();
        match words.next() {
            Some(program) => command(program.into(), words.map(OsString::from).collect()),
            None => Self::Builtin,
        }
    }
}

#[derive(Debug)]
pub struct VocalCache {
    lru: DiskLru,
}

impl VocalCache {
    pub fn new(root: impl Into<PathBuf>, max_bytes: u64) -> io::Result<Self> {
        Ok(Self {
            lru: DiskLru::open(root.into(), max_bytes, EXTENSION)?,
        })
    }

    /// Opens `$XDG_CACHE_HOME/mz/vocals`.
    pub fn open_default(max_bytes: u64) -> Result<Self, VocalError> {
        let root = default_cache_dir("vocals").ok_or(VocalError::NoCacheDir)?;
        Ok(Self::new(root, max_bytes)?)
    }

    pub fn root(&self) -> &Path {
        self.lru.root()
    }

    pub fn max_bytes(&self) -> u64 {
        self.lru.max_bytes()
    }

    pub fn total_bytes(&self) -> io::Result<u64> {
        self.lru.total_bytes()
    }

    fn key(request: &VocalSynthRequest) -> String {
        key_digest(&[
            b"mz-vocal-1",
            request.request_digest.as_bytes(),
            &request.sample_rate.to_le_bytes(),
            &request.total_frames.to_le_bytes(),
        ])
    }

    /// A usable cached render. External renders satisfy any backend; built-in
    /// renders only satisfy the same built-in voice.
    fn lookup(
        &self,
        request: &VocalSynthRequest,
        backend: &VocalBackend,
    ) -> Option<VocalRenderOutput> {
        let key = Self::key(request);
        // An unreadable entry is only a miss.
        let entry = self.lru.get(&key).ok()??;
        let source = match entry.tag.as_str() {
            EXTERNAL_TAG => VocalSource::ExternalBackend,
            vocal_formant::VERSION if *backend == VocalBackend::Builtin => {
                VocalSource::BuiltinFormant
            }
            _ => return None,
        };
        match read_wav(Cursor::new(entry.data), request) {
            Ok((left, right)) => Some(VocalRenderOutput {
                sample_rate: request.sample_rate,
                left,
                right,
                source,
                cache_hit: true,
                audio_path: Some(entry.path),
            }),
            Err(_) => {
                let _ = self.lru.remove(&key);
                None
            }
        }
    }
}

fn validate(request: &VocalSynthRequest) -> Result<(), VocalError> {
    let rate = u64::from(request.sample_rate);
    let finite = request.notes.iter().all(|n| {
        [n.onset_s, n.release_s, n.pitch_midi, n.glide_s]
            .iter()
            .all(|v| v.is_finite())
    });
    if request.request_digest.is_empty()
        || !(1_000..=384_000).contains(&rate)
        || request.total_frames > rate * MAX_SECONDS
        || request.notes.len() > MAX_NOTES
        || !finite
    {
        return Err(VocalError::InvalidRequest);
    }
    Ok(())
}

/// Reads at most `total_frames`, padding with silence. Mono is duplicated and
/// extra channels are ignored.
fn read_wav<R: Read>(
    source: R,
    request: &VocalSynthRequest,
) -> Result<(Vec<f32>, Vec<f32>), VocalError> {
    let mut reader = hound::WavReader::new(source)?;
    let spec = reader.spec();
    if spec.sample_rate != request.sample_rate {
        return Err(VocalError::SampleRateMismatch {
            expected: request.sample_rate,
            found: spec.sample_rate,
        });
    }
    let unsupported = || VocalError::UnsupportedWav {
        channels: spec.channels,
        bits_per_sample: spec.bits_per_sample,
    };
    let channels = usize::from(spec.channels);
    if channels == 0 {
        return Err(unsupported());
    }
    let frames = request.total_frames as usize;
    let wanted = frames.saturating_mul(channels);
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float if spec.bits_per_sample == 32 => reader
            .samples::<f32>()
            .take(wanted)
            .collect::<Result<_, _>>()?,
        hound::SampleFormat::Int if (8..=32).contains(&spec.bits_per_sample) => {
            let scale = (1_u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .take(wanted)
                .map(|s| s.map(|s| s as f32 / scale))
                .collect::<Result<_, _>>()?
        }
        _ => return Err(unsupported()),
    };
    let channel = |c: usize| {
        let mut out: Vec<f32> = samples
            .chunks_exact(channels)
            .map(|frame| if frame[c].is_finite() { frame[c] } else { 0.0 })
            .collect();
        out.resize(frames, 0.0);
        out
    };
    Ok((channel(0), channel(1.min(channels - 1))))
}

fn encode_wav(sample_rate: u32, left: &[f32], right: &[f32]) -> Result<Vec<u8>, VocalError> {
    let mut bytes = Cursor::new(Vec::with_capacity(left.len() * 8 + 128));
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::new(&mut bytes, spec)?;
    for (&l, &r) in left.iter().zip(right) {
        writer.write_sample(l)?;
        writer.write_sample(r)?;
    }
    writer.finalize()?;
    Ok(bytes.into_inner())
}

/// Kills and reaps the backend if it is still running when dropped.
struct Reaper(Child);

impl Reaper {
    fn wait_until(&mut self, deadline: Instant) -> Option<ExitStatus> {
        loop {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// First line of `stdout` that parses as a response; log lines are skipped.
fn read_response(mut stdout: impl BufRead) -> Option<VocalSynthResponse> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut stdout)
            .take(MAX_RESPONSE_LINE)
            .read_until(b'\n', &mut line)
            .ok()?;
        if n == 0 {
            return None;
        }
        if let Ok(response) = serde_json::from_slice(&line) {
            return Some(response);
        }
    }
}

fn keep_tail(mut source: impl Read) -> String {
    let mut tail = Vec::new();
    let mut chunk = [0; 1024];
    while let Ok(n @ 1..) = source.read(&mut chunk) {
        tail.extend_from_slice(&chunk[..n]);
        let excess = tail.len().saturating_sub(STDERR_TAIL);
        tail.drain(..excess);
    }
    String::from_utf8_lossy(&tail).into_owned()
}

/// Sends one request line to a new backend process and returns its answer.
fn call_backend(
    program: &Path,
    args: &[OsString],
    timeout: Duration,
    request: &VocalSynthRequest,
) -> Result<(VocalSynthResponse, Reaper), VocalError> {
    let mut line = serde_json::to_vec(request).map_err(io::Error::from)?;
    line.push(b'\n');
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| VocalError::Spawn {
            program: program.into(),
            source,
        })?;
    let deadline = Instant::now() + timeout;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut child = Reaper(child);
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
        return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
    };
    // Separate threads avoid pipe deadlocks. They are detached so a lingering
    // grandchild holding a pipe cannot hang the caller.
    thread::spawn(move || {
        // A backend may answer without reading everything.
        let _ = stdin.write_all(&line);
    });
    let (response_tx, response_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        let _ = response_tx.send(read_response(&mut stdout));
        let _ = io::copy(&mut stdout, &mut io::sink());
    });
    let (stderr_tx, stderr_rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = stderr_tx.send(keep_tail(stderr));
    });
    match response_rx.recv_timeout(timeout) {
        Ok(Some(response)) => Ok((response, child)),
        Ok(None) | Err(RecvTimeoutError::Disconnected) => {
            let status = child.wait_until(deadline.min(Instant::now() + EXIT_GRACE));
            let stderr = stderr_rx
                .recv_timeout(Duration::from_millis(500))
                .unwrap_or_default();
            Err(VocalError::NoResponse { status, stderr })
        }
        Err(RecvTimeoutError::Timeout) => Err(VocalError::Timeout),
    }
}

fn run_external(
    program: &Path,
    args: &[OsString],
    timeout: Duration,
    request: &VocalSynthRequest,
) -> Result<(Vec<f32>, Vec<f32>), VocalError> {
    let (response, mut child) = call_backend(program, args, timeout, request)?;
    let audio = if response.ok {
        let path = response
            .audio_path
            .filter(|p| !p.is_empty())
            .ok_or(VocalError::MissingAudioPath);
        path.and_then(|path| {
            let file = std::fs::File::open(path)?;
            read_wav(BufReader::new(file), request)
        })
    } else {
        Err(VocalError::Backend {
            error: response.error,
        })
    };
    // Let a well-behaved backend finish its own cleanup; `Reaper` stops the rest.
    child.wait_until(Instant::now() + EXIT_GRACE);
    audio
}

/// Renders `request` through `backend`, memoized in `cache`. `fresh` skips the
/// lookup and overwrites the entry.
pub fn synthesize_vocals_with(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    backend: &VocalBackend,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    validate(request)?;
    if !fresh && let Some(hit) = cache.lookup(request, backend) {
        return Ok(hit);
    }
    let (left, right, source, tag) = match backend {
        VocalBackend::Command {
            program,
            args,
            timeout,
        } => {
            let (left, right) = run_external(program, args, *timeout, request)?;
            (left, right, VocalSource::ExternalBackend, EXTERNAL_TAG)
        }
        VocalBackend::Builtin => {
            let mono = vocal_formant::render(request);
            (
                mono.clone(),
                mono,
                VocalSource::BuiltinFormant,
                vocal_formant::VERSION,
            )
        }
    };
    let wav = encode_wav(request.sample_rate, &left, &right)?;
    // A cache write failure must not discard a finished render.
    let audio_path = cache
        .lru
        .put(&VocalCache::key(request), &wav, tag)
        .ok()
        .flatten();
    Ok(VocalRenderOutput {
        sample_rate: request.sample_rate,
        left,
        right,
        source,
        cache_hit: false,
        audio_path,
    })
}

/// Renders `request` with the backend selected by `$MZ_VOCAL_BACKEND`, cached
/// under `cache_dir` (default `$XDG_CACHE_HOME/mz/vocals`).
pub fn synthesize_vocals(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    let cache = match cache_dir {
        Some(root) => VocalCache::new(root, DEFAULT_VOCAL_CACHE_BYTES)?,
        None => VocalCache::open_default(DEFAULT_VOCAL_CACHE_BYTES)?,
    };
    synthesize_vocals_with(request, &cache, &VocalBackend::from_env(), fresh)
}

#[cfg(test)]
mod tests;
