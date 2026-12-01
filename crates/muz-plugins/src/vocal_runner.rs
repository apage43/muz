//! Vocal synthesis through a JSON-stdio backend process or the built-in voice.
//!
//! An external backend receives a track one breath phrase at a time. Each run
//! writes a single JSON request to its `stdin` whose top level is a
//! [`VocalSynthRequest`] for the first pending phrase, extended with the
//! batched SoulX-Singer form (`protocol`, `backend`, `phrases`). It answers on
//! `stdout` with either
//!
//! * `{"ok": true, "audio_path": "..."}` (a [`VocalSynthResponse`]), having
//!   rendered the top-level request; it is run again for the next phrase; or
//! * `{"ok": true, "rendered": [id, ...]}`, having written each listed phrase
//!   to its `output_path`.
//!
//! Phrases and whole tracks are memoized in a bounded LRU keyed by every request
//! field.

mod phrases;

use crate::lru::{DiskLru, default_cache_dir};
use crate::vocal_formant;
use muz_proto::{VocalSynthRequest, VocalSynthResponse};
pub use phrases::{
    DEFAULT_PHRASE_GAP_S, MAX_PHRASE_SECONDS, PHRASE_PAD_LEAD_S, PHRASE_PAD_TAIL_S, VocalPhrase,
    WORKER_PROTOCOL_VERSION,
};
use phrases::{Pending, content_digest};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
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
/// Audio a backend may return beyond a phrase's requested length.
const MAX_OVERRUN_SECONDS: u64 = 10;
const STAGING_PREFIX: &str = ".mz-staging-";
/// Each pending phrase after the first extends a run's timeout by this fraction
/// of the base timeout (a minute at the default).
const EXTRA_PHRASE_DIVISOR: u32 = 15;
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
    /// Stereo channels of different lengths.
    ChannelLengthMismatch {
        left: usize,
        right: usize,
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
    /// How each phrase was obtained. Empty for built-in renders and whole-track
    /// cache hits.
    pub phrases: Vec<VocalPhraseRender>,
}

/// One assembled phrase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VocalPhraseRender {
    pub start_frame: u64,
    /// Content digest, the phrase's cache key.
    pub digest: String,
    pub cache_hit: bool,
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
        content_digest("mz-vocal-2", request)
    }

    /// A usable cached render of the whole track. External renders satisfy any
    /// backend; built-in renders only satisfy the same built-in voice.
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
        let frames = request.total_frames as usize;
        match decode_wav(Cursor::new(entry.data), request.sample_rate, frames) {
            Ok((mut left, mut right)) => {
                left.resize(frames, 0.0);
                right.resize(frames, 0.0);
                Some(VocalRenderOutput {
                    sample_rate: request.sample_rate,
                    left,
                    right,
                    source,
                    cache_hit: true,
                    audio_path: Some(entry.path),
                    phrases: Vec::new(),
                })
            }
            Err(_) => {
                let _ = self.lru.remove(&key);
                None
            }
        }
    }

    /// A cached external render of one phrase.
    fn lookup_phrase(&self, request: &VocalSynthRequest) -> Option<Stereo> {
        let key = &request.request_digest;
        let entry = self.lru.get(key).ok()??;
        if entry.tag != EXTERNAL_TAG {
            return None;
        }
        let limit = phrase_limit(request);
        decode_wav(Cursor::new(entry.data), request.sample_rate, limit)
            .inspect_err(|_| {
                let _ = self.lru.remove(key);
            })
            .ok()
    }

    /// Fast non-decoding check whether an external-backend full-track render is cached.
    pub fn has_external_hit(&self, request: &VocalSynthRequest) -> bool {
        let key = Self::key(request);
        self.lru
            .get(&key)
            .ok()
            .flatten()
            .is_some_and(|e| e.tag == EXTERNAL_TAG)
    }

    /// Fast non-decoding check whether an external-backend render for one phrase is cached.
    pub fn has_phrase_hit(&self, request: &VocalSynthRequest) -> bool {
        self.lru
            .get(&request.request_digest)
            .ok()
            .flatten()
            .is_some_and(|e| e.tag == EXTERNAL_TAG)
    }

    /// Stores audio, returning its path. A cache write failure must not discard
    /// a finished render.
    fn store(
        &self,
        key: &str,
        sample_rate: u32,
        (left, right): (&[f32], &[f32]),
        tag: &str,
    ) -> Result<Option<PathBuf>, VocalError> {
        let wav = encode_wav(sample_rate, left, right)?;
        Ok(self.lru.put(key, &wav, tag).ok().flatten())
    }
}

type Stereo = (Vec<f32>, Vec<f32>);

fn phrase_limit(request: &VocalSynthRequest) -> usize {
    let overrun = u64::from(request.sample_rate) * MAX_OVERRUN_SECONDS;
    request.total_frames.saturating_add(overrun) as usize
}

fn validate(request: &VocalSynthRequest) -> Result<(), VocalError> {
    let rate = u64::from(request.sample_rate);
    let finite = request.notes.iter().all(|n| {
        [n.onset_s, n.release_s, n.pitch_midi, n.glide_s]
            .iter()
            .chain(&n.glide_from_midi)
            .all(|v| v.is_finite())
            && [
                n.vibrato_rate_hz,
                n.vibrato_depth_cents,
                n.vibrato_delay_s,
                n.velocity,
                n.scoop_cents,
                n.fall_cents,
            ]
            .iter()
            .all(|v| v.is_finite())
    });
    let parameters = request.cfg.is_none_or(f32::is_finite)
        && request
            .phrase_gap_s
            .is_none_or(|g| g.is_finite() && g >= 0.0);
    if request.request_digest.is_empty()
        || !(1_000..=384_000).contains(&rate)
        || request.total_frames > rate * MAX_SECONDS
        || request.notes.len() > MAX_NOTES
        || !finite
        || !parameters
    {
        return Err(VocalError::InvalidRequest);
    }
    Ok(())
}

/// Reads at most `max_frames`. Mono is duplicated, extra channels are ignored
/// and non-finite samples become silence.
pub(crate) fn decode_wav<R: Read>(
    source: R,
    sample_rate: u32,
    max_frames: usize,
) -> Result<Stereo, VocalError> {
    let mut reader = hound::WavReader::new(source)?;
    let spec = reader.spec();
    if spec.sample_rate != sample_rate {
        return Err(VocalError::SampleRateMismatch {
            expected: sample_rate,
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
    let wanted = max_frames.saturating_mul(channels);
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
        samples
            .chunks_exact(channels)
            .map(|frame| if frame[c].is_finite() { frame[c] } else { 0.0 })
            .collect()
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

#[derive(Deserialize)]
struct WorkerResponse {
    #[serde(flatten)]
    response: VocalSynthResponse,
    /// Ids of the phrases a batching worker wrote.
    #[serde(default)]
    rendered: Option<Vec<String>>,
}

/// First line of `stdout` that parses as a response; log lines are skipped.
fn read_response(mut stdout: impl BufRead) -> Option<WorkerResponse> {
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

/// Sends one JSON line to a new backend process and returns its answer.
fn call_backend(
    program: &Path,
    args: &[OsString],
    timeout: Duration,
    mut line: Vec<u8>,
) -> Result<(WorkerResponse, Reaper), VocalError> {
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

/// Scratch directory for batch outputs, removed on drop. Its name keeps it
/// outside the cache's managed files.
struct Staging(PathBuf);

impl Staging {
    fn new(root: &Path) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::path::absolute(root.join(format!(
            "{STAGING_PREFIX}{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )))?;
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Job<'a> {
    /// Position of the first phrase with this content.
    index: usize,
    request: &'a VocalSynthRequest,
    output_path: PathBuf,
}

struct Backend<'a> {
    program: &'a Path,
    args: &'a [OsString],
    timeout: Duration,
}

fn load_phrase(
    cache: &VocalCache,
    path: &Path,
    request: &VocalSynthRequest,
) -> Result<Stereo, VocalError> {
    let file = std::fs::File::open(path)?;
    let audio = decode_wav(
        BufReader::new(file),
        request.sample_rate,
        phrase_limit(request),
    )?;
    cache.store(
        &request.request_digest,
        request.sample_rate,
        (&audio.0, &audio.1),
        EXTERNAL_TAG,
    )?;
    Ok(audio)
}

/// Runs the backend until every job has audio. Each finished phrase is cached
/// at once, so a later failure does not discard it.
fn run_jobs(
    command: &Backend<'_>,
    cache: &VocalCache,
    mut jobs: Vec<Job<'_>>,
    done: &mut BTreeMap<String, Stereo>,
) -> Result<(), VocalError> {
    loop {
        let pending: Vec<_> = jobs
            .iter()
            .map(|job| Pending {
                index: job.index,
                request: job.request,
                output_path: &job.output_path,
            })
            .collect();
        let Some(payload) = phrases::payload(&pending) else {
            return Ok(());
        };
        let line = serde_json::to_vec(&payload).map_err(io::Error::from)?;
        // One run may render every pending phrase, so allow for each extra one.
        let extra = u32::try_from(jobs.len().saturating_sub(1)).unwrap_or(u32::MAX);
        let timeout = command
            .timeout
            .saturating_add((command.timeout / EXTRA_PHRASE_DIVISOR).saturating_mul(extra));
        let (reply, mut child) = call_backend(command.program, command.args, timeout, line)?;
        let WorkerResponse { response, rendered } = reply;
        let before = jobs.len();
        let result = if !response.ok {
            // Keep whatever a batch finished before failing.
            for job in &jobs {
                let _ = load_phrase(cache, &job.output_path, job.request);
            }
            Err(VocalError::Backend {
                error: response.error,
            })
        } else if let Some(rendered) = rendered {
            let mut remaining = Vec::new();
            let mut result = Ok(());
            for job in jobs.drain(..) {
                if result.is_ok() && rendered.contains(&job.request.request_digest) {
                    match load_phrase(cache, &job.output_path, job.request) {
                        Ok(audio) => {
                            done.insert(job.request.request_digest.clone(), audio);
                        }
                        Err(error) => result = Err(error),
                    }
                } else {
                    remaining.push(job);
                }
            }
            jobs = remaining;
            result.and_then(|()| {
                (jobs.len() < before)
                    .then_some(())
                    .ok_or(VocalError::MissingAudioPath)
            })
        } else {
            let job = jobs.remove(0);
            response
                .audio_path
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .or_else(|| Some(job.output_path.clone()).filter(|p| p.is_file()))
                .ok_or(VocalError::MissingAudioPath)
                .and_then(|path| load_phrase(cache, &path, job.request))
                .map(|audio| {
                    done.insert(job.request.request_digest.clone(), audio);
                })
        };
        // Let a well-behaved backend finish its own cleanup; `Reaper` stops the
        // rest.
        child.wait_until(Instant::now() + EXIT_GRACE);
        result?;
    }
}

/// Sums phrase audio onto the song timeline; padding of neighbouring phrases
/// may overlap.
fn assemble(
    total_frames: usize,
    phrases: &[VocalPhrase],
    audio: &BTreeMap<String, Stereo>,
) -> Stereo {
    let mut mix = (vec![0.0_f32; total_frames], vec![0.0_f32; total_frames]);
    for phrase in phrases {
        let Some((left, right)) = audio.get(&phrase.request.request_digest) else {
            continue;
        };
        let start = (phrase.start_frame as usize).min(total_frames);
        for (target, source) in [(&mut mix.0, left), (&mut mix.1, right)] {
            for (out, &sample) in target[start..].iter_mut().zip(source) {
                *out += sample;
            }
        }
    }
    mix
}

/// The phrases `request` is synthesized in by an external backend.
pub fn plan_vocal_phrases(request: &VocalSynthRequest) -> Result<Vec<VocalPhrase>, VocalError> {
    validate(request)?;
    Ok(phrases::plan(request))
}

/// Renders `request` through `backend`, memoized in `cache`. `fresh` skips the
/// lookups and overwrites the entries.
///
/// External backends are only asked for phrases missing from the cache. Without
/// a backend, cached external phrases are used when they cover the whole track,
/// and the built-in voice otherwise.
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
    let frames = request.total_frames as usize;
    let phrases = phrases::plan(request);
    let mut audio = BTreeMap::new();
    if !fresh {
        for phrase in &phrases {
            if let Some(hit) = cache.lookup_phrase(&phrase.request) {
                audio.insert(phrase.request.request_digest.clone(), hit);
            }
        }
    }
    let renders: Vec<_> = phrases
        .iter()
        .map(|p| VocalPhraseRender {
            start_frame: p.start_frame,
            digest: p.request.request_digest.clone(),
            cache_hit: audio.contains_key(&p.request.request_digest),
        })
        .collect();
    let all_cached = renders.iter().all(|r| r.cache_hit);

    let external = match backend {
        VocalBackend::Command {
            program,
            args,
            timeout,
        } => {
            let staging = Staging::new(cache.root())?;
            let mut jobs: Vec<Job<'_>> = Vec::new();
            for (index, phrase) in phrases.iter().enumerate() {
                let digest = &phrase.request.request_digest;
                // Repeated phrases share one render.
                if !audio.contains_key(digest)
                    && !jobs.iter().any(|j| j.request.request_digest == *digest)
                {
                    jobs.push(Job {
                        index,
                        request: &phrase.request,
                        output_path: staging.0.join(format!("{digest}.wav")),
                    });
                }
            }
            let command = Backend {
                program,
                args,
                timeout: *timeout,
            };
            run_jobs(&command, cache, jobs, &mut audio)?;
            true
        }
        VocalBackend::Builtin => !renders.is_empty() && all_cached,
    };

    let (left, right, source, tag, phrases, cache_hit) = if external {
        let (left, right) = assemble(frames, &phrases, &audio);
        let cache_hit = !renders.is_empty() && all_cached;
        (
            left,
            right,
            VocalSource::ExternalBackend,
            EXTERNAL_TAG,
            renders,
            cache_hit,
        )
    } else {
        let mono = vocal_formant::render(request);
        (
            mono.clone(),
            mono,
            VocalSource::BuiltinFormant,
            vocal_formant::VERSION,
            Vec::new(),
            false,
        )
    };
    let audio_path = cache.store(
        &VocalCache::key(request),
        request.sample_rate,
        (&left, &right),
        tag,
    )?;
    Ok(VocalRenderOutput {
        sample_rate: request.sample_rate,
        left,
        right,
        source,
        cache_hit,
        audio_path,
        phrases,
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
