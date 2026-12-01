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
/// Optional environment variable overriding the voice prompt config file (`voices.json`).
pub const VOCAL_CONFIG_ENV: &str = "MZ_VOCAL_CONFIG";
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

/// How [`VocalBackend::resolve_from_env`] selected the active vocal backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VocalBackendOrigin {
    /// `$MZ_VOCAL_BACKEND` specified an external command.
    EnvCommand,
    /// `$MZ_VOCAL_BACKEND=builtin` explicitly selected the built-in formant synth.
    EnvBuiltin,
    /// Loaded from `$XDG_CONFIG_HOME/mz/vocals.json` (or `~/.config/mz/vocals.json`).
    ConfigFile {
        path: PathBuf,
        backend_name: String,
    },
    /// Neither `$MZ_VOCAL_BACKEND` nor `vocals.json` configured an external backend.
    UnconfiguredFallback { checked_config: Option<PathBuf> },
}

/// Typed indicator explaining why a vocal track with lyrics rendered via the
/// built-in formant synthesizer instead of an external singing-voice backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VocalFallbackReason {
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
        if !has_lyrics || output.source != VocalSource::BuiltinFormant {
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
    default_prompt_dir: Option<String>,
    #[serde(default)]
    backends: BTreeMap<String, VocalBackendConfigEntry>,
    #[serde(default)]
    voices: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct VocalBackendConfigEntry {
    command: CommandSpec,
    #[serde(default)]
    #[allow(dead_code)]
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

fn backend_from_command_spec(spec: &CommandSpec, home: Option<&Path>) -> Option<VocalBackend> {
    match spec {
        CommandSpec::List(parts) => {
            let mut iter = parts.iter().filter(|s| !s.trim().is_empty());
            let first = iter.next()?;
            if first.trim().eq_ignore_ascii_case("builtin") {
                return Some(VocalBackend::Builtin);
            }
            let program = expand_tilde_str(first, home);
            let args = iter
                .map(|a| expand_tilde_str(a, home).into_os_string())
                .collect();
            Some(VocalBackend::Command {
                program,
                args,
                timeout: DEFAULT_BACKEND_TIMEOUT,
            })
        }
        CommandSpec::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(VocalBackend::parse_with_home(OsStr::new(trimmed), home))
        }
    }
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
            expanded
        } else {
            cfg_dir.join(expanded)
        };
        dirs.push(dir);
    }
    dirs.push(cfg_dir.to_path_buf());
    dirs
}

fn parse_voice_prompt_entry(
    entry: &serde_json::Value,
    base_dirs: &[PathBuf],
    home: Option<&Path>,
) -> Option<(String, Option<String>)> {
    let resolve_path = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let expanded = expand_tilde_str(trimmed, home);
        let full = if expanded.is_absolute() {
            expanded
        } else {
            base_dirs
                .iter()
                .map(|base| base.join(&expanded))
                .find(|cand| cand.is_file())
                .unwrap_or_else(|| {
                    base_dirs
                        .first()
                        .map_or(expanded.clone(), |base| base.join(&expanded))
                })
        };
        Some(full.to_string_lossy().into_owned())
    };
    match entry {
        serde_json::Value::String(s) => resolve_path(s).map(|p| (p, None)),
        serde_json::Value::Object(map) => {
            let raw_wav = map
                .get("prompt_wav")
                .or_else(|| map.get("prompt"))
                .and_then(|v| v.as_str())?;
            let wav = resolve_path(raw_wav)?;
            let text = ["prompt_text", "text"]
                .into_iter()
                .find_map(|key| {
                    map.get(key)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_owned);
            Some((wav, text))
        }
        _ => None,
    }
}

/// Resolves a voice prompt `(prompt_wav, prompt_text)` from
/// `$XDG_CONFIG_HOME/mz/vocals.json` (fallback `~/.config/mz/vocals.json`) or
/// `$MZ_VOCAL_CONFIG` / `voices.json`. Returns `None` when not configured so the
/// external backend worker can apply its own lookup.
pub fn resolve_voice_prompt(voice_id: &str) -> Option<(String, Option<String>)> {
    resolve_voice_prompt_with(voice_id, |name| std::env::var_os(name))
}

/// Deterministic variant of [`resolve_voice_prompt`] reading environment variables via `var`.
pub fn resolve_voice_prompt_with(
    voice_id: &str,
    var: impl Fn(&str) -> Option<OsString>,
) -> Option<(String, Option<String>)> {
    const RESERVED_KEYS: &[&str] = &["backends", "default_backend", "default_prompt_dir", "voices"];

    let voice_id = voice_id.trim();
    if voice_id.is_empty() {
        return None;
    }
    let home = var("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let cfg_dir = xdg_mz_config_dir(&var);

    // 1. Check `vocals.json` (`"voices": { "<voice_id>": ... }`)
    if let Some(dir) = &cfg_dir {
        let vocals_path = dir.join("vocals.json");
        if let Ok(text) = std::fs::read_to_string(&vocals_path)
            && let Ok(cfg) = serde_json::from_str::<VocalsConfigFile>(&text)
            && let Some(entry) = cfg.voices.get(voice_id)
        {
            let base_dirs =
                voice_prompt_base_dirs(cfg.default_prompt_dir.as_deref(), dir, home.as_deref());
            if let Some(resolved) = parse_voice_prompt_entry(entry, &base_dirs, home.as_deref()) {
                return Some(resolved);
            }
        }
    }

    // 2. Check `$MZ_VOCAL_CONFIG` or `voices.json` (`{ "<voice_id>": ... }` or `"voices": {...}`)
    let voices_path = var(VOCAL_CONFIG_ENV)
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(expand_tilde_os(&v, home.as_deref())))
        .or_else(|| cfg_dir.as_ref().map(|d| d.join("voices.json")));
    if let Some(path) = voices_path
        && let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(obj) = val.as_object()
    {
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let default_prompt_dir = obj.get("default_prompt_dir").and_then(|v| v.as_str());
        let base_dirs = voice_prompt_base_dirs(default_prompt_dir, base_dir, home.as_deref());
        let entry = obj
            .get("voices")
            .and_then(|v| v.get(voice_id))
            .or_else(|| (!RESERVED_KEYS.contains(&voice_id)).then(|| obj.get(voice_id))?);
        if let Some(entry) = entry
            && let Some(resolved) = parse_voice_prompt_entry(entry, &base_dirs, home.as_deref())
        {
            return Some(resolved);
        }
    }

    None
}

impl VocalBackend {
    /// Reads `$MZ_VOCAL_BACKEND`; when unset or empty, falls back to
    /// `$XDG_CONFIG_HOME/mz/vocals.json` (or `~/.config/mz/vocals.json`), and
    /// finally to the built-in formant voice. Set `MZ_VOCAL_BACKEND=builtin` to
    /// force the built-in voice explicitly.
    pub fn from_env() -> Self {
        Self::resolve_from_env().backend
    }

    /// Resolves the active vocal backend together with its configuration source.
    pub fn resolve_from_env() -> VocalBackendResolution {
        Self::resolve_from_env_with(|name| std::env::var_os(name))
    }

    /// Deterministic variant of [`Self::resolve_from_env`] reading environment variables via `var`.
    pub fn resolve_from_env_with(
        var: impl Fn(&str) -> Option<OsString>,
    ) -> VocalBackendResolution {
        let home = var("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
        if let Some(env_val) = var(VOCAL_BACKEND_ENV) {
            let is_blank = env_val.to_str().is_some_and(|s| s.trim().is_empty());
            if !is_blank {
                let backend = Self::parse_with_home(&env_val, home.as_deref());
                let origin = match backend {
                    Self::Builtin => VocalBackendOrigin::EnvBuiltin,
                    Self::Command { .. } => VocalBackendOrigin::EnvCommand,
                };
                return VocalBackendResolution { backend, origin };
            }
        }

        let vocals_path = xdg_mz_config_dir(&var).map(|d| d.join("vocals.json"));
        if let Some(ref path) = vocals_path
            && let Ok(text) = std::fs::read_to_string(path)
            && let Ok(cfg) = serde_json::from_str::<VocalsConfigFile>(&text)
        {
            if let Some(default_name) = cfg
                .default_backend
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if default_name.eq_ignore_ascii_case("builtin") {
                    return VocalBackendResolution {
                        backend: Self::Builtin,
                        origin: VocalBackendOrigin::ConfigFile {
                            path: path.clone(),
                            backend_name: default_name.to_owned(),
                        },
                    };
                }
                if let Some(entry) = cfg.backends.get(default_name)
                    && let Some(backend) = backend_from_command_spec(&entry.command, home.as_deref())
                {
                    return VocalBackendResolution {
                        backend,
                        origin: VocalBackendOrigin::ConfigFile {
                            path: path.clone(),
                            backend_name: default_name.to_owned(),
                        },
                    };
                }
            }
            if let Some(entry) = cfg.backends.get("soulx")
                && let Some(backend) = backend_from_command_spec(&entry.command, home.as_deref())
            {
                return VocalBackendResolution {
                    backend,
                    origin: VocalBackendOrigin::ConfigFile {
                        path: path.clone(),
                        backend_name: "soulx".to_owned(),
                    },
                };
            }
            for (name, entry) in &cfg.backends {
                if let Some(backend) = backend_from_command_spec(&entry.command, home.as_deref()) {
                    return VocalBackendResolution {
                        backend,
                        origin: VocalBackendOrigin::ConfigFile {
                            path: path.clone(),
                            backend_name: name.clone(),
                        },
                    };
                }
            }
        }

        VocalBackendResolution {
            backend: Self::Builtin,
            origin: VocalBackendOrigin::UnconfiguredFallback {
                checked_config: vocals_path,
            },
        }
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
        let command = |program: PathBuf, args| Self::Command {
            program,
            args,
            timeout: DEFAULT_BACKEND_TIMEOUT,
        };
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
    let mut all_cached = !outputs.is_empty();
    let mut phrases = Vec::new();
    for out in outputs {
        if out.source == VocalSource::BuiltinFormant {
            any_builtin = true;
        }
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
        source: if any_builtin {
            VocalSource::BuiltinFormant
        } else {
            VocalSource::ExternalBackend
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

/// Renders `request` with the backend selected by `$MZ_VOCAL_BACKEND` or
/// `$XDG_CONFIG_HOME/mz/vocals.json`, cached under `cache_dir` (default
/// `$XDG_CACHE_HOME/mz/vocals`), returning both the rendered audio and backend
/// resolution metadata so callers can warn on built-in formant fallback.
pub fn synthesize_vocals_resolved(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<(VocalRenderOutput, VocalBackendResolution), VocalError> {
    let cache = match cache_dir {
        Some(root) => VocalCache::new(root, DEFAULT_VOCAL_CACHE_BYTES)?,
        None => VocalCache::open_default(DEFAULT_VOCAL_CACHE_BYTES)?,
    };
    let resolution = VocalBackend::resolve_from_env();
    let output = synthesize_vocals_with(request, &cache, &resolution.backend, fresh)?;
    Ok((output, resolution))
}

/// Renders `request` with the built-in formant synthesizer (for explicit
/// fallback when an external vocal backend fails during graph preparation).
pub fn synthesize_vocals_builtin(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    let cache = match cache_dir {
        Some(root) => VocalCache::new(root, DEFAULT_VOCAL_CACHE_BYTES)?,
        None => VocalCache::open_default(DEFAULT_VOCAL_CACHE_BYTES)?,
    };
    synthesize_vocals_with(request, &cache, &VocalBackend::Builtin, fresh)
}

/// Renders `request` with the backend selected by `$MZ_VOCAL_BACKEND` or
/// `$XDG_CONFIG_HOME/mz/vocals.json`, cached under `cache_dir` (default
/// `$XDG_CACHE_HOME/mz/vocals`).
pub fn synthesize_vocals(
    request: &VocalSynthRequest,
    cache_dir: Option<&Path>,
    fresh: bool,
) -> Result<VocalRenderOutput, VocalError> {
    synthesize_vocals_resolved(request, cache_dir, fresh).map(|(out, _)| out)
}

#[cfg(test)]
mod tests;
