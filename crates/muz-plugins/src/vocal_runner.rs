//! Vocal synthesis through a JSON-stdio backend process or the built-in voice.
//!
//! An external backend receives a track one breath phrase at a time. Each run
//! writes a single JSON request to its `stdin` whose top level is a
//! [`VocalSynthRequest`] for the first pending phrase, extended with the
//! batched form (`protocol`, `backend` - the configured backend name -
//! and `phrases`). It answers on `stdout` with either
//!
//! * `{"ok": true, "protocol": 3, "audio_path": "..."}` (a
//!   [`VocalSynthResponse`]), having rendered the top-level request; it is run
//!   again for the next phrase; or
//! * `{"ok": true, "protocol": 3, "rendered": [id, ...]}`, having written each
//!   listed phrase to its `output_path`.
//!
//! When asked for `report_progress`, a worker may first flush one line per
//! completed output: `{"protocol": 3, "phrase_done": id}`. These notices
//! are advisory. Only the final response authorizes loading the audio.
//!
//! A response whose `protocol` is missing or differs from
//! [`WORKER_PROTOCOL_VERSION`] is a [`VocalError::ProtocolMismatch`].
//!
//! External renders are memoized per phrase, built-in renders per whole track,
//! in a bounded LRU. A phrase key covers every request field except the prompt's
//! path, the content of the prompt recording and its metadata sidecar, the
//! content of the files the voice lists in `depends`, and the
//! [`VocalBackendIdentity`]: backend name, command, protocol version, the
//! backend's `vocals.json` entry, the content of its `fingerprint_paths` and the
//! voice's whole profile entry (worker-private options included). The built-in
//! voice never plays audio cached from an external backend. An external track
//! is assembled from its phrase entries on every call, so re-synthesizing a
//! phrase is heard by every later render that sings it.

mod phrases;

use crate::lru::DiskLru;
use crate::vocal_formant;
use muz_proto::{VocalAlignment, VocalSynthRequest, VocalSynthResponse};
pub use phrases::{
    DEFAULT_PHRASE_GAP_S, MAX_PHRASE_SECONDS, PHRASE_PAD_LEAD_S, PHRASE_PAD_TAIL_S, VocalPhrase,
    WORKER_PROTOCOL_VERSION,
};
use phrases::{KeyContext, Pending, UnreadableFile, file_digest};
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
/// Optional environment variable overriding the voice prompt config file (`vocals.json` / `voices.json`).
pub const VOCAL_CONFIG_ENV: &str = "MZ_VOCAL_CONFIG";
/// Optional environment variable overriding the shared vocal cache directory.
pub const VOCAL_CACHE_DIR_ENV: &str = "MZ_VOCAL_CACHE_DIR";
/// Optional environment variable overriding the shared vocal cache size budget in bytes.
pub const VOCAL_CACHE_MAX_BYTES_ENV: &str = "MZ_VOCAL_CACHE_MAX_BYTES";
/// Environment variable passed to external vocal workers naming the active piece root directory.
pub const VOCAL_PIECE_ROOT_ENV: &str = "MZ_PIECE_ROOT";
/// Default external vocal phrase cache budget (8 GiB).
pub const DEFAULT_VOCAL_CACHE_BYTES: u64 = 8 << 30;
/// Cap for the isolated built-in formant cache subdir so formant previews never evict external phrases.
const DEFAULT_BUILTIN_CACHE_BYTES: u64 = 256 << 20;
const BUILTIN_CACHE_SUBDIR: &str = "builtin";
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
    /// The backend answered without `protocol`, or with another version than
    /// [`WORKER_PROTOCOL_VERSION`]. `backend_error` is its `error` field, if any.
    ProtocolMismatch {
        expected: u32,
        found: Option<u32>,
        backend_error: Option<String>,
    },
    /// A file hashed into the cache keys could not be read: a prompt recording
    /// or its metadata that exists, or a `fingerprint_paths` or `depends` path.
    Fingerprint {
        path: PathBuf,
        source: io::Error,
    },
    /// A vocal configuration file could not be used.
    Config {
        path: PathBuf,
        problem: VocalConfigProblem,
    },
}

impl VocalError {
    /// Whether the external backend itself failed (could not start, crashed,
    /// timed out, refused, spoke another protocol or returned unusable audio),
    /// as opposed to an invalid request, configuration or cache problem. Only
    /// these failures may be replaced by the built-in voice, and only under
    /// [`VocalFallbackPolicy::AllowBuiltin`].
    pub fn is_backend_failure(&self) -> bool {
        matches!(
            self,
            Self::Spawn { .. }
                | Self::Timeout
                | Self::NoResponse { .. }
                | Self::Backend { .. }
                | Self::MissingAudioPath
                | Self::Wav(_)
                | Self::UnsupportedWav { .. }
                | Self::SampleRateMismatch { .. }
                | Self::ChannelLengthMismatch { .. }
                | Self::ProtocolMismatch { .. }
        )
    }
}

impl From<UnreadableFile> for VocalError {
    fn from(error: UnreadableFile) -> Self {
        Self::Fingerprint {
            path: error.path,
            source: error.source,
        }
    }
}

/// Why a `vocals.json` could not select a backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VocalConfigProblem {
    /// The file exists but could not be read.
    Unreadable { kind: io::ErrorKind },
    /// The file is not valid JSON of the expected shape; `detail` is the
    /// parser's description.
    Parse { detail: String },
    /// `default_backend` names no entry of `backends`.
    UnknownDefaultBackend {
        name: String,
        available: Vec<String>,
    },
    /// Several `backends` and no `default_backend` to choose between them.
    AmbiguousBackend { available: Vec<String> },
    /// The selected backend's `command` is empty.
    EmptyCommand { name: String },
    /// A voice profile lacks a field every profile needs.
    VoiceMissingField { voice: String, field: &'static str },
    /// A voice profile's `depends` is not a list of file paths.
    VoiceDependsNotPaths { voice: String },
}

/// What a render does when the external vocal backend fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VocalFallbackPolicy {
    /// The failure is returned as a [`VocalError`].
    #[default]
    Error,
    /// The track is rendered by the built-in voice instead, and the failure is
    /// reported in [`VocalSynthOutcome::backend_failure`].
    AllowBuiltin,
}

impl VocalFallbackPolicy {
    pub fn allows_builtin(self) -> bool {
        self == Self::AllowBuiltin
    }
}

impl std::fmt::Display for VocalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest => f.write_str("invalid vocal synthesis request"),
            Self::NoCacheDir => f.write_str(
                "no vocal cache directory available; set `$MZ_VOCAL_CACHE_DIR` or `$HOME`",
            ),
            Self::Io(e) => write!(f, "vocal I/O error: {e}"),
            Self::Spawn { program, source } => {
                write!(
                    f,
                    "could not start vocal backend `{}`: {source}",
                    program.display()
                )
            }
            Self::Timeout => f.write_str("vocal backend timed out"),
            Self::NoResponse { status, stderr } => {
                f.write_str("vocal backend exited without responding")?;
                if let Some(status) = status {
                    write!(f, " ({status})")?;
                }
                let stderr = stderr.trim();
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            Self::Backend { error: Some(msg) } if !msg.is_empty() => {
                write!(f, "vocal backend failed: {msg}")
            }
            Self::Backend { .. } => f.write_str("vocal backend failed without an error message"),
            Self::MissingAudioPath => f.write_str("vocal backend returned no audio file"),
            Self::Wav(e) => write!(f, "invalid WAV audio from vocal backend: {e}"),
            Self::UnsupportedWav {
                channels,
                bits_per_sample,
            } => write!(
                f,
                "unsupported WAV format from vocal backend ({channels} {}, {bits_per_sample}-bit)",
                if *channels == 1 {
                    "channel"
                } else {
                    "channels"
                }
            ),
            Self::SampleRateMismatch { expected, found } => write!(
                f,
                "vocal backend returned audio at {found} Hz, expected {expected} Hz"
            ),
            Self::ChannelLengthMismatch { left, right } => write!(
                f,
                "vocal audio channels differ in length (left {left}, right {right})"
            ),
            Self::ProtocolMismatch {
                expected,
                found,
                backend_error,
            } => {
                match found {
                    Some(version) => write!(
                        f,
                        "vocal backend speaks protocol {version}, expected {expected}"
                    )?,
                    None => write!(
                        f,
                        "vocal backend did not report a protocol version (expected {expected})"
                    )?,
                }
                if let Some(msg) = backend_error
                    && !msg.is_empty()
                {
                    write!(f, ": {msg}")?;
                }
                Ok(())
            }
            Self::Fingerprint { path, source } => {
                write!(
                    f,
                    "cannot read `{}`, which the vocal cache key covers: {source}",
                    path.display()
                )
            }
            Self::Config { path, problem } => {
                let path = path.display();
                match problem {
                    VocalConfigProblem::Unreadable { kind } => {
                        write!(f, "vocal config `{path}`: cannot read file ({kind})")
                    }
                    VocalConfigProblem::Parse { detail } => {
                        write!(f, "vocal config `{path}`: invalid JSON: {detail}")
                    }
                    VocalConfigProblem::UnknownDefaultBackend { name, available } => {
                        if available.is_empty() {
                            write!(f, "vocal config `{path}`: unknown default backend `{name}`")
                        } else {
                            write!(
                                f,
                                "vocal config `{path}`: unknown default backend `{name}`; available: {}",
                                available.join(", ")
                            )
                        }
                    }
                    VocalConfigProblem::AmbiguousBackend { available } => write!(
                        f,
                        "vocal config `{path}`: multiple vocal backends configured ({}); set `default_backend` or `$MZ_VOCAL_BACKEND`",
                        available.join(", ")
                    ),
                    VocalConfigProblem::EmptyCommand { name } => {
                        write!(
                            f,
                            "vocal config `{path}`: backend `{name}` has an empty `command`"
                        )
                    }
                    VocalConfigProblem::VoiceMissingField { voice, field } => write!(
                        f,
                        "voice profile `{voice}` in vocal config `{path}` is missing required field `{field}`"
                    ),
                    VocalConfigProblem::VoiceDependsNotPaths { voice } => write!(
                        f,
                        "voice profile `{voice}` in vocal config `{path}`: `depends` expects a list of file paths"
                    ),
                }
            }
        }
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
    /// At least one external and one built-in phrase.
    Mixed,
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
    /// The cached WAV of a built-in render, absent when it could not be stored
    /// and for external renders, which are only cached per phrase. It remains
    /// subject to later eviction.
    pub audio_path: Option<PathBuf>,
    /// How each phrase was obtained. Empty for built-in renders.
    pub phrases: Vec<VocalPhraseRender>,
}

/// One assembled phrase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VocalPhraseRender {
    /// Actual worker inputs. Absent for built-in previews and workers that
    /// returned only audio.
    pub alignment: Option<VocalAlignment>,
    pub source: VocalSource,
    /// See [`VocalPhrase::start_frame`].
    pub start_frame: i64,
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
        /// The backend's name in `vocals.json`, else the program's file name.
        /// Sent to the worker as `backend` and hashed into phrase keys.
        name: String,
        /// Files or directories whose content identifies the backend's version
        /// (`fingerprint_paths` in `vocals.json`), hashed into phrase keys.
        fingerprint_paths: Vec<PathBuf>,
        /// The backend's whole `vocals.json` entry as canonical JSON, so any
        /// backend option a worker reads invalidates cached phrases.
        config_entry: Option<String>,
    },
}

/// Identity of the engine that renders phrases, part of every phrase key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VocalBackendIdentity {
    /// Configured backend name, `builtin` for the built-in voice.
    pub name: String,
    /// Hex SHA-256 over everything that identifies the backend's output.
    pub digest: String,
}

/// How [`VocalBackend::resolve_from_env`] selected the active vocal backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VocalBackendOrigin {
    /// `$MZ_VOCAL_BACKEND` specified an external command.
    EnvCommand,
    /// `$MZ_VOCAL_BACKEND=builtin` explicitly selected the built-in formant synth.
    EnvBuiltin,
    /// Loaded from `$XDG_CONFIG_HOME/mz/vocals.json` (or `~/.config/mz/vocals.json`).
    ConfigFile { path: PathBuf, backend_name: String },
    /// Neither `$MZ_VOCAL_BACKEND` nor `vocals.json` configured an external backend.
    UnconfiguredFallback { checked_config: Option<PathBuf> },
    /// A `vocals.json` could not select a backend. Only the infallible
    /// resolvers report this (with [`VocalBackend::Builtin`]);
    /// [`VocalBackend::try_resolve_for_piece`] returns it as an error.
    InvalidConfig {
        path: PathBuf,
        problem: VocalConfigProblem,
    },
}

/// Typed indicator explaining why a vocal track with lyrics rendered via the
/// built-in formant synthesizer instead of an external singing-voice backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VocalFallbackReason {
    /// Live playback substitutes the formant voice for uncached phrases.
    Preview { mixed: bool },
    /// Built-in formant synthesis was explicitly requested (`MZ_VOCAL_BACKEND=builtin`
    /// or `default_backend: "builtin"`).
    ExplicitBuiltin,
    /// No external vocal backend was configured in `$MZ_VOCAL_BACKEND` or `vocals.json`.
    UnconfiguredBackend { checked_config: Option<PathBuf> },
}

/// Resolved vocal backend together with its configuration provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VocalBackendResolution {
    pub backend: VocalBackend,
    pub origin: VocalBackendOrigin,
}

impl VocalBackendResolution {
    /// Returns `Some(reason)` when `output` actually rendered with the built-in
    /// formant synth for a vocal track carrying lyrics (`has_lyrics == true`).
    pub fn builtin_fallback_reason(
        &self,
        output: &VocalRenderOutput,
        has_lyrics: bool,
    ) -> Option<VocalFallbackReason> {
        if !has_lyrics || output.source == VocalSource::ExternalBackend {
            return None;
        }
        match &self.origin {
            VocalBackendOrigin::EnvBuiltin => Some(VocalFallbackReason::ExplicitBuiltin),
            VocalBackendOrigin::ConfigFile { .. } if self.backend == VocalBackend::Builtin => {
                Some(VocalFallbackReason::ExplicitBuiltin)
            }
            VocalBackendOrigin::UnconfiguredFallback { checked_config } => {
                Some(VocalFallbackReason::UnconfiguredBackend {
                    checked_config: checked_config.clone(),
                })
            }
            VocalBackendOrigin::InvalidConfig { path, .. } => {
                Some(VocalFallbackReason::UnconfiguredBackend {
                    checked_config: Some(path.clone()),
                })
            }
            _ => Some(VocalFallbackReason::UnconfiguredBackend {
                checked_config: None,
            }),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct VocalsConfigFile {
    #[serde(default)]
    default_backend: Option<String>,
    #[serde(default)]
    backends: BTreeMap<String, VocalBackendConfigEntry>,
}

#[derive(Debug, Deserialize)]
struct VocalBackendConfigEntry {
    command: CommandSpec,
    #[serde(default)]
    fingerprint_paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CommandSpec {
    List(Vec<String>),
    String(String),
}

fn xdg_mz_config_dir(var: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|h| h.join(".config")))
        .map(|base| base.join("mz"))
}

fn expand_tilde_str(raw: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        if raw == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn expand_tilde_os(raw: &OsStr, home: Option<&Path>) -> OsString {
    match raw.to_str() {
        Some(s) if s == "~" || s.starts_with("~/") => expand_tilde_str(s, home).into_os_string(),
        _ => raw.to_os_string(),
    }
}

fn normalize_lexical_path(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// A path written in the configuration file of `cfg_dir`.
fn resolve_config_path(raw: &str, cfg_dir: &Path, home: Option<&Path>) -> PathBuf {
    normalize_lexical_path(cfg_dir.join(expand_tilde_str(raw, home)))
}

fn config_dir(config_path: &Path) -> &Path {
    config_path.parent().unwrap_or_else(|| Path::new("."))
}

fn resolve_command_arg(raw: &str, cfg_dir: &Path, home: Option<&Path>) -> OsString {
    if raw == "~" || raw.starts_with("~/") {
        return normalize_lexical_path(expand_tilde_str(raw, home)).into_os_string();
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return normalize_lexical_path(path.to_path_buf()).into_os_string();
    }
    if raw.starts_with("./") || raw.starts_with("../") || raw.contains('/') {
        return normalize_lexical_path(cfg_dir.join(path)).into_os_string();
    }
    if !raw.starts_with('-') && cfg_dir.join(path).is_file() {
        return normalize_lexical_path(cfg_dir.join(path)).into_os_string();
    }
    OsString::from(raw)
}

fn backend_from_command_spec(
    spec: &CommandSpec,
    cfg_dir: &Path,
    home: Option<&Path>,
) -> Option<VocalBackend> {
    match spec {
        CommandSpec::List(parts) => {
            let mut iter = parts.iter().filter(|s| !s.trim().is_empty());
            let first = iter.next()?;
            if first.trim().eq_ignore_ascii_case("builtin") {
                return Some(VocalBackend::Builtin);
            }
            let program = PathBuf::from(resolve_command_arg(first, cfg_dir, home));
            let args = iter
                .map(|a| resolve_command_arg(a, cfg_dir, home))
                .collect();
            Some(VocalBackend::command(program, args))
        }
        CommandSpec::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.eq_ignore_ascii_case("builtin") {
                return Some(VocalBackend::Builtin);
            }
            let expanded = resolve_command_arg(trimmed, cfg_dir, home);
            if Path::new(&expanded).is_file() {
                return Some(VocalBackend::command(PathBuf::from(expanded), Vec::new()));
            }
            let mut words = trimmed.split_whitespace();
            let first = words.next()?;
            Some(VocalBackend::command(
                PathBuf::from(resolve_command_arg(first, cfg_dir, home)),
                words
                    .map(|w| resolve_command_arg(w, cfg_dir, home))
                    .collect(),
            ))
        }
    }
}

/// The backend of one `backends` entry, named and fingerprinted from it.
fn backend_from_config_entry(
    name: &str,
    entry: &VocalBackendConfigEntry,
    raw: Option<&serde_json::Value>,
    cfg_dir: &Path,
    home: Option<&Path>,
) -> Option<VocalBackend> {
    let mut backend = backend_from_command_spec(&entry.command, cfg_dir, home)?;
    if let VocalBackend::Command {
        name: backend_name,
        fingerprint_paths,
        config_entry,
        ..
    } = &mut backend
    {
        name.clone_into(backend_name);
        *fingerprint_paths = entry
            .fingerprint_paths
            .iter()
            .map(|raw| raw.trim())
            .filter(|raw| !raw.is_empty())
            .map(|raw| resolve_config_path(raw, cfg_dir, home))
            .collect();
        *config_entry = raw.map(serde_json::Value::to_string);
    }
    Some(backend)
}

/// Returns the shared vocal cache directory (`$MZ_VOCAL_CACHE_DIR`, else
/// `$XDG_CACHE_HOME/mz/vocals`, else `$HOME/.cache/mz/vocals`).
pub fn default_vocal_cache_dir() -> Option<PathBuf> {
    default_vocal_cache_dir_with(|name| std::env::var_os(name))
}

/// Deterministic variant of [`default_vocal_cache_dir`] reading env vars via `var`.
pub fn default_vocal_cache_dir_with(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let home = var("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    if let Some(raw) = var(VOCAL_CACHE_DIR_ENV)
        && let Some(trimmed) = raw.to_str().map(str::trim).filter(|s| !s.is_empty())
    {
        let expanded = expand_tilde_str(trimmed, home.as_deref());
        let resolved = if expanded.is_absolute() {
            expanded
        } else {
            std::path::absolute(&expanded).unwrap_or(expanded)
        };
        return Some(resolved);
    }
    let absolute = |name| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    absolute("XDG_CACHE_HOME")
        .or_else(|| home.map(|h| h.join(".cache")))
        .map(|base| base.join("mz").join("vocals"))
}

/// Returns the configured external vocal cache budget in bytes (`$MZ_VOCAL_CACHE_MAX_BYTES`,
/// falling back to [`DEFAULT_VOCAL_CACHE_BYTES`]).
pub fn default_vocal_cache_max_bytes() -> u64 {
    std::env::var(VOCAL_CACHE_MAX_BYTES_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
        .unwrap_or(DEFAULT_VOCAL_CACHE_BYTES)
}

/// Discovers a piece-local vocal config file (`<piece_root>/vocals.json` or
/// `<piece_root>/voices.json`), if present.
pub fn discover_piece_vocal_config(piece_root: &Path) -> Option<PathBuf> {
    for name in ["vocals.json", "voices.json"] {
        let cand = piece_root.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Voice prompt and synthesis defaults resolved from `vocals.json` / `voices.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedVoiceConfig {
    pub prompt_wav: String,
    pub prompt_text: Option<String>,
    pub control_mode: Option<String>,
    pub cfg: Option<f32>,
    pub steps: Option<u32>,
    pub seed: Option<u64>,
    pub phrase_gap_s: Option<f64>,
    /// Files whose content belongs to the voice's cache keys, resolved against
    /// the configuration's directory.
    pub depends: Vec<PathBuf>,
    pub config_path: PathBuf,
}

fn voice_prompt_base_dirs(
    default_prompt_dir: Option<&str>,
    cfg_dir: &Path,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(2);
    if let Some(raw) = default_prompt_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_tilde_str(raw, home);
        let dir = if expanded.is_absolute() {
            normalize_lexical_path(expanded)
        } else {
            normalize_lexical_path(cfg_dir.join(expanded))
        };
        dirs.push(dir);
    }
    dirs.push(normalize_lexical_path(cfg_dir.to_path_buf()));
    dirs
}

/// `Ok(None)` when `entry` is not a voice profile (neither a prompt path nor an
/// object); an error names the field a profile lacks.
fn parse_voice_config_entry(
    voice_id: &str,
    entry: &serde_json::Value,
    base_dirs: &[PathBuf],
    home: Option<&Path>,
    config_path: &Path,
) -> Result<Option<ResolvedVoiceConfig>, VocalError> {
    let missing = |field| VocalError::Config {
        path: config_path.to_path_buf(),
        problem: VocalConfigProblem::VoiceMissingField {
            voice: voice_id.to_owned(),
            field,
        },
    };
    let resolve_path = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let expanded = expand_tilde_str(trimmed, home);
        let full = if expanded.is_absolute() {
            normalize_lexical_path(expanded)
        } else {
            base_dirs
                .iter()
                .map(|base| normalize_lexical_path(base.join(&expanded)))
                .find(|cand| cand.is_file())
                .unwrap_or_else(|| {
                    base_dirs.first().map_or_else(
                        || normalize_lexical_path(expanded.clone()),
                        |base| normalize_lexical_path(base.join(&expanded)),
                    )
                })
        };
        Some(full.to_string_lossy().into_owned())
    };
    match entry {
        serde_json::Value::String(s) => {
            let prompt_wav = resolve_path(s).ok_or_else(|| missing("prompt_wav"))?;
            Ok(Some(ResolvedVoiceConfig {
                prompt_wav,
                config_path: config_path.to_path_buf(),
                ..Default::default()
            }))
        }
        serde_json::Value::Object(map) => {
            let prompt_wav = map
                .get("prompt_wav")
                .or_else(|| map.get("prompt"))
                .and_then(|v| v.as_str())
                .and_then(resolve_path)
                .ok_or_else(|| missing("prompt_wav"))?;
            let prompt_text = ["prompt_text", "text"]
                .into_iter()
                .find_map(|key| {
                    map.get(key)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_owned);
            let control_mode = ["control", "control_mode"]
                .into_iter()
                .find_map(|key| {
                    map.get(key)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_owned);
            let cfg = map
                .get("cfg")
                .and_then(|v| v.as_f64())
                .map(|v| v as f32)
                .filter(|v| v.is_finite());
            let steps = map
                .get("steps")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok());
            let seed = map.get("seed").and_then(|v| v.as_u64());
            let phrase_gap_s = map
                .get("phrase_gap_s")
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0);
            let depends = match map.get("depends") {
                None | Some(serde_json::Value::Null) => Vec::new(),
                Some(list) => list
                    .as_array()
                    .and_then(|paths| {
                        let path = |raw: &serde_json::Value| {
                            let raw = raw.as_str().map(str::trim).filter(|s| !s.is_empty())?;
                            Some(resolve_config_path(raw, config_dir(config_path), home))
                        };
                        paths.iter().map(path).collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| VocalError::Config {
                        path: config_path.to_path_buf(),
                        problem: VocalConfigProblem::VoiceDependsNotPaths {
                            voice: voice_id.to_owned(),
                        },
                    })?,
            };
            Ok(Some(ResolvedVoiceConfig {
                prompt_wav,
                prompt_text,
                control_mode,
                cfg,
                steps,
                seed,
                phrase_gap_s,
                depends,
                config_path: config_path.to_path_buf(),
            }))
        }
        _ => Ok(None),
    }
}

fn candidate_voice_config_paths(
    piece_root: Option<&Path>,
    var: &impl Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let home = var("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let cfg_dir = xdg_mz_config_dir(var);
    let mut paths: Vec<PathBuf> = Vec::with_capacity(5);
    let mut push_unique = |cand: PathBuf| {
        if !paths.contains(&cand) {
            paths.push(cand);
        }
    };

    // 1. Explicit `$MZ_VOCAL_CONFIG`
    if let Some(env_cfg) = var(VOCAL_CONFIG_ENV)
        && env_cfg.to_str().is_none_or(|s| !s.trim().is_empty())
    {
        push_unique(PathBuf::from(expand_tilde_os(&env_cfg, home.as_deref())));
    }
    // 2. Piece-local `vocals.json` / `voices.json`
    if let Some(root) = piece_root {
        push_unique(root.join("vocals.json"));
        push_unique(root.join("voices.json"));
    }
    // 3. User global `$XDG_CONFIG_HOME/mz/{vocals,voices}.json`
    if let Some(dir) = &cfg_dir {
        push_unique(dir.join("vocals.json"));
        push_unique(dir.join("voices.json"));
    }
    paths
}

/// Resolves a voice profile (prompt path, prompt text, and optional synthesis defaults)
/// using canonical precedence:
/// `$MZ_VOCAL_CONFIG` -> `<piece_root>/vocals.json` -> `<piece_root>/voices.json`
/// -> `$XDG_CONFIG_HOME/mz/vocals.json` -> `$XDG_CONFIG_HOME/mz/voices.json`.
pub fn resolve_voice_config_for_piece(
    voice_id: &str,
    piece_root: Option<&Path>,
) -> Result<Option<ResolvedVoiceConfig>, VocalError> {
    resolve_voice_config_for_piece_with(voice_id, piece_root, |name| std::env::var_os(name))
}

/// Deterministic variant of [`resolve_voice_config_for_piece`] reading env vars via `var`.
pub fn resolve_voice_config_for_piece_with(
    voice_id: &str,
    piece_root: Option<&Path>,
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<ResolvedVoiceConfig>, VocalError> {
    Ok(resolve_voice_entry_with(voice_id, piece_root, var)?.map(|(resolved, _)| resolved))
}

/// The voice profile [`resolve_voice_config_for_piece_with`] selects, with its
/// raw JSON entry (worker-private options included).
fn resolve_voice_entry_with(
    voice_id: &str,
    piece_root: Option<&Path>,
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<(ResolvedVoiceConfig, serde_json::Value)>, VocalError> {
    const RESERVED_KEYS: &[&str] = &[
        "backends",
        "default_backend",
        "default_prompt_dir",
        "voices",
    ];

    let voice_id = voice_id.trim();
    if voice_id.is_empty() {
        return Ok(None);
    }
    let home = var("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    for path in candidate_voice_config_paths(piece_root, &var) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        let base_dir = config_dir(&path);
        let default_prompt_dir = obj.get("default_prompt_dir").and_then(|v| v.as_str());
        let base_dirs = voice_prompt_base_dirs(default_prompt_dir, base_dir, home.as_deref());
        let entry = obj
            .get("voices")
            .and_then(|v| v.get(voice_id))
            .or_else(|| (!RESERVED_KEYS.contains(&voice_id)).then(|| obj.get(voice_id))?);
        if let Some(entry) = entry
            && let Some(resolved) =
                parse_voice_config_entry(voice_id, entry, &base_dirs, home.as_deref(), &path)?
        {
            return Ok(Some((resolved, entry.clone())));
        }
    }
    Ok(None)
}

/// Resolves a voice prompt `(prompt_wav, prompt_text)` for `voice_id`, honoring
/// piece-local `<piece_root>/{vocals,voices}.json` before user global config.
pub fn resolve_voice_prompt_for_piece(
    voice_id: &str,
    piece_root: Option<&Path>,
) -> Result<Option<(String, Option<String>)>, VocalError> {
    Ok(
        resolve_voice_config_for_piece(voice_id, piece_root)?
            .map(|c| (c.prompt_wav, c.prompt_text)),
    )
}

/// Resolves a voice prompt `(prompt_wav, prompt_text)` from `$MZ_VOCAL_CONFIG` or
/// `$XDG_CONFIG_HOME/mz/{vocals,voices}.json` (fallback `~/.config/mz/`). Returns
/// `None` when not configured so the external backend worker can apply its own lookup.
pub fn resolve_voice_prompt(
    voice_id: &str,
) -> Result<Option<(String, Option<String>)>, VocalError> {
    resolve_voice_prompt_with(voice_id, |name| std::env::var_os(name))
}

/// Deterministic variant of [`resolve_voice_prompt`] reading environment variables via `var`.
pub fn resolve_voice_prompt_with(
    voice_id: &str,
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<(String, Option<String>)>, VocalError> {
    Ok(resolve_voice_config_for_piece_with(voice_id, None, var)?
        .map(|c| (c.prompt_wav, c.prompt_text)))
}

/// The backend a `vocals.json` selects: `default_backend` when set, else its
/// only entry. `Ok(None)` when the file is absent or configures no backend.
fn resolve_backend_from_config_file(
    path: &Path,
    home: Option<&Path>,
) -> Result<Option<VocalBackendResolution>, VocalError> {
    let config_error = |problem| VocalError::Config {
        path: path.to_path_buf(),
        problem,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(config_error(VocalConfigProblem::Unreadable {
                kind: e.kind(),
            }));
        }
    };
    let parse_error = |e: serde_json::Error| {
        config_error(VocalConfigProblem::Parse {
            detail: e.to_string(),
        })
    };
    let raw: serde_json::Value = serde_json::from_str(&text).map_err(parse_error)?;
    let cfg: VocalsConfigFile = serde_json::from_value(raw.clone()).map_err(parse_error)?;
    let cfg_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let resolution = |backend, name: &str| VocalBackendResolution {
        backend,
        origin: VocalBackendOrigin::ConfigFile {
            path: path.to_path_buf(),
            backend_name: name.to_owned(),
        },
    };
    let available = || cfg.backends.keys().cloned().collect::<Vec<_>>();
    let default_name = cfg
        .default_backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = match default_name {
        Some(name) if name.eq_ignore_ascii_case("builtin") => {
            return Ok(Some(resolution(VocalBackend::Builtin, name)));
        }
        Some(name) => name,
        None => match cfg.backends.len() {
            0 => return Ok(None),
            1 => cfg.backends.keys().next().map_or("", String::as_str),
            _ => {
                return Err(config_error(VocalConfigProblem::AmbiguousBackend {
                    available: available(),
                }));
            }
        },
    };
    let Some(entry) = cfg.backends.get(name) else {
        return Err(config_error(VocalConfigProblem::UnknownDefaultBackend {
            name: name.to_owned(),
            available: available(),
        }));
    };
    let raw_entry = raw.get("backends").and_then(|b| b.get(name));
    let backend =
        backend_from_config_entry(name, entry, raw_entry, cfg_dir, home).ok_or_else(|| {
            config_error(VocalConfigProblem::EmptyCommand {
                name: name.to_owned(),
            })
        })?;
    Ok(Some(resolution(backend, name)))
}

impl VocalBackend {
    /// An external command named after its program's file name, with no
    /// fingerprint paths.
    fn command(program: PathBuf, args: Vec<OsString>) -> Self {
        let name = program
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| program.to_string_lossy().into_owned());
        Self::Command {
            program,
            args,
            timeout: DEFAULT_BACKEND_TIMEOUT,
            name,
            fingerprint_paths: Vec::new(),
            config_entry: None,
        }
    }

    /// Reads `$MZ_VOCAL_BACKEND`; when unset or empty, falls back to
    /// `$XDG_CONFIG_HOME/mz/vocals.json` (or `~/.config/mz/vocals.json`), and
    /// finally to the built-in formant voice. Set `MZ_VOCAL_BACKEND=builtin` to
    /// force the built-in voice explicitly.
    pub fn from_env() -> Self {
        Self::resolve_from_env().backend
    }

    /// Resolves the active vocal backend together with its configuration source.
    pub fn resolve_from_env() -> VocalBackendResolution {
        Self::resolve_for_piece(None)
    }

    /// Resolves the active vocal backend for a piece directory, honoring:
    /// `$MZ_VOCAL_BACKEND` -> `$MZ_VOCAL_CONFIG` -> `<piece_root>/vocals.json`
    /// -> `$XDG_CONFIG_HOME/mz/vocals.json` -> built-in formant fallback.
    /// A configuration that cannot select a backend yields the built-in voice
    /// with [`VocalBackendOrigin::InvalidConfig`]; renders use
    /// [`Self::try_resolve_for_piece`], which returns it as an error.
    pub fn resolve_for_piece(piece_root: Option<&Path>) -> VocalBackendResolution {
        Self::resolve_for_piece_with(piece_root, |name| std::env::var_os(name))
    }

    /// Like [`Self::resolve_for_piece`], but a `vocals.json` that exists and
    /// cannot select a backend (unreadable, malformed, an unknown
    /// `default_backend`, several backends and no `default_backend`, an empty
    /// command) is a [`VocalError::Config`].
    pub fn try_resolve_for_piece(
        piece_root: Option<&Path>,
    ) -> Result<VocalBackendResolution, VocalError> {
        Self::try_resolve_for_piece_with(piece_root, |name| std::env::var_os(name))
    }

    /// Deterministic variant of [`Self::resolve_from_env`] reading environment variables via `var`.
    pub fn resolve_from_env_with(var: impl Fn(&str) -> Option<OsString>) -> VocalBackendResolution {
        Self::resolve_for_piece_with(None, var)
    }

    /// Deterministic variant of [`Self::resolve_for_piece`] reading environment variables via `var`.
    pub fn resolve_for_piece_with(
        piece_root: Option<&Path>,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> VocalBackendResolution {
        match Self::try_resolve_for_piece_with(piece_root, var) {
            Ok(resolution) => resolution,
            Err(VocalError::Config { path, problem }) => VocalBackendResolution {
                backend: Self::Builtin,
                origin: VocalBackendOrigin::InvalidConfig { path, problem },
            },
            // Resolution reports configuration errors only.
            Err(_) => VocalBackendResolution {
                backend: Self::Builtin,
                origin: VocalBackendOrigin::UnconfiguredFallback {
                    checked_config: None,
                },
            },
        }
    }

    /// Deterministic variant of [`Self::try_resolve_for_piece`] reading environment variables via `var`.
    pub fn try_resolve_for_piece_with(
        piece_root: Option<&Path>,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Result<VocalBackendResolution, VocalError> {
        let home = var("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
        if let Some(env_val) = var(VOCAL_BACKEND_ENV) {
            let is_blank = env_val.to_str().is_some_and(|s| s.trim().is_empty());
            if !is_blank {
                let backend = Self::parse_with_home(&env_val, home.as_deref());
                let origin = match backend {
                    Self::Builtin => VocalBackendOrigin::EnvBuiltin,
                    Self::Command { .. } => VocalBackendOrigin::EnvCommand,
                };
                return Ok(VocalBackendResolution { backend, origin });
            }
        }

        let user_vocals_path = xdg_mz_config_dir(&var).map(|d| d.join("vocals.json"));
        let mut config_candidates: Vec<PathBuf> = Vec::with_capacity(3);
        let mut push_unique = |cand: PathBuf| {
            if !config_candidates.contains(&cand) {
                config_candidates.push(cand);
            }
        };
        if let Some(env_cfg) = var(VOCAL_CONFIG_ENV)
            && env_cfg.to_str().is_none_or(|s| !s.trim().is_empty())
        {
            push_unique(PathBuf::from(expand_tilde_os(&env_cfg, home.as_deref())));
        }
        if let Some(root) = piece_root {
            push_unique(root.join("vocals.json"));
        }
        if let Some(ref user_path) = user_vocals_path {
            push_unique(user_path.clone());
        }

        for path in &config_candidates {
            if let Some(resolved) = resolve_backend_from_config_file(path, home.as_deref())? {
                return Ok(resolved);
            }
        }

        Ok(VocalBackendResolution {
            backend: Self::Builtin,
            origin: VocalBackendOrigin::UnconfiguredFallback {
                checked_config: user_vocals_path,
            },
        })
    }

    /// The identity hashed into phrase keys when this backend sings `voice_id`
    /// for the piece at `piece_root`.
    pub fn identity(
        &self,
        voice_id: &str,
        piece_root: Option<&Path>,
    ) -> Result<VocalBackendIdentity, VocalError> {
        self.identity_with(voice_id, piece_root, |name| std::env::var_os(name))
    }

    /// Deterministic variant of [`Self::identity`] reading environment variables via `var`.
    pub fn identity_with(
        &self,
        voice_id: &str,
        piece_root: Option<&Path>,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Result<VocalBackendIdentity, VocalError> {
        let Self::Command {
            program,
            args,
            name,
            fingerprint_paths,
            config_entry,
            ..
        } = self
        else {
            return Ok(VocalBackendIdentity {
                name: "builtin".to_owned(),
                digest: crate::lru::key_digest(&[
                    b"mz-vocal-builtin",
                    vocal_formant::VERSION.as_bytes(),
                ]),
            });
        };
        let protocol = WORKER_PROTOCOL_VERSION.to_le_bytes();
        let mut fields: Vec<Vec<u8>> = vec![
            b"mz-vocal-backend-1".to_vec(),
            protocol.to_vec(),
            name.as_bytes().to_vec(),
            program.as_os_str().as_encoded_bytes().to_vec(),
        ];
        fields.push((args.len() as u64).to_le_bytes().to_vec());
        fields.extend(args.iter().map(|a| a.as_encoded_bytes().to_vec()));
        fields.push(config_entry.clone().unwrap_or_default().into_bytes());
        for path in fingerprint_paths {
            fields.push(path.as_os_str().as_encoded_bytes().to_vec());
            fields.push(tree_fingerprint(path)?);
        }
        // Options only the worker reads. Standard fields already reach the
        // request (the prompt by content), so its path stays out of the key.
        let profile = resolve_voice_entry_with(voice_id, piece_root, var)?
            .map(|(_, entry)| worker_private_profile(&entry))
            .unwrap_or_default();
        fields.push(profile.into_bytes());
        let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
        Ok(VocalBackendIdentity {
            name: name.clone(),
            digest: crate::lru::key_digest(&refs),
        })
    }

    /// An existing file is run as is (spaces allowed); `"builtin"` selects the
    /// built-in voice; anything else is split on whitespace into a program and
    /// arguments. No shell is involved.
    pub fn parse(value: &OsStr) -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        Self::parse_with_home(value, home.as_deref())
    }

    fn parse_with_home(value: &OsStr, home: Option<&Path>) -> Self {
        let command = Self::command;
        if let Some(text) = value.to_str() {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("builtin") {
                return Self::Builtin;
            }
        }
        let expanded_whole = expand_tilde_os(value, home);
        if Path::new(&expanded_whole).is_file() {
            return command(expanded_whole.into(), Vec::new());
        }
        let Some(text) = value.to_str() else {
            return command(expanded_whole.into(), Vec::new());
        };
        let mut words = text.split_whitespace();
        match words.next() {
            Some(program) => command(
                expand_tilde_str(program, home),
                words
                    .map(|w| expand_tilde_str(w, home).into_os_string())
                    .collect(),
            ),
            None => Self::Builtin,
        }
    }
}

/// Voice profile keys that [`parse_voice_config_entry`] reads into the request.
const STANDARD_PROFILE_KEYS: &[&str] = &[
    "prompt_wav",
    "prompt",
    "prompt_text",
    "text",
    "control",
    "control_mode",
    "cfg",
    "steps",
    "seed",
    "phrase_gap_s",
    "depends",
];

/// The profile entry without its standard keys, as canonical JSON (object
/// keys sorted). Empty for a bare prompt path.
fn worker_private_profile(entry: &serde_json::Value) -> String {
    let serde_json::Value::Object(map) = entry else {
        return String::new();
    };
    let private: BTreeMap<&String, &serde_json::Value> = map
        .iter()
        .filter(|(key, _)| !STANDARD_PROFILE_KEYS.contains(&key.as_str()))
        .collect();
    if private.is_empty() {
        return String::new();
    }
    serde_json::to_string(&private).unwrap_or_default()
}

/// What tells one state of a file from another without reading it. An edit can
/// restore the size and the modification time, but not the change time.
#[cfg(unix)]
type FileStamp = (u64, u64, u64, i64, i64, i64, i64);
#[cfg(not(unix))]
type FileStamp = (u64, std::time::SystemTime);

fn file_stamp(meta: &std::fs::Metadata) -> Option<FileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ))
    }
    #[cfg(not(unix))]
    Some((meta.len(), meta.modified().ok()?))
}

/// Content digest of a fingerprinted file. A large one, such as a model, is
/// memoized per process by path and [`FileStamp`] so it is read once; a small
/// one is always read, since an edit within one tick of a coarse file system
/// clock keeps the stamp.
fn memoized_file_digest(path: &Path) -> Result<Option<[u8; 32]>, VocalError> {
    type Memo = std::collections::HashMap<PathBuf, (FileStamp, [u8; 32])>;
    static MEMO: std::sync::Mutex<Option<Memo>> = std::sync::Mutex::new(None);
    let stamp = std::fs::metadata(path)
        .ok()
        .filter(|m| m.len() >= 1 << 16)
        .and_then(|m| file_stamp(&m));
    if let Some(stamp) = stamp
        && let Ok(memo) = MEMO.lock()
        && let Some(&(known, digest)) = memo.as_ref().and_then(|memo| memo.get(path))
        && known == stamp
    {
        return Ok(Some(digest));
    }
    let digest = file_digest(path)?;
    if let (Some(stamp), Some(digest)) = (stamp, digest)
        && let Ok(mut memo) = MEMO.lock()
    {
        memo.get_or_insert_with(Memo::new)
            .insert(path.to_path_buf(), (stamp, digest));
    }
    Ok(digest)
}

/// Content fingerprint of a file, or of every file below a directory (by
/// relative path, in sorted order) except Python's bytecode, which a worker
/// writes as it runs. Links are followed, but each directory is read once:
/// other routes to it count as links to the first. A missing path is an error:
/// a configured fingerprint that hashes nothing would silently stop
/// invalidating the cache.
fn tree_fingerprint(root: &Path) -> Result<Vec<u8>, VocalError> {
    let unreadable = |path: &Path, source| VocalError::Fingerprint {
        path: path.to_path_buf(),
        source,
    };
    let meta = std::fs::metadata(root).map_err(|e| unreadable(root, e))?;
    if !meta.is_dir() {
        let digest = memoized_file_digest(root)?
            .ok_or_else(|| unreadable(root, io::Error::from(io::ErrorKind::NotFound)))?;
        return Ok(digest.to_vec());
    }
    // What each path below the root holds: a file, or a directory first read
    // at another path.
    let mut entries = std::collections::BTreeMap::new();
    let mut seen = std::collections::HashMap::new();
    // Breadth first in sorted order, so which route is the first is settled.
    let mut queue = std::collections::VecDeque::from([PathBuf::new()]);
    while let Some(relative) = queue.pop_front() {
        let dir = root.join(&relative);
        let real = std::fs::canonicalize(&dir).map_err(|e| unreadable(&dir, e))?;
        if let Some(first) = seen.get(&real) {
            entries.insert(relative, Some(PathBuf::clone(first)));
            continue;
        }
        seen.insert(real, relative.clone());
        let mut below = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(|e| unreadable(&dir, e))? {
            let entry = entry.map_err(|e| unreadable(&dir, e))?;
            let path = entry.path();
            let meta = std::fs::metadata(&path).map_err(|e| unreadable(&path, e))?;
            let relative = relative.join(entry.file_name());
            if !meta.is_dir() {
                entries.insert(relative, None);
            } else if entry.file_name() != "__pycache__" {
                below.push(relative);
            }
        }
        below.sort();
        queue.extend(below);
    }
    let mut fingerprint = Vec::with_capacity(entries.len() * 64);
    for (relative, linked) in &entries {
        let name = relative.as_os_str().as_encoded_bytes();
        let key = if let Some(first) = linked {
            crate::lru::key_digest(&[name, b"directory", first.as_os_str().as_encoded_bytes()])
        } else {
            let path = root.join(relative);
            let digest = memoized_file_digest(&path)?
                .ok_or_else(|| unreadable(&path, io::Error::from(io::ErrorKind::NotFound)))?;
            crate::lru::key_digest(&[name, &digest])
        };
        fingerprint.extend_from_slice(key.as_bytes());
    }
    Ok(fingerprint)
}

/// Mixes one or more full-timeline [`VocalRenderOutput`] buffers (for example,
/// when a single part switches `Vocal(voice = ...)` across sections) into one
/// combined stereo render.
pub fn mix_vocal_renders(
    mut outputs: Vec<VocalRenderOutput>,
    sample_rate: u32,
    total_frames: u64,
) -> VocalRenderOutput {
    if outputs.len() == 1 {
        return outputs.pop().unwrap();
    }
    let frames = total_frames as usize;
    let mut left = vec![0.0_f32; frames];
    let mut right = vec![0.0_f32; frames];
    let mut any_builtin = false;
    let mut any_external = false;
    let mut all_cached = !outputs.is_empty();
    let mut phrases = Vec::new();
    for out in outputs {
        any_builtin |= out.source != VocalSource::ExternalBackend;
        any_external |= out.source != VocalSource::BuiltinFormant;
        if !out.cache_hit {
            all_cached = false;
        }
        for (dst, src) in left.iter_mut().zip(&out.left) {
            *dst += *src;
        }
        for (dst, src) in right.iter_mut().zip(&out.right) {
            *dst += *src;
        }
        phrases.extend(out.phrases);
    }
    phrases.sort_by_key(|p| p.start_frame);
    VocalRenderOutput {
        sample_rate,
        left,
        right,
        source: match (any_builtin, any_external) {
            (true, true) => VocalSource::Mixed,
            (_, true) => VocalSource::ExternalBackend,
            _ => VocalSource::BuiltinFormant,
        },
        cache_hit: all_cached,
        audio_path: None,
        phrases,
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

    /// Opens the shared vocal cache (`$MZ_VOCAL_CACHE_DIR` or `$XDG_CACHE_HOME/mz/vocals`)
    /// with the given byte budget.
    pub fn open_default(max_bytes: u64) -> Result<Self, VocalError> {
        let root = default_vocal_cache_dir().ok_or(VocalError::NoCacheDir)?;
        Ok(Self::new(root, max_bytes)?)
    }

    /// Opens the shared vocal cache with the canonical budget (`$MZ_VOCAL_CACHE_MAX_BYTES`
    /// or [`DEFAULT_VOCAL_CACHE_BYTES`]).
    pub fn open_default_configured() -> Result<Self, VocalError> {
        Self::open_default(default_vocal_cache_max_bytes())
    }

    pub fn root(&self) -> &Path {
        self.lru.root()
    }

    pub fn max_bytes(&self) -> u64 {
        self.lru.max_bytes()
    }

    fn builtin_root(&self) -> PathBuf {
        self.lru.root().join(BUILTIN_CACHE_SUBDIR)
    }

    fn builtin_max_bytes(&self) -> u64 {
        self.lru.max_bytes().min(DEFAULT_BUILTIN_CACHE_BYTES)
    }

    fn open_builtin_lru(&self, create: bool) -> io::Result<Option<DiskLru>> {
        let dir = self.builtin_root();
        if !create && !dir.is_dir() {
            return Ok(None);
        }
        Ok(Some(DiskLru::open(
            dir,
            self.builtin_max_bytes(),
            EXTENSION,
        )?))
    }

    pub fn total_bytes(&self) -> io::Result<u64> {
        let ext = self.lru.total_bytes()?;
        let builtin = match self.open_builtin_lru(false)? {
            Some(b) => b.total_bytes()?,
            None => 0,
        };
        Ok(ext.saturating_add(builtin))
    }

    /// Key of a whole-track built-in render. The built-in voice ignores the
    /// prompt recording, so only the request's fields count.
    fn key(request: &VocalSynthRequest) -> String {
        let body = serde_json::to_vec(request).unwrap_or_default();
        crate::lru::key_digest(&[
            b"mz-vocal-builtin-3",
            muz_graph::identity::AUDIO_BUILD_ID.as_bytes(),
            &body,
        ])
    }

    /// A cached built-in render of the whole track by the current voice,
    /// isolated under `<cache_root>/builtin/` so formant previews never evict
    /// external GPU phrase renders.
    fn lookup_builtin(&self, request: &VocalSynthRequest) -> Option<VocalRenderOutput> {
        let key = Self::key(request);
        let builtin_lru = self.open_builtin_lru(false).ok()??;
        // An unreadable entry is only a miss.
        let entry = builtin_lru.get(&key).ok()??;
        if entry.tag != vocal_formant::VERSION {
            return None;
        }
        let frames = request.total_frames as usize;
        match decode_wav(Cursor::new(entry.data), request.sample_rate, frames) {
            Ok((mut left, mut right)) => {
                left.resize(frames, 0.0);
                right.resize(frames, 0.0);
                Some(VocalRenderOutput {
                    sample_rate: request.sample_rate,
                    left,
                    right,
                    source: VocalSource::BuiltinFormant,
                    cache_hit: true,
                    audio_path: Some(entry.path),
                    phrases: Vec::new(),
                })
            }
            Err(_) => {
                let _ = builtin_lru.remove(&key);
                None
            }
        }
    }

    /// Stores a built-in formant render in the isolated `builtin/` subdir.
    fn store_builtin(
        &self,
        key: &str,
        sample_rate: u32,
        (left, right): (&[f32], &[f32]),
        tag: &str,
    ) -> Result<Option<PathBuf>, VocalError> {
        let wav = encode_wav(sample_rate, left, right)?;
        let Some(builtin_lru) = self.open_builtin_lru(true).ok().flatten() else {
            return Ok(None);
        };
        Ok(builtin_lru.put(key, &wav, tag).ok().flatten())
    }

    /// A cached external render of one phrase.
    fn lookup_phrase(&self, request: &VocalSynthRequest) -> Option<PhraseTake> {
        let key = &request.request_digest;
        let entry = self.lru.get(key).ok()??;
        if entry.tag != EXTERNAL_TAG {
            return None;
        }
        let alignment = entry
            .details
            .and_then(|v| serde_json::from_value::<VocalAlignment>(v).ok())
            .filter(|a| a.matches(request));
        let limit = phrase_limit(request);
        decode_wav(Cursor::new(entry.data), request.sample_rate, limit)
            .map(|audio| PhraseTake { audio, alignment })
            .inspect_err(|_| {
                let _ = self.lru.remove(key);
            })
            .ok()
    }

    /// Fast non-decoding check whether an external-backend render for one phrase is cached.
    pub fn has_phrase_hit(&self, request: &VocalSynthRequest) -> bool {
        self.lru
            .get(&request.request_digest)
            .ok()
            .flatten()
            .is_some_and(|e| e.tag == EXTERNAL_TAG)
    }

    /// Content of the actual cached audio, including replacements under
    /// an unchanged phrase key. Used by offline mix caches.
    pub fn phrase_audio_digest(&self, phrase: &VocalPhrase) -> Option<[u8; 32]> {
        let entry = self.lru.get(&phrase.request.request_digest).ok()??;
        (entry.tag == EXTERNAL_TAG).then(|| {
            use sha2::Digest;
            sha2::Sha256::digest(&entry.data).into()
        })
    }

    /// Verify a cached phrase and inspect its alignment without running a
    /// worker. A hit from an audio-only backend has no alignment.
    pub fn inspect_phrase(&self, phrase: &VocalPhrase) -> Option<CachedVocalInfo> {
        let take = self.lookup_phrase(&phrase.request)?;
        Some(CachedVocalInfo {
            silent: take.audio.0.iter().chain(&take.audio.1).all(|&v| v == 0.0),
            alignment: take.alignment,
        })
    }
}

/// Metadata for a decodable external take.
pub struct CachedVocalInfo {
    pub silent: bool,
    pub alignment: Option<VocalAlignment>,
}

struct PhraseTake {
    audio: Stereo,
    alignment: Option<VocalAlignment>,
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
    /// The worker protocol version the answer is written in.
    #[serde(default)]
    protocol: Option<u32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WorkerMessage {
    Response(WorkerResponse),
    Progress { protocol: u32, phrase_done: String },
}

/// Forward progress until the first response, skipping log lines.
fn read_response(mut stdout: impl BufRead, tx: mpsc::SyncSender<WorkerMessage>) {
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(n) = (&mut stdout)
            .take(MAX_RESPONSE_LINE)
            .read_until(b'\n', &mut line)
        else {
            break;
        };
        if n == 0 {
            break;
        }
        if let Ok(message) = serde_json::from_slice(&line) {
            let last = matches!(message, WorkerMessage::Response(_));
            if tx.send(message).is_err() || last {
                break;
            }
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
    extra_env: &[(OsString, OsString)],
    timeout: Duration,
    mut line: Vec<u8>,
    progress: &mut PhraseProgress<'_>,
) -> Result<(WorkerResponse, Reaper), VocalError> {
    line.push(b'\n');
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|source| VocalError::Spawn {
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
    let (response_tx, response_rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        read_response(&mut stdout, response_tx);
        let _ = io::copy(&mut stdout, &mut io::sink());
    });
    let (stderr_tx, stderr_rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = stderr_tx.send(keep_tail(stderr));
    });
    loop {
        // A stream of notices must never extend the batch deadline.
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(VocalError::Timeout)?;
        match response_rx.recv_timeout(remaining) {
            Ok(WorkerMessage::Response(response)) => return Ok((response, child)),
            Ok(WorkerMessage::Progress {
                protocol,
                phrase_done,
            }) => {
                if protocol == WORKER_PROTOCOL_VERSION {
                    progress.record(&phrase_done);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let status = child.wait_until(deadline.min(Instant::now() + EXIT_GRACE));
                let stderr = stderr_rx
                    .recv_timeout(Duration::from_millis(500))
                    .unwrap_or_default();
                return Err(VocalError::NoResponse { status, stderr });
            }
            Err(RecvTimeoutError::Timeout) => return Err(VocalError::Timeout),
        }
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
    name: &'a str,
    extra_env: Vec<(OsString, OsString)>,
    timeout: Duration,
}

fn worker_env_for_piece(
    cache: &VocalCache,
    piece_root: Option<&Path>,
) -> Vec<(OsString, OsString)> {
    let mut env = vec![(
        OsString::from(VOCAL_CACHE_DIR_ENV),
        cache.root().as_os_str().to_os_string(),
    )];
    if let Some(root) = piece_root {
        env.push((
            OsString::from(VOCAL_PIECE_ROOT_ENV),
            root.as_os_str().to_os_string(),
        ));
        let env_config_set = std::env::var_os(VOCAL_CONFIG_ENV)
            .is_some_and(|v| v.to_str().is_none_or(|s| !s.trim().is_empty()));
        if !env_config_set && let Some(piece_cfg) = discover_piece_vocal_config(root) {
            env.push((OsString::from(VOCAL_CONFIG_ENV), piece_cfg.into_os_string()));
        }
    }
    env
}

fn load_phrase(
    cache: &VocalCache,
    path: &Path,
    request: &VocalSynthRequest,
    alignment: Option<VocalAlignment>,
) -> Result<PhraseTake, VocalError> {
    let file = std::fs::File::open(path)?;
    let audio = decode_wav(
        BufReader::new(file),
        request.sample_rate,
        phrase_limit(request),
    )?;
    let wav = encode_wav(request.sample_rate, &audio.0, &audio.1)?;
    let details = alignment
        .as_ref()
        .and_then(|a| serde_json::to_value(a).ok());
    // A full or read-only cache must not discard a completed render.
    let _ = cache
        .lru
        .put_with_details(&request.request_digest, &wav, EXTERNAL_TAG, details);
    Ok(PhraseTake { audio, alignment })
}

/// One worker output can satisfy several occurrences of a repeated phrase.
/// Removing its key also deduplicates notices and validated batch results.
#[derive(Default)]
struct PhraseProgress<'a> {
    report: Option<&'a mut dyn FnMut(usize, usize)>,
    pending: BTreeMap<String, usize>,
    total: usize,
    ready: usize,
}

impl PhraseProgress<'_> {
    fn start(&mut self, ready: usize, total: usize) {
        self.total = total;
        self.ready = ready;
        if let Some(report) = &mut self.report {
            report(ready, total);
        }
    }

    fn record(&mut self, id: &str) {
        if let Some(n) = self.pending.remove(id)
            && self.ready + n < self.total
        {
            self.start(self.ready + n, self.total);
        }
    }

    // Reserve the final count for a successful, validated result.
    fn finish(&mut self) {
        if self.ready < self.total {
            self.start(self.total, self.total);
        }
    }
}

/// Runs the backend until every job has audio. Each finished phrase is cached
/// at once, so a later failure does not discard it.
fn run_jobs(
    command: &Backend<'_>,
    cache: &VocalCache,
    mut jobs: Vec<Job<'_>>,
    done: &mut BTreeMap<String, PhraseTake>,
    progress: &mut PhraseProgress<'_>,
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
        let Some(payload) = phrases::payload(&pending, command.name, progress.report.is_some())
        else {
            return Ok(());
        };
        let line = serde_json::to_vec(&payload).map_err(io::Error::from)?;
        // One run may render every pending phrase, so allow for each extra one.
        let extra = u32::try_from(jobs.len().saturating_sub(1)).unwrap_or(u32::MAX);
        let timeout = command
            .timeout
            .saturating_add((command.timeout / EXTRA_PHRASE_DIVISOR).saturating_mul(extra));
        let (reply, mut child) = call_backend(
            command.program,
            command.args,
            &command.extra_env,
            timeout,
            line,
            progress,
        )?;
        let WorkerResponse {
            mut response,
            rendered,
            protocol,
        } = reply;
        let before = jobs.len();
        let result = if protocol != Some(WORKER_PROTOCOL_VERSION) {
            // Nothing a worker speaking another protocol wrote is trusted.
            Err(VocalError::ProtocolMismatch {
                expected: WORKER_PROTOCOL_VERSION,
                found: protocol,
                backend_error: response.error,
            })
        } else if !response.ok {
            // Keep whatever a batch finished before failing.
            for job in &jobs {
                let _ = load_phrase(cache, &job.output_path, job.request, None);
            }
            Err(VocalError::Backend {
                error: response.error,
            })
        } else if response.alignments.iter().any(|(id, alignment)| {
            !jobs
                .iter()
                .any(|job| &job.request.request_digest == id && alignment.matches(job.request))
        }) {
            Err(VocalError::Backend {
                error: Some("invalid phrase alignment".into()),
            })
        } else if let Some(rendered) = rendered {
            let mut remaining = Vec::new();
            let mut result = Ok(());
            for job in jobs.drain(..) {
                if result.is_ok() && rendered.contains(&job.request.request_digest) {
                    match load_phrase(
                        cache,
                        &job.output_path,
                        job.request,
                        response.alignments.remove(&job.request.request_digest),
                    ) {
                        Ok(audio) => {
                            progress.record(&job.request.request_digest);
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
                .and_then(|path| {
                    load_phrase(
                        cache,
                        &path,
                        job.request,
                        response.alignments.remove(&job.request.request_digest),
                    )
                })
                .map(|audio| {
                    progress.record(&job.request.request_digest);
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
/// may overlap. What falls before the song's start is cut.
fn assemble(
    total_frames: usize,
    phrases: &[VocalPhrase],
    audio: &BTreeMap<String, PhraseTake>,
) -> Stereo {
    let mut mix = (vec![0.0_f32; total_frames], vec![0.0_f32; total_frames]);
    for phrase in phrases {
        let Some(PhraseTake {
            audio: (left, right),
            ..
        }) = audio.get(&phrase.request.request_digest)
        else {
            continue;
        };
        let start = (phrase.start_frame.max(0) as usize).min(total_frames);
        let cut = phrase.start_frame.min(0).unsigned_abs() as usize;
        for (target, source) in [(&mut mix.0, left), (&mut mix.1, right)] {
            for (out, &sample) in target[start..].iter_mut().zip(source.iter().skip(cut)) {
                *out += sample;
            }
        }
    }
    mix
}

/// What a phrase key depends on besides the phrase: `identity` and the
/// content of the files `request` names. A missing `depends` file is an error.
fn key_context<'a>(
    request: &VocalSynthRequest,
    identity: &'a VocalBackendIdentity,
) -> Result<KeyContext<'a>, VocalError> {
    Ok(KeyContext {
        backend: &identity.digest,
        prompt: phrases::prompt_fingerprint(request)?,
        depends: (request.depends.iter())
            .map(|path| tree_fingerprint(Path::new(path)))
            .collect::<Result<_, _>>()?,
    })
}

/// The phrases `request` is synthesized in by the backend `identity`
/// describes, keyed as that backend caches them.
pub fn plan_vocal_phrases_for(
    request: &VocalSynthRequest,
    identity: &VocalBackendIdentity,
) -> Result<Vec<VocalPhrase>, VocalError> {
    validate(request)?;
    Ok(phrases::plan(request, &key_context(request, identity)?))
}

/// The phrases `request` is synthesized in by the backend configured for
/// `piece_root` ([`VocalBackend::try_resolve_for_piece`]).
pub fn plan_vocal_phrases_for_piece(
    request: &VocalSynthRequest,
    piece_root: Option<&Path>,
) -> Result<Vec<VocalPhrase>, VocalError> {
    let resolution = VocalBackend::try_resolve_for_piece(piece_root)?;
    let identity = resolution.backend.identity(&request.voice_id, piece_root)?;
    plan_vocal_phrases_for(request, &identity)
}

/// The phrases `request` is synthesized in by the backend the environment
/// configures, without a piece directory.
pub fn plan_vocal_phrases(request: &VocalSynthRequest) -> Result<Vec<VocalPhrase>, VocalError> {
    plan_vocal_phrases_for_piece(request, None)
}

/// Renders `request` through `backend`, memoized in `cache`. `fresh` skips the
/// lookups and overwrites the entries.
///
/// External backends are only asked for phrases missing from the cache. The
/// built-in voice renders the whole track and never plays external audio.
pub fn synthesize_vocals_with(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    backend: &VocalBackend,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    synthesize_vocals_with_piece(request, cache, backend, None, fresh)
}

/// Like [`synthesize_vocals_with`], also forwarding `piece_root` (and its piece-local
/// `vocals.json` when `$MZ_VOCAL_CONFIG` is unset) to the spawned external worker.
pub fn synthesize_vocals_with_piece(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    backend: &VocalBackend,
    piece_root: Option<&Path>,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    synthesize_with_progress(
        request,
        cache,
        backend,
        piece_root,
        fresh,
        &mut PhraseProgress::default(),
    )
}

fn synthesize_with_progress(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    backend: &VocalBackend,
    piece_root: Option<&Path>,
    fresh: bool,
    progress: &mut PhraseProgress<'_>,
) -> Result<VocalRenderOutput, VocalError> {
    validate(request)?;
    let VocalBackend::Command {
        program,
        args,
        timeout,
        name,
        ..
    } = backend
    else {
        progress.start(0, 1);
        let output = render_builtin(request, cache, fresh)?;
        progress.finish();
        return Ok(output);
    };
    let identity = backend.identity(&request.voice_id, piece_root)?;
    let frames = request.total_frames as usize;
    let phrases = phrases::plan(request, &key_context(request, &identity)?);
    let mut audio = BTreeMap::new();
    if !fresh {
        for phrase in &phrases {
            if let Some(hit) = cache.lookup_phrase(&phrase.request) {
                audio.insert(phrase.request.request_digest.clone(), hit);
            }
        }
    }
    let mut renders: Vec<_> = phrases
        .iter()
        .map(|p| VocalPhraseRender {
            alignment: None,
            source: VocalSource::ExternalBackend,
            start_frame: p.start_frame,
            digest: p.request.request_digest.clone(),
            cache_hit: audio.contains_key(&p.request.request_digest),
        })
        .collect();
    let cached_count = renders.iter().filter(|r| r.cache_hit).count();
    let all_cached = cached_count == renders.len();
    progress.start(cached_count, renders.len());

    let staging = Staging::new(cache.root())?;
    let mut jobs: Vec<Job<'_>> = Vec::new();
    for (index, phrase) in phrases.iter().enumerate() {
        let digest = &phrase.request.request_digest;
        // Repeated phrases share one render.
        if audio.contains_key(digest) {
            continue;
        }
        let repeats = progress.pending.entry(digest.clone()).or_default();
        *repeats += 1;
        if *repeats == 1 {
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
        name,
        extra_env: worker_env_for_piece(cache, piece_root),
        timeout: *timeout,
    };
    run_jobs(&command, cache, jobs, &mut audio, progress)?;
    progress.finish();
    for render in &mut renders {
        render.alignment = audio
            .get(&render.digest)
            .and_then(|take| take.alignment.clone());
    }

    // Never store the assembled track: it would shadow later phrase renders.
    let (left, right) = assemble(frames, &phrases, &audio);
    Ok(VocalRenderOutput {
        sample_rate: request.sample_rate,
        left,
        right,
        source: VocalSource::ExternalBackend,
        cache_hit: !renders.is_empty() && all_cached,
        audio_path: None,
        phrases: renders,
    })
}

/// The built-in voice's whole-track render, memoized in the isolated
/// `builtin/` subdirectory.
fn render_builtin(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    if !fresh && let Some(hit) = cache.lookup_builtin(request) {
        return Ok(hit);
    }
    let mono = vocal_formant::render(request);
    let audio_path = cache.store_builtin(
        &VocalCache::key(request),
        request.sample_rate,
        (&mono, &mono),
        vocal_formant::VERSION,
    )?;
    Ok(VocalRenderOutput {
        sample_rate: request.sample_rate,
        left: mono.clone(),
        right: mono,
        source: VocalSource::BuiltinFormant,
        cache_hit: false,
        audio_path,
        phrases: Vec::new(),
    })
}

/// Non-blocking cache-first vocal assembly for live interactive playback (such as `mz desk`),
/// with the backend configured by the environment and no piece directory. See
/// [`synthesize_vocals_cached_or_preview_for_piece`].
pub fn synthesize_vocals_cached_or_preview(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
) -> Result<VocalRenderOutput, VocalError> {
    synthesize_vocals_cached_or_preview_for_piece(request, None, cache_dir)
}

/// Non-blocking cache-first vocal assembly for live interactive playback (such as `mz desk`)
/// with the backend configured for `piece_root`.
///
/// Never spawns an external synthesis backend and never writes to the external phrase LRU.
/// When an external backend is configured:
/// - When every phrase is cached, returns the assembled external audio (`cache_hit: true`).
/// - When some phrases are cached and others are missing, uses the cached external audio for
///   hits and fills only the missing phrases with fast in-memory built-in formant synthesis.
/// - When no phrases are cached, renders the built-in formant preview (memoized only in the
///   isolated `builtin/` subdir).
///
/// When the built-in voice is selected, only the built-in voice is heard.
pub fn synthesize_vocals_cached_or_preview_for_piece(
    request: &VocalSynthRequest,
    piece_root: Option<&Path>,
    cache_dir: Option<&Path>,
) -> Result<VocalRenderOutput, VocalError> {
    let cache = match cache_dir {
        Some(root) => VocalCache::new(root, default_vocal_cache_max_bytes())?,
        None => VocalCache::open_default_configured()?,
    };
    let resolution = VocalBackend::try_resolve_for_piece(piece_root)?;
    let identity = match &resolution.backend {
        VocalBackend::Builtin => None,
        backend => Some(backend.identity(&request.voice_id, piece_root)?),
    };
    synthesize_vocals_cached_or_preview_as(request, &cache, identity.as_ref())
}

/// Like [`synthesize_vocals_cached_or_preview`] using an explicit [`VocalCache`].
pub fn synthesize_vocals_cached_or_preview_with(
    request: &VocalSynthRequest,
    cache: &VocalCache,
) -> Result<VocalRenderOutput, VocalError> {
    let resolution = VocalBackend::try_resolve_for_piece(None)?;
    let identity = match &resolution.backend {
        VocalBackend::Builtin => None,
        backend => Some(backend.identity(&request.voice_id, None)?),
    };
    synthesize_vocals_cached_or_preview_as(request, cache, identity.as_ref())
}

/// Cache-first assembly of the phrases the external backend `identity`
/// describes rendered; `None` is the built-in voice, which plays no cached
/// external audio.
pub fn synthesize_vocals_cached_or_preview_as(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    identity: Option<&VocalBackendIdentity>,
) -> Result<VocalRenderOutput, VocalError> {
    validate(request)?;
    let Some(identity) = identity else {
        return render_builtin(request, cache, false);
    };
    let frames = request.total_frames as usize;
    let phrases = phrases::plan(request, &key_context(request, identity)?);
    let mut audio = BTreeMap::new();
    for phrase in &phrases {
        if let Some(hit) = cache.lookup_phrase(&phrase.request) {
            audio.insert(phrase.request.request_digest.clone(), hit);
        }
    }
    let renders: Vec<_> = phrases
        .iter()
        .map(|p| VocalPhraseRender {
            alignment: audio
                .get(&p.request.request_digest)
                .and_then(|take| take.alignment.clone()),
            source: if audio.contains_key(&p.request.request_digest) {
                VocalSource::ExternalBackend
            } else {
                VocalSource::BuiltinFormant
            },
            start_frame: p.start_frame,
            digest: p.request.request_digest.clone(),
            cache_hit: audio.contains_key(&p.request.request_digest),
        })
        .collect();
    let any_cached = renders.iter().any(|r| r.cache_hit);
    let all_cached = !renders.is_empty() && renders.iter().all(|r| r.cache_hit);
    if !any_cached {
        return render_builtin(request, cache, false);
    }
    if !all_cached {
        for phrase in &phrases {
            let digest = &phrase.request.request_digest;
            if !audio.contains_key(digest) {
                let mono = vocal_formant::render(&phrase.request);
                audio.insert(
                    digest.clone(),
                    PhraseTake {
                        audio: (mono.clone(), mono),
                        alignment: None,
                    },
                );
            }
        }
    }
    let (left, right) = assemble(frames, &phrases, &audio);
    Ok(VocalRenderOutput {
        sample_rate: request.sample_rate,
        left,
        right,
        source: if all_cached {
            VocalSource::ExternalBackend
        } else {
            VocalSource::Mixed
        },
        cache_hit: all_cached,
        audio_path: None,
        phrases: renders,
    })
}

/// A render together with how its backend was chosen and, when the built-in
/// voice replaced a failed external backend, that backend's failure.
#[derive(Debug)]
pub struct VocalSynthOutcome {
    pub output: VocalRenderOutput,
    pub resolution: VocalBackendResolution,
    /// `Some` only under [`VocalFallbackPolicy::AllowBuiltin`]: the external
    /// backend failed and `output` is the built-in voice.
    pub backend_failure: Option<VocalError>,
}

/// Renders `request` with the backend configured for `piece_root`, cached
/// under `cache_dir`. A configuration error is always an error. A failure of
/// the external backend itself ([`VocalError::is_backend_failure`]) is an
/// error unless `policy` allows the built-in voice, in which case the outcome
/// carries the failure.
pub fn synthesize_vocals_for_piece(
    request: &VocalSynthRequest,
    piece_root: Option<&Path>,
    cache_dir: Option<&Path>,
    fresh: bool,
    policy: VocalFallbackPolicy,
) -> Result<VocalSynthOutcome, VocalError> {
    let (cache, resolution) = piece_backend(piece_root, cache_dir)?;
    synthesize_vocals_resolved_with_policy(request, &cache, resolution, piece_root, fresh, policy)
}

/// Like [`synthesize_vocals_for_piece`], reporting (finished, total) on the
/// caller thread. The initial count includes cache hits. Each occurrence
/// counts once. The built-in voice renders the entire request as one unit.
pub fn synthesize_vocals_for_piece_monitored(
    request: &VocalSynthRequest,
    piece_root: Option<&Path>,
    cache_dir: Option<&Path>,
    fresh: bool,
    policy: VocalFallbackPolicy,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<VocalSynthOutcome, VocalError> {
    let (cache, resolution) = piece_backend(piece_root, cache_dir)?;
    synthesize_resolved(
        request,
        &cache,
        resolution,
        piece_root,
        fresh,
        policy,
        PhraseProgress {
            report: Some(progress),
            ..Default::default()
        },
    )
}

fn piece_backend(
    piece_root: Option<&Path>,
    cache_dir: Option<&Path>,
) -> Result<(VocalCache, VocalBackendResolution), VocalError> {
    let cache = match cache_dir {
        Some(root) => VocalCache::new(root, default_vocal_cache_max_bytes())?,
        None => VocalCache::open_default_configured()?,
    };
    Ok((cache, VocalBackend::try_resolve_for_piece(piece_root)?))
}

/// [`synthesize_vocals_for_piece`] with an explicit cache and resolution.
pub fn synthesize_vocals_resolved_with_policy(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    resolution: VocalBackendResolution,
    piece_root: Option<&Path>,
    fresh: bool,
    policy: VocalFallbackPolicy,
) -> Result<VocalSynthOutcome, VocalError> {
    synthesize_resolved(
        request,
        cache,
        resolution,
        piece_root,
        fresh,
        policy,
        PhraseProgress::default(),
    )
}

fn synthesize_resolved(
    request: &VocalSynthRequest,
    cache: &VocalCache,
    resolution: VocalBackendResolution,
    piece_root: Option<&Path>,
    fresh: bool,
    policy: VocalFallbackPolicy,
    mut progress: PhraseProgress<'_>,
) -> Result<VocalSynthOutcome, VocalError> {
    match synthesize_with_progress(
        request,
        cache,
        &resolution.backend,
        piece_root,
        fresh,
        &mut progress,
    ) {
        Ok(output) => Ok(VocalSynthOutcome {
            output,
            resolution,
            backend_failure: None,
        }),
        Err(error) if error.is_backend_failure() && policy.allows_builtin() => {
            let output = render_builtin(request, cache, fresh)?;
            progress.finish();
            Ok(VocalSynthOutcome {
                output,
                resolution,
                backend_failure: Some(error),
            })
        }
        Err(error) => Err(error),
    }
}

/// Renders `request` with the backend selected for `piece_root` (`$MZ_VOCAL_BACKEND` ->
/// `$MZ_VOCAL_CONFIG` -> `<piece_root>/vocals.json` -> `$XDG_CONFIG_HOME/mz/vocals.json`),
/// cached under `cache_dir` (default `$MZ_VOCAL_CACHE_DIR` or `$XDG_CACHE_HOME/mz/vocals`),
/// returning both the rendered audio and backend resolution metadata. Any
/// failure, including the backend's, is an error.
pub fn synthesize_vocals_resolved_for_piece(
    request: &VocalSynthRequest,
    piece_root: Option<&Path>,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<(VocalRenderOutput, VocalBackendResolution), VocalError> {
    let outcome = synthesize_vocals_for_piece(
        request,
        piece_root,
        cache_dir,
        fresh,
        VocalFallbackPolicy::Error,
    )?;
    Ok((outcome.output, outcome.resolution))
}

/// Renders `request` with the backend selected by `$MZ_VOCAL_BACKEND` or
/// `$XDG_CONFIG_HOME/mz/vocals.json`, cached under `cache_dir` (default
/// `$MZ_VOCAL_CACHE_DIR` or `$XDG_CACHE_HOME/mz/vocals`), returning both the
/// rendered audio and backend resolution metadata so callers can warn on built-in
/// formant fallback.
pub fn synthesize_vocals_resolved(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<(VocalRenderOutput, VocalBackendResolution), VocalError> {
    synthesize_vocals_resolved_for_piece(request, None, cache_dir, fresh)
}

/// Renders `request` with the built-in formant synthesizer.
pub fn synthesize_vocals_builtin(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    let cache = match cache_dir {
        Some(root) => VocalCache::new(root, default_vocal_cache_max_bytes())?,
        None => VocalCache::open_default_configured()?,
    };
    synthesize_vocals_with(request, &cache, &VocalBackend::Builtin, fresh)
}

/// Renders `request` with the backend selected by `$MZ_VOCAL_BACKEND` or
/// `$XDG_CONFIG_HOME/mz/vocals.json`, cached under `cache_dir` (default
/// `$MZ_VOCAL_CACHE_DIR` or `$XDG_CACHE_HOME/mz/vocals`).
pub fn synthesize_vocals(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    synthesize_vocals_resolved(request, cache_dir, fresh).map(|(out, _)| out)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod P_plugins_cache_identity;
