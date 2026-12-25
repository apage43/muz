//! Format-neutral host layer: discovery, the single-owner `main_thread` host,
//! dense parameter queues, and the `AudioKernel` adapter for external plugins.
//!
//! Everything reachable from `HostedPluginKernel::process` works on storage that
//! was allocated before activation; parameters are addressed only by
//! `ParamIdx`.

use crate::config::{AliasIssue, ResolvedPlugin, resolve_plugin};
use crate::midi::{
    BendRange, KEYSWITCH_HOLD_FRAMES, KEYSWITCH_VELOCITY, KeyswitchMode, PEDALS, PITCH_BEND_CENTER,
    controller_to_midi7,
};
use crate::{
    DiscoveredPlugin, EditorError, EditorRect, ParentWindowHandle, PluginEditorSession, clap_host,
    state, vst3_host,
};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::{
    DefId, DeviceInstanceSpec, DeviceSpec, GestureEvent, GestureKind, NodeId, ParamIdx, ParamSpec,
    RenderHorizon, TransportSlice,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::UnsafeCell;
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{self, ThreadId};

/// Capacity of each direction of the parameter queue pair.
pub const PARAM_QUEUE_CAPACITY: usize = 4096;
/// Events a plugin can be handed per `process` call besides the control points
/// of per-note curves, for which [`event_capacity`] adds room.
const MAX_BLOCK_EVENTS: usize = 8192;
/// Event slots reserved for note traffic so parameter floods cannot strand notes.
const NOTE_HEADROOM: usize = 1024;
/// Control-rate interval for parameter ramps, pitch glides and expression curves.
const CONTROL_FRAMES: u32 = 64;
const MAX_VOICES: usize = 256;
/// Per-note expression lanes: `VoiceExpression` parameters below this.
const LANES: usize = 8;
const TUNING_LANE: usize = 3;
/// Every lane at rest: volume, expression and level at 1, the others at 0.
const LANES_AT_REST: [f32; LANES] = [1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0];
/// Most events the host sends a plugin in a `process` call of
/// `max_block_frames`: [`MAX_BLOCK_EVENTS`] and a point for every lane of every
/// voice at each control tick, at the block's first frame (left from the block
/// before) and at a curve's end.
pub(crate) fn event_capacity(max_block_frames: u32) -> usize {
    MAX_BLOCK_EVENTS + MAX_VOICES * LANES * (max_block_frames / CONTROL_FRAMES + 2) as usize
}

const MAX_SCAN_DEPTH: usize = 8;
/// Largest port layout a plugin may declare per direction.
pub(crate) const MAX_PORTS: usize = 256;
const MAX_PORT_CHANNELS: u32 = 128;

// ============================================================================
// Discovery
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginFormat {
    Clap,
    Vst3,
}

impl PluginFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("clap") {
            Some(Self::Clap)
        } else if ext.eq_ignore_ascii_case("vst3") {
            Some(Self::Vst3)
        } else {
            None
        }
    }
}

/// Recursively discovers `.clap` and `.vst3` plugins. Unloadable candidates are
/// skipped. Loading runs third-party code, so supervisors should call this from
/// an isolated worker process.
pub fn scan_plugin_paths(dirs: &[PathBuf]) -> Vec<DiscoveredPlugin> {
    let mut found = Vec::new();
    let mut visited = BTreeSet::new();
    for dir in dirs {
        walk(dir, 0, &mut visited, &mut found);
    }
    found.sort_by(|a, b| (&a.bundle_id, &a.path).cmp(&(&b.bundle_id, &b.path)));
    found.dedup_by(|a, b| a.bundle_id == b.bundle_id && a.path == b.path);
    found
}

fn walk(
    path: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    found: &mut Vec<DiscoveredPlugin>,
) {
    let Ok(canonical) = path.canonicalize() else {
        return;
    };
    if !visited.insert(canonical) {
        return;
    }
    match PluginFormat::from_path(path) {
        Some(PluginFormat::Vst3) => found.extend(vst3_host::scan_vst3(path)),
        Some(PluginFormat::Clap) if bundle_binary(path).is_some() => {
            found.extend(clap_host::scan_clap(path));
        }
        _ if depth < MAX_SCAN_DEPTH => {
            let Ok(entries) = std::fs::read_dir(path) else {
                return;
            };
            let mut children: Vec<_> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
            children.sort();
            for child in children {
                if child.is_dir() || PluginFormat::from_path(&child).is_some() {
                    walk(&child, depth + 1, visited, found);
                }
            }
        }
        _ => {}
    }
}

/// Resolves a plugin file or bundle directory to its loadable Linux binary.
pub fn bundle_binary(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    let stem = path.file_stem()?.to_str()?;
    let platform = path
        .join("Contents")
        .join(format!("{}-linux", std::env::consts::ARCH));
    [
        platform.join(format!("{stem}.so")),
        platform.join(format!("{stem}.clap")),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

// ============================================================================
// Errors and main-thread ownership
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
    WrongThread,
    UnsupportedFormat,
    UnknownHandle,
    LibraryLoad {
        path: PathBuf,
        detail: String,
    },
    MissingEntryPoint {
        path: PathBuf,
    },
    EntryInitFailed {
        path: PathBuf,
    },
    MissingFactory {
        path: PathBuf,
    },
    PluginNotFound {
        bundle_id: String,
    },
    CreateFailed,
    InitFailed,
    InvalidConfig,
    /// More ports, or more channels on a port, than the host buffers.
    UnsupportedPortLayout,
    ActivateFailed,
    AlreadyActive,
    NotActive,
    KernelAttached,
    UnknownParam(ParamIdx),
    ReadOnlyParam(ParamIdx),
    ParamQueueFull,
    /// A parameter value that is not finite.
    InvalidValue(ParamIdx),
    StateUnsupported,
    StateFailed,
    PendingParamEdits,
    /// A VST2 `.fxp`/`.fxb` preset, which neither format can load.
    LegacyPresetState,
    Editor(EditorError),
    EditorAlreadyOpen,
    NoEditorOpen,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongThread => f.write_str("plugin operation called from the wrong thread"),
            Self::UnsupportedFormat => f.write_str("unsupported plugin format"),
            Self::UnknownHandle => f.write_str("unknown plugin handle"),
            Self::LibraryLoad { path, detail } => {
                write!(
                    f,
                    "could not load plugin library `{}`: {detail}",
                    path.display()
                )
            }
            Self::MissingEntryPoint { path } => {
                write!(f, "plugin library `{}` has no entry point", path.display())
            }
            Self::EntryInitFailed { path } => {
                write!(
                    f,
                    "plugin library `{}` failed to initialize",
                    path.display()
                )
            }
            Self::MissingFactory { path } => {
                write!(
                    f,
                    "plugin library `{}` has no plugin factory",
                    path.display()
                )
            }
            Self::PluginNotFound { bundle_id } => {
                write!(f, "plugin `{bundle_id}` not found in bundle")
            }
            Self::CreateFailed => f.write_str("could not create plugin instance"),
            Self::InitFailed => f.write_str("could not initialize plugin instance"),
            Self::InvalidConfig => f.write_str("invalid plugin activation configuration"),
            Self::UnsupportedPortLayout => f.write_str("unsupported plugin audio port layout"),
            Self::ActivateFailed => f.write_str("could not activate plugin"),
            Self::AlreadyActive => f.write_str("plugin is already active"),
            Self::NotActive => f.write_str("plugin is not active"),
            Self::KernelAttached => f.write_str("plugin audio kernel is still attached"),
            Self::UnknownParam(idx) => write!(f, "unknown parameter index {}", idx.0),
            Self::ReadOnlyParam(idx) => write!(f, "parameter {} is read-only", idx.0),
            Self::ParamQueueFull => f.write_str("plugin parameter queue is full"),
            Self::InvalidValue(idx) => write!(f, "non-finite value for parameter {}", idx.0),
            Self::StateUnsupported => f.write_str("plugin does not support state persistence"),
            Self::StateFailed => f.write_str("could not save or load plugin state"),
            Self::PendingParamEdits => f.write_str(
                "plugin edits have not reached the processor yet. Play briefly, stop and retry",
            ),
            Self::LegacyPresetState => {
                f.write_str("legacy VST2 `.fxp`/`.fxb` presets are not supported")
            }
            Self::Editor(e) => write!(f, "plugin editor error: {e}"),
            Self::EditorAlreadyOpen => f.write_str("plugin editor is already open"),
            Self::NoEditorOpen => f.write_str("no plugin editor is open"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<EditorError> for HostError {
    fn from(error: EditorError) -> Self {
        Self::Editor(error)
    }
}

/// Failure to resolve, configure or inspect a plugin named by a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginError {
    /// A device without a plugin alias, bundle id or path.
    MissingPluginReference,
    UnknownAlias {
        reference: String,
        searched: Vec<PathBuf>,
    },
    ConfigRead {
        path: PathBuf,
        kind: std::io::ErrorKind,
    },
    ConfigParse {
        path: PathBuf,
        detail: String,
    },
    InvalidAlias {
        reference: String,
        config: PathBuf,
        issue: AliasIssue,
    },
    /// The alias or path resolved to a module file that does not exist.
    ModuleMissing {
        path: PathBuf,
    },
    /// The module loaded but lists no usable plugin.
    NoPluginInModule {
        path: PathBuf,
    },
    StateRead {
        path: PathBuf,
        kind: std::io::ErrorKind,
    },
    UnknownParam {
        key: String,
    },
    /// Several parameters share the name; address one as `p<id>`.
    AmbiguousParam {
        key: String,
    },
    ReadOnlyParam {
        key: String,
    },
    InvalidParamValue {
        key: String,
    },
    Host(HostError),
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingPluginReference => f.write_str("missing plugin alias, bundle id, or path"),
            Self::UnknownAlias {
                reference,
                searched,
            } => {
                if searched.is_empty() {
                    write!(
                        f,
                        "unknown plugin alias `{reference}` (no alias file configured)"
                    )
                } else {
                    write!(f, "unknown plugin alias `{reference}`; searched ")?;
                    for (i, path) in searched.iter().enumerate() {
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        write!(f, "`{}`", path.display())?;
                    }
                    Ok(())
                }
            }
            Self::ConfigRead { path, kind } => {
                write!(
                    f,
                    "could not read plugin alias file `{}` ({kind})",
                    path.display()
                )
            }
            Self::ConfigParse { path, detail } => {
                write!(
                    f,
                    "invalid JSON in plugin alias file `{}`: {detail}",
                    path.display()
                )
            }
            Self::InvalidAlias {
                reference,
                config,
                issue,
            } => match issue {
                AliasIssue::NotAnObject => write!(
                    f,
                    "invalid plugin alias `{reference}` in `{}`: entry must be a JSON object",
                    config.display()
                ),
                AliasIssue::MissingPath => write!(
                    f,
                    "invalid plugin alias `{reference}` in `{}`: missing `path` field",
                    config.display()
                ),
                AliasIssue::UnknownFormat => write!(
                    f,
                    "invalid plugin alias `{reference}` in `{}`: missing `format` and `path` does not end in `.clap` or `.vst3`",
                    config.display()
                ),
                AliasIssue::InvalidField(field) => write!(
                    f,
                    "invalid plugin alias `{reference}` in `{}`: invalid `{field}` field",
                    config.display()
                ),
            },
            Self::ModuleMissing { path } => {
                write!(f, "plugin module `{}` does not exist", path.display())
            }
            Self::NoPluginInModule { path } => {
                write!(f, "no usable plugin found in `{}`", path.display())
            }
            Self::StateRead { path, kind } => {
                write!(
                    f,
                    "could not read plugin state file `{}` ({kind})",
                    path.display()
                )
            }
            Self::UnknownParam { key } => write!(f, "unknown plugin parameter `{key}`"),
            Self::AmbiguousParam { key } => {
                write!(
                    f,
                    "ambiguous plugin parameter `{key}`; address one as `p<id>`"
                )
            }
            Self::ReadOnlyParam { key } => write!(f, "plugin parameter `{key}` is read-only"),
            Self::InvalidParamValue { key } => {
                write!(f, "invalid value for plugin parameter `{key}`")
            }
            Self::Host(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PluginError {}

impl PluginError {
    /// True when the plugin is simply not installed on this machine (an
    /// alias no `plugins.json` names, or a module file that does not exist),
    /// which `mz check` reports as a warning: the piece is fine where the
    /// plugin is installed.
    pub fn is_not_on_this_machine(&self) -> bool {
        matches!(self, Self::UnknownAlias { .. } | Self::ModuleMissing { .. })
    }
}

impl From<HostError> for PluginError {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

/// Copyable proof-of-owner token: `check` succeeds only on the creating thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MainThreadGuard {
    owner: ThreadId,
}

impl MainThreadGuard {
    pub fn current() -> Self {
        Self {
            owner: thread::current().id(),
        }
    }

    pub fn owner(self) -> ThreadId {
        self.owner
    }

    pub fn check(self) -> Result<(), HostError> {
        if thread::current().id() == self.owner {
            Ok(())
        } else {
            Err(HostError::WrongThread)
        }
    }
}

// ============================================================================
// Dense parameters and backend contracts
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamMapping {
    /// Device value equals the plugin value, clamped to `[min, max]`.
    Plain,
    /// Like `Plain`, rounded to an integer.
    Integer,
    /// Device value is a step index in `0..=steps`; the plugin value is normalized.
    NormalizedSteps(u32),
}

/// Load-time record behind one `ParamIdx`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamSlot {
    pub native_id: u32,
    /// Opaque per-parameter plugin pointer (CLAP `cookie`), stored as an address.
    pub cookie: usize,
    pub min: f64,
    pub max: f64,
    pub mapping: ParamMapping,
    pub writable: bool,
    pub per_voice: bool,
}

impl ParamSlot {
    pub fn to_native(&self, value: f32) -> f64 {
        let value = f64::from(value);
        match self.mapping {
            ParamMapping::Plain => value.max(self.min).min(self.max),
            ParamMapping::Integer => value.round().max(self.min).min(self.max),
            ParamMapping::NormalizedSteps(steps) => {
                value.round().clamp(0.0, f64::from(steps)) / f64::from(steps.max(1))
            }
        }
    }

    pub fn from_native(&self, native: f64) -> f32 {
        match self.mapping {
            ParamMapping::Plain | ParamMapping::Integer => native as f32,
            ParamMapping::NormalizedSteps(steps) => (native * f64::from(steps)).round() as f32,
        }
    }

    /// A plugin-native value limited to what the parameter accepts, at full
    /// precision.
    pub fn clamp_native(&self, native: f64) -> f64 {
        match self.mapping {
            ParamMapping::Plain => native.max(self.min).min(self.max),
            ParamMapping::Integer => native.round().max(self.min).min(self.max),
            // `min` and `max` describe the normalized domain.
            ParamMapping::NormalizedSteps(_) => native.max(self.min).min(self.max),
        }
    }
}

// ============================================================================
// Parameter addressing and inspection
// ============================================================================

/// The numeric plugin parameter id in a `p<u32>` key such as `p42`.
pub fn parse_clap_param_key(key: &str) -> Option<u32> {
    let digits = key.strip_prefix('p')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())?
}

/// Case, spacing and punctuation insensitive form of a parameter name.
fn normalized_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Resolves a parameter key against a loaded plugin, trying in order:
/// `p<id>` (numeric plugin id), the exact name, a bare numeric plugin id,
/// `#<index>` (dense `ParamIdx`), then the normalized name.
pub fn resolve_param_key(
    params: &[ParamSpec],
    slots: &[ParamSlot],
    key: &str,
) -> Result<ParamIdx, PluginError> {
    let by_id = |id: u32| {
        slots
            .iter()
            .position(|s| s.native_id == id)
            .map(|i| ParamIdx(i as u16))
    };
    let unique = |matches: &dyn Fn(&str) -> bool| {
        let mut found = params.iter().filter(|p| matches(&p.label));
        match (found.next(), found.next()) {
            (Some(p), None) => Ok(Some(p.index)),
            (None, _) => Ok(None),
            _ => Err(PluginError::AmbiguousParam { key: key.into() }),
        }
    };
    if let Some(index) = parse_clap_param_key(key).and_then(by_id) {
        return Ok(index);
    }
    if let Some(index) = unique(&|label| label == key)? {
        return Ok(index);
    }
    if let Some(index) = key.parse().ok().and_then(by_id) {
        return Ok(index);
    }
    if let Some(index) = key
        .strip_prefix('#')
        .and_then(|i| i.parse::<u16>().ok())
        .filter(|&i| usize::from(i) < slots.len())
    {
        return Ok(ParamIdx(index));
    }
    let wanted = normalized_name(key);
    if !wanted.is_empty()
        && let Some(index) = unique(&|label| normalized_name(label) == wanted)?
    {
        return Ok(index);
    }
    Err(PluginError::UnknownParam { key: key.into() })
}

/// One parameter as the plugin declares it. CLAP values are plain; VST3 values
/// are normalized to `0..=1`.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginParamSummary {
    pub id: u32,
    pub name: String,
    /// CLAP module path or VST3 unit path, `/`-separated.
    pub module: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub is_stepped: bool,
}

/// Lists the parameters of an alias or plugin path after loading its configured
/// state. Loading runs third-party code and makes the calling thread the
/// plugin's main thread.
pub fn inspect_plugin_params(alias_or_path: &str) -> Result<Vec<PluginParamSummary>, PluginError> {
    let resolved = resolve_plugin(alias_or_path)?;
    let mut host = MainThreadHost::new();
    let handle = host.load_resolved(&resolved)?;
    let params = host.param_summaries(handle)?;
    host.unload(handle)?;
    Ok(params)
}

// ============================================================================
// Per-device settings
// ============================================================================

/// Render mode applied through CLAP `clap.render`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RenderMode {
    Realtime,
    Offline,
    /// Offline was asked for, but the plugin only runs in real time.
    RealtimeRequired,
}

/// Everything a project says about one plugin instance beyond which plugin it
/// is. Applied by [`MainThreadHost::configure`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginDeviceOptions {
    /// Loaded first (ignored when `state_nih_json` is set or path is empty).
    pub state_path: Option<PathBuf>,
    /// Raw UTF-8 JSON state document framed automatically as `[u64 LE len][JSON]`
    /// for `nih-plug` CLAP plugins.
    pub state_nih_json: Option<String>,
    /// `(parameter key, plugin-native value)`, sent after the state.
    pub params: Vec<(String, f64)>,
    /// Dense device values, sent after `params`.
    pub param_values: Vec<(ParamIdx, f32)>,
    /// `(plugin parameter id, plugin-native value)`, sent last.
    pub native_params: Vec<(u32, f64)>,
    /// Forces offline rendering whatever the activation asks for.
    pub offline_render: bool,
    pub bend_range: BendRange,
    pub keyswitch_mode: KeyswitchMode,
    /// When `true`, `GestureKind::NoteGlide` emits an overlapping `NoteOn` for the
    /// target pitch before `NoteOff` of the previous note (monophonic legato /
    /// sequential-syllable synths).
    pub legato_notes: bool,
}

impl PluginDeviceOptions {
    /// The alias entry's defaults.
    pub fn from_alias(resolved: &ResolvedPlugin) -> Self {
        Self {
            state_path: resolved.default_state_path.clone(),
            params: resolved.params.clone(),
            bend_range: resolved.bend_range.unwrap_or_default(),
            keyswitch_mode: resolved.keyswitch_mode.unwrap_or_default(),
            ..Self::default()
        }
    }

    /// The alias defaults overlaid with a compiled device instance.
    pub fn from_instance(instance: &DeviceInstanceSpec, resolved: &ResolvedPlugin) -> Self {
        let mut options = Self::from_alias(resolved);
        options.param_values = instance.param_values.clone();
        if let Some(extra) = &instance.extra {
            if let Some(path) = extra.plugin_state_path.as_deref().filter(|s| !s.is_empty()) {
                options.state_path = Some(path.into());
            }
            if let Some(json) = extra
                .plugin_state_nih_json
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                options.state_nih_json = Some(json.to_owned());
            }
            options
                .params
                .extend(extra.plugin_named_params.iter().cloned());
            options.native_params = extra.clap_param_values.clone();
            options.offline_render = extra.offline_render;
            if let Some((up, down)) = extra.plugin_bend_range {
                let range = BendRange { up, down };
                if range.is_valid() {
                    options.bend_range = range;
                }
            }
            if let Some(mode) = extra.plugin_keyswitch_mode.as_deref() {
                match mode {
                    "transient" => options.keyswitch_mode = KeyswitchMode::Transient,
                    "latched" => options.keyswitch_mode = KeyswitchMode::Latched,
                    _ => {}
                }
            }
            options.legato_notes = extra.plugin_legato_notes;
        }
        options
    }
}

/// The alias or path a device instance names, and its plugin id if separate.
pub fn device_reference(instance: &DeviceInstanceSpec) -> Result<ResolvedPlugin, PluginError> {
    let path = instance.asset_path.as_deref().filter(|s| !s.is_empty());
    let id = instance
        .plugin_bundle_id
        .as_deref()
        .filter(|s| !s.is_empty());
    let mut resolved = resolve_plugin(path.or(id).ok_or(PluginError::MissingPluginReference)?)?;
    // With a path, the bundle id selects the plugin inside it.
    if path.is_some() && resolved.plugin_id.is_none() {
        resolved.plugin_id = id.filter(|&id| id != resolved.reference).map(str::to_owned);
    }
    Ok(resolved)
}

/// The plugin module a compiled device names, resolved through the alias
/// files, without loading it: [`PluginError::ModuleMissing`] when the module
/// file is not there. `mz check` uses this to report a plugin that is not on
/// this machine without running third-party code.
pub fn locate_device_plugin(instance: &DeviceInstanceSpec) -> Result<ResolvedPlugin, PluginError> {
    let resolved = device_reference(instance)?;
    if !resolved.path.exists() {
        return Err(PluginError::ModuleMissing {
            path: resolved.path,
        });
    }
    Ok(resolved)
}

/// Sorted `(native id, ParamIdx)` table for allocation-free reverse lookup.
pub(crate) fn native_index(slots: &[ParamSlot]) -> Box<[(u32, u16)]> {
    let mut table: Vec<_> = slots
        .iter()
        .enumerate()
        .map(|(i, slot)| (slot.native_id, i as u16))
        .collect();
    table.sort_unstable();
    table.into_boxed_slice()
}

pub(crate) fn lookup_native(table: &[(u32, u16)], native_id: u32) -> Option<ParamIdx> {
    let at = table.binary_search_by_key(&native_id, |&(id, _)| id).ok()?;
    Some(ParamIdx(table[at].1))
}

/// Parameter change exchanged between the main and audio threads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamEvent {
    pub param: ParamIdx,
    pub value: f32,
    pub sample_offset: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoteRef {
    pub note_id: i32,
    pub key: i16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteExpressionKind {
    Volume,
    Pan,
    Vibrato,
    Expression,
    Brightness,
    Pressure,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PluginEvent {
    Param {
        param: ParamIdx,
        native_id: u32,
        cookie: usize,
        value: f64,
        note: Option<NoteRef>,
    },
    NoteOn {
        note: NoteRef,
        velocity: f32,
        tuning_semitones: f32,
    },
    NoteOff {
        note: NoteRef,
        velocity: f32,
    },
    NoteTuning {
        note: NoteRef,
        semitones_from_key: f32,
        semitones_from_onset: f32,
    },
    NoteExpression {
        note: NoteRef,
        kind: NoteExpressionKind,
        value: f64,
    },
    /// MIDI control change with seven-bit data.
    ControlChange {
        controller: u8,
        value: u8,
    },
    /// MIDI pitch wheel, `0..=16383` centred on `8192`.
    PitchBend {
        value: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimedEvent {
    /// Frames from the start of the plugin block.
    pub offset: u32,
    pub(crate) seq: u32,
    pub event: PluginEvent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BlockTransport {
    pub start_frame: u64,
    pub start_beat: f64,
    pub tempo_bpm: f64,
    pub sample_rate: u32,
    pub tsig_num: u16,
    pub tsig_denom: u16,
    pub bar_number: i32,
    pub bar_start_beats: f64,
}

/// One plugin-sized window into the engine's audio block.
pub struct PluginBlock<'a, 'b> {
    pub transport: BlockTransport,
    pub events: &'a [TimedEvent],
    pub audio: &'a mut AudioBlock<'b>,
    /// First frame of this window within `audio`.
    pub offset: usize,
    pub frames: usize,
    /// Plugin-originated parameter changes destined for the main thread.
    pub feedback: &'a mut Producer<ParamEvent>,
    /// To count events the plugin could not be given for want of room.
    pub dropped: &'a AtomicU64,
}

/// Audio-thread half of a plugin instance.
pub trait PluginProcessor: Send {
    fn reset(&mut self);
    fn process(&mut self, block: PluginBlock<'_, '_>);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivationConfig {
    pub sample_rate: u32,
    pub max_block_frames: u32,
    pub offline: bool,
}

impl Default for ActivationConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            max_block_frames: 256,
            offline: true,
        }
    }
}

impl ActivationConfig {
    pub fn validate(self) -> Result<Self, HostError> {
        if (1..=768_000).contains(&self.sample_rate)
            && (1..=65_536).contains(&self.max_block_frames)
        {
            Ok(self)
        } else {
            Err(HostError::InvalidConfig)
        }
    }
}

pub struct Activation {
    pub processor: Box<dyn PluginProcessor>,
    pub latency_frames: u32,
    /// The plugin has no pitch wheel input, so bends must be sent as per-note
    /// tuning expression.
    pub bend_by_expression: bool,
}

/// Cleared when the audio-thread half is dropped. Declare it as the last field
/// of a processor so every other resource is released first.
pub(crate) struct Attachment(Arc<AtomicBool>);

impl Attachment {
    pub(crate) fn new() -> (Self, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(true));
        (Self(flag.clone()), flag)
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Main-thread half of a plugin instance.
pub trait PluginController {
    fn spec(&self) -> &DeviceSpec;
    fn param_slots(&self) -> Arc<[ParamSlot]>;
    fn activate(&mut self, config: ActivationConfig) -> Result<Activation, HostError>;
    /// Whether a processor returned by `activate` is still alive.
    fn processor_attached(&self) -> bool;
    fn deactivate(&mut self) -> Result<(), HostError>;
    /// Returns and clears an explicit state-change notification.
    fn take_state_dirty(&self) -> bool {
        false
    }
    fn save_state(&mut self) -> Result<Vec<u8>, HostError>;
    fn load_state(&mut self, state: &[u8]) -> Result<(), HostError>;
    fn open_editor(&mut self, parent: ParentWindowHandle)
    -> Result<PluginEditorSession, HostError>;
    /// Mirrors a parameter value into main-thread plugin objects that need it.
    fn notify_param(&mut self, _slot: &ParamSlot, _native: f64) {}
    /// Runs deferred plugin callbacks and reports edits made in the plugin UI
    /// that the host must forward to the processor.
    fn idle(&mut self, _ui_edit: &mut dyn FnMut(ParamEvent)) {}
    /// Device values the plugin currently holds, where it can report them.
    fn current_values(&mut self) -> Vec<(ParamIdx, f32)> {
        Vec::new()
    }
    /// Per-note expression lanes the plugin has no input for, ascending.
    fn unheard_lanes(&self) -> Vec<u16> {
        Vec::new()
    }
    fn param_summaries(&self) -> Vec<PluginParamSummary> {
        Vec::new()
    }
    /// The render mode set at the latest activation, if the plugin takes one.
    fn render_mode(&self) -> Option<RenderMode> {
        None
    }
    /// Raised by the plugin when it needs the main thread: it must be
    /// deactivated and activated again (CLAP `request_restart` or a parameter
    /// info rescan; VST3 `restartComponent` for latency, I/O or reload), or
    /// it announced a new latency while active (CLAP `latency.changed`),
    /// which [`Self::take_latency_change`] serves. Cleared by `activate`.
    /// `None` when the plugin cannot ask.
    fn restart_signal(&self) -> Option<Arc<AtomicBool>> {
        None
    }
    /// The latency of an active plugin that announced a new one without
    /// asking to be restarted: it already runs with that latency, and
    /// reactivating it could put the old one back. Taking it lowers
    /// [`Self::restart_signal`]. `None` when there is no such announcement,
    /// or when the plugin asked for a restart as well (reactivation reads
    /// the latency then).
    fn take_latency_change(&mut self) -> Option<u32> {
        None
    }
}

// ============================================================================
// Main-thread host
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginHandle(u32);

struct HostedSlot {
    // Declaration order is drop order: the editor must die before its plugin.
    editor: Option<PluginEditorSession>,
    controller: Box<dyn PluginController>,
    slots: Arc<[ParamSlot]>,
    to_audio: Option<Producer<ParamEvent>>,
    from_audio: Option<Consumer<ParamEvent>>,
    ui_edits: Vec<ParamEvent>,
    active: bool,
    settings: Settings,
    /// Arguments of the latest activation, reused by `reactivate`.
    last_activation: Option<(ActivationConfig, NodeId, u64)>,
    /// The processor of the latest activation's kernel, while that kernel
    /// lives, so `restart_in_place` can swap it.
    kernel: Option<Weak<ProcessorCell>>,
    /// Events its kernels had no room for.
    dropped: Arc<AtomicU64>,
}

/// Resolved `PluginDeviceOptions` kept for each activation.
#[derive(Default)]
struct Settings {
    /// `(parameter, plugin-native value)` in application order.
    initial: Vec<(ParamIdx, f64)>,
    offline_render: bool,
    bend_range: BendRange,
    keyswitch_mode: KeyswitchMode,
    legato_notes: bool,
}

/// Owns every plugin instance on one thread. All lifecycle, GUI and state calls
/// verify that they run on the thread that created the host.
pub struct MainThreadHost {
    guard: MainThreadGuard,
    plugins: BTreeMap<PluginHandle, HostedSlot>,
    next: u32,
    _single_thread: PhantomData<*const ()>,
}

impl Default for MainThreadHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MainThreadHost {
    pub fn new() -> Self {
        Self {
            guard: MainThreadGuard::current(),
            plugins: BTreeMap::new(),
            next: 0,
            _single_thread: PhantomData,
        }
    }

    pub fn guard(&self) -> MainThreadGuard {
        self.guard
    }

    pub fn load(&mut self, plugin: &DiscoveredPlugin) -> Result<PluginHandle, HostError> {
        self.guard.check()?;
        let format = plugin.format().ok_or(HostError::UnsupportedFormat)?;
        self.load_module(format, Path::new(&plugin.path), &plugin.bundle_id)
    }

    fn load_module(
        &mut self,
        format: PluginFormat,
        path: &Path,
        plugin_id: &str,
    ) -> Result<PluginHandle, HostError> {
        let controller: Box<dyn PluginController> = match format {
            PluginFormat::Clap => Box::new(clap_host::ClapController::load(path, plugin_id)?),
            PluginFormat::Vst3 => Box::new(vst3_host::Vst3Controller::load(path, plugin_id)?),
        };
        self.attach(controller)
    }

    /// Loads a resolved alias or path and applies the alias defaults.
    pub fn load_resolved(
        &mut self,
        resolved: &ResolvedPlugin,
    ) -> Result<PluginHandle, PluginError> {
        self.load_configured(resolved, &PluginDeviceOptions::from_alias(resolved))
    }

    /// Loads the plugin a compiled device names (`asset_path`, else
    /// `plugin_bundle_id`; either may be an alias) with its state, parameters
    /// and render mode.
    pub fn load_device(
        &mut self,
        instance: &DeviceInstanceSpec,
    ) -> Result<PluginHandle, PluginError> {
        let resolved = locate_device_plugin(instance)?;
        let options = PluginDeviceOptions::from_instance(instance, &resolved);
        self.load_configured(&resolved, &options)
    }

    fn load_configured(
        &mut self,
        resolved: &ResolvedPlugin,
        options: &PluginDeviceOptions,
    ) -> Result<PluginHandle, PluginError> {
        self.guard.check()?;
        let path = &resolved.path;
        let plugin_id = match &resolved.plugin_id {
            Some(id) => id.clone(),
            None => match resolved.format {
                PluginFormat::Clap => clap_host::first_plugin_id(path)?,
                PluginFormat::Vst3 => vst3_host::first_class_id(path)?,
            }
            .ok_or_else(|| PluginError::NoPluginInModule { path: path.clone() })?,
        };
        let handle = self.load_module(resolved.format, path, &plugin_id)?;
        if let Err(error) = self.configure(handle, options) {
            self.unload(handle)?;
            return Err(error);
        }
        Ok(handle)
    }

    /// Loads the state file and records parameters, render mode and MIDI
    /// routing for later activations. The plugin must be inactive.
    pub fn configure(
        &mut self,
        handle: PluginHandle,
        options: &PluginDeviceOptions,
    ) -> Result<(), PluginError> {
        if self.slot(handle)?.active {
            return Err(HostError::AlreadyActive.into());
        }
        if let Some(json) = options.state_nih_json.as_deref().filter(|s| !s.is_empty()) {
            let framed = state::encode_nih_plug_state(json);
            self.load_state(handle, &framed)?;
        } else if let Some(path) = options
            .state_path
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            self.load_state_file(handle, path)?;
        }
        let slot = self.slot(handle)?;
        let params = &slot.controller.spec().params;
        let writable = |index: ParamIdx, key: &dyn Fn() -> String| match slot
            .slots
            .get(usize::from(index.0))
        {
            None => Err(PluginError::UnknownParam { key: key() }),
            Some(s) if !s.writable => Err(PluginError::ReadOnlyParam { key: key() }),
            Some(s) => Ok(*s),
        };
        let finite = |value: f64, key: &dyn Fn() -> String| {
            if value.is_finite() {
                Ok(value)
            } else {
                Err(PluginError::InvalidParamValue { key: key() })
            }
        };
        let mut initial = Vec::new();
        for (name, value) in &options.params {
            let key = || name.clone();
            let index = resolve_param_key(params, &slot.slots, name)?;
            let param = writable(index, &key)?;
            initial.push((index, param.clamp_native(finite(*value, &key)?)));
        }
        for &(index, value) in &options.param_values {
            let key = || format!("#{}", index.0);
            let param = writable(index, &key)?;
            finite(f64::from(value), &key)?;
            initial.push((index, param.to_native(value)));
        }
        for &(id, value) in &options.native_params {
            let key = || format!("p{id}");
            let index = slot
                .slots
                .iter()
                .position(|s| s.native_id == id)
                .map(|i| ParamIdx(i as u16))
                .ok_or_else(|| PluginError::UnknownParam { key: key() })?;
            let param = writable(index, &key)?;
            initial.push((index, param.clamp_native(finite(value, &key)?)));
        }
        slot.settings = Settings {
            initial,
            offline_render: options.offline_render,
            bend_range: options.bend_range,
            keyswitch_mode: options.keyswitch_mode,
            legato_notes: options.legato_notes,
        };
        Ok(())
    }

    /// Reads a state file (any encoding described in [`crate::state`]) into the
    /// plugin.
    pub fn load_state_file(
        &mut self,
        handle: PluginHandle,
        path: &Path,
    ) -> Result<(), PluginError> {
        self.guard.check()?;
        let bytes = state::read_state_file(path)?;
        let mut state = bytes.as_slice();
        if state.starts_with(muz_proto::clap_preset::MAGIC)
            && let Some(id) = self
                .slot(handle)?
                .controller
                .spec()
                .type_id
                .strip_prefix("clap:")
        {
            let (preset_id, chunk) =
                muz_proto::clap_preset::decode(state).ok_or(HostError::StateFailed)?;
            if preset_id != id {
                return Err(HostError::StateFailed.into());
            }
            state = chunk;
        }
        Ok(self.load_state(handle, state)?)
    }

    /// Resolves a parameter key (see [`resolve_param_key`]).
    pub fn resolve_param(
        &mut self,
        handle: PluginHandle,
        key: &str,
    ) -> Result<ParamIdx, PluginError> {
        let slot = self.slot(handle)?;
        resolve_param_key(&slot.controller.spec().params, &slot.slots, key)
    }

    pub fn param_summaries(
        &mut self,
        handle: PluginHandle,
    ) -> Result<Vec<PluginParamSummary>, HostError> {
        Ok(self.slot(handle)?.controller.param_summaries())
    }

    /// Per-note expression lanes the plugin has no input for, ascending.
    pub fn unheard_lanes(&mut self, handle: PluginHandle) -> Result<Vec<u16>, HostError> {
        Ok(self.slot(handle)?.controller.unheard_lanes())
    }

    pub fn render_mode(&mut self, handle: PluginHandle) -> Result<Option<RenderMode>, HostError> {
        Ok(self.slot(handle)?.controller.render_mode())
    }

    /// Adopts an already constructed controller.
    pub fn attach(
        &mut self,
        controller: Box<dyn PluginController>,
    ) -> Result<PluginHandle, HostError> {
        self.guard.check()?;
        let handle = PluginHandle(self.next);
        self.next += 1;
        let slots = controller.param_slots();
        self.plugins.insert(
            handle,
            HostedSlot {
                editor: None,
                controller,
                slots,
                to_audio: None,
                from_audio: None,
                ui_edits: Vec::new(),
                active: false,
                settings: Settings::default(),
                last_activation: None,
                kernel: None,
                dropped: Arc::default(),
            },
        );
        Ok(handle)
    }

    fn slot(&mut self, handle: PluginHandle) -> Result<&mut HostedSlot, HostError> {
        self.guard.check()?;
        self.plugins
            .get_mut(&handle)
            .ok_or(HostError::UnknownHandle)
    }

    pub fn spec(&mut self, handle: PluginHandle) -> Result<DeviceSpec, HostError> {
        Ok(self.slot(handle)?.controller.spec().clone())
    }

    /// The load-time record behind each `ParamIdx`.
    pub fn param_slots(&mut self, handle: PluginHandle) -> Result<Arc<[ParamSlot]>, HostError> {
        Ok(self.slot(handle)?.slots.clone())
    }

    /// Activates the plugin and returns its audio-thread kernel.
    pub fn activate(
        &mut self,
        handle: PluginHandle,
        config: ActivationConfig,
        node_id: NodeId,
        input_digest: u64,
    ) -> Result<HostedPluginKernel, HostError> {
        let mut config = config.validate()?;
        config.offline |= self.slot(handle)?.settings.offline_render;
        self.activate_in_mode(handle, config, node_id, input_digest)
    }

    /// Selects the processing mode from the transport that will drive this instance.
    pub fn activate_in_mode(
        &mut self,
        handle: PluginHandle,
        config: ActivationConfig,
        node_id: NodeId,
        input_digest: u64,
    ) -> Result<HostedPluginKernel, HostError> {
        let config = config.validate()?;
        let slot = self.slot(handle)?;
        if slot.active {
            return Err(HostError::AlreadyActive);
        }
        let activation = slot.controller.activate(config)?;
        slot.last_activation = Some((config, node_id, input_digest));
        let (to_audio, params_in) = RingBuffer::new(PARAM_QUEUE_CAPACITY);
        let (params_out, from_audio) = RingBuffer::new(PARAM_QUEUE_CAPACITY);
        slot.to_audio = Some(to_audio);
        slot.from_audio = Some(from_audio);
        slot.active = true;
        let current = slot.controller.current_values();
        let mut kernel = HostedPluginKernel::new(
            node_id,
            input_digest,
            config,
            slot.controller.spec(),
            slot.slots.clone(),
            activation,
            (params_in, params_out),
        );
        kernel.translator.set_current(&current);
        kernel.restart = slot.controller.restart_signal();
        kernel.translator.dropped = slot.dropped.clone();
        slot.kernel = Some(Arc::downgrade(&kernel.cell));
        kernel.set_bend_range(slot.settings.bend_range);
        kernel.set_keyswitch_mode(slot.settings.keyswitch_mode);
        kernel.set_legato_notes(slot.settings.legato_notes);
        if !slot.settings.initial.is_empty() {
            kernel.set_initial(slot.settings.initial.as_slice().into());
            for &(index, native) in &slot.settings.initial {
                if let Some(param) = slot.slots.get(usize::from(index.0)) {
                    slot.controller.notify_param(param, native);
                }
            }
        }
        Ok(kernel)
    }

    /// Reads the latency of every active plugin that announced a new one
    /// while running without asking to be restarted
    /// ([`PluginController::take_latency_change`]) and hands it to the
    /// plugin's kernel, whose `latency_frames` reports it from then on. The
    /// plugin is not reactivated. Returns one entry per announcement, also
    /// when the latency read is the one the kernel already had; the graph
    /// owner then calls `GraphExecutor::refresh_latency`. Call it before
    /// [`Self::pending_restarts`]: an announcement raises the same signal.
    pub fn take_latency_changes(&mut self) -> Result<Vec<PluginRestart>, HostError> {
        self.guard.check()?;
        let mut changes = Vec::new();
        for (&handle, slot) in &mut self.plugins {
            let Some((_, node_id, _)) = slot.last_activation.filter(|_| slot.active) else {
                continue;
            };
            let Some(to_frames) = slot.controller.take_latency_change() else {
                continue;
            };
            // Without a kernel nothing is compensated for the plugin; its
            // next activation reads the latency.
            let Some(cell) = slot.kernel.as_ref().and_then(Weak::upgrade) else {
                continue;
            };
            let from_frames = cell.latency_frames.swap(to_frames, Ordering::AcqRel);
            changes.push(PluginRestart {
                handle,
                node_id,
                from_frames,
                to_frames,
            });
        }
        Ok(changes)
    }

    /// Active plugins that asked to be restarted since their latest
    /// activation. For each, the graph owner drops the plugin's kernel, calls
    /// [`Self::reactivate`] and recompensates the graph with the new kernel's
    /// `latency_frames`. The same request is visible lock-free on the kernel
    /// as [`HostedPluginKernel::restart_requested`], which a latency
    /// announcement raises too: serve those first with
    /// [`Self::take_latency_changes`].
    pub fn pending_restarts(&mut self) -> Result<Vec<PluginHandle>, HostError> {
        self.guard.check()?;
        Ok(self
            .plugins
            .iter()
            .filter(|(_, slot)| {
                slot.active
                    && slot
                        .controller
                        .restart_signal()
                        .is_some_and(|flag| flag.load(Ordering::Acquire))
            })
            .map(|(&handle, _)| handle)
            .collect())
    }

    /// Deactivates the plugin and activates it again with the arguments of
    /// its latest activation, returning the new kernel, whose
    /// `latency_frames` is read afresh. The previous kernel must have been
    /// dropped first ([`HostError::KernelAttached`] otherwise), so the plugin
    /// is never reconfigured while it processes. Kernel settings applied after
    /// `activate` (initial parameters, meter map, input digest) must be applied
    /// again.
    pub fn reactivate(&mut self, handle: PluginHandle) -> Result<HostedPluginKernel, HostError> {
        let slot = self.slot(handle)?;
        let (config, node_id, input_digest) = slot.last_activation.ok_or(HostError::NotActive)?;
        if slot.active {
            self.deactivate(handle)?;
        }
        self.activate_in_mode(handle, config, node_id, input_digest)
    }

    /// Reactivates a plugin whose kernel is still in use (typically boxed
    /// inside a `GraphExecutor`), without replacing that kernel: its
    /// processor is dropped, the plugin is deactivated and activated again
    /// with the arguments of its latest activation, and the new processor and
    /// latency are handed to the same kernel. The kernel's `latency_frames`
    /// then reports the new value, so the graph owner's next
    /// `GraphExecutor::refresh_latency` (or the executor's own check before
    /// each block) recompensates the graph.
    ///
    /// Call between blocks. A live audio thread that finds the processor
    /// being swapped renders that block silent instead of waiting. The
    /// kernel's parameter values, initial values and note bookkeeping are
    /// kept: plugins keep their parameters across reactivation.
    ///
    /// [`HostError::NotActive`] when the plugin is not active or its kernel
    /// was dropped (use [`Self::reactivate`] then). If activation fails the
    /// plugin is left inactive and the kernel renders silence.
    pub fn restart_in_place(&mut self, handle: PluginHandle) -> Result<PluginRestart, HostError> {
        let slot = self.slot(handle)?;
        let (config, node_id, _) = slot.last_activation.ok_or(HostError::NotActive)?;
        let cell = slot
            .kernel
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|_| slot.active)
            .ok_or(HostError::NotActive)?;
        let mut guard = cell.lock();
        let from_frames = cell.latency_frames.load(Ordering::Acquire);
        // Dropping the processor detaches it, which `deactivate` requires.
        drop(guard.active().processor.take());
        slot.controller.deactivate()?;
        slot.active = false;
        let activation = slot.controller.activate(config)?;
        slot.active = true;
        let to_frames = activation.latency_frames;
        cell.latency_frames.store(to_frames, Ordering::Release);
        cell.bend_by_expression
            .store(activation.bend_by_expression, Ordering::Release);
        guard.active().processor = Some(activation.processor);
        drop(guard);
        Ok(PluginRestart {
            handle,
            node_id,
            from_frames,
            to_frames,
        })
    }

    /// [`Self::restart_in_place`] for every plugin in [`Self::pending_restarts`]
    /// whose kernel is still in use, in handle order. Plugins whose kernel
    /// was dropped are left for [`Self::reactivate`]. A graph owner polls this
    /// at block boundaries and calls `GraphExecutor::refresh_latency` when
    /// the result is not empty.
    ///
    /// One plugin failing to restart does not hold back the others: every
    /// pending plugin is tried, and the first failure is returned. The
    /// plugins that did restart report their new latency through their
    /// kernels all the same, so call `GraphExecutor::refresh_latency` after
    /// an error too. A plugin whose activation failed is inactive and is not
    /// tried again.
    ///
    /// Latencies announced without a restart request
    /// ([`Self::take_latency_changes`]) are read first and lead the result.
    pub fn restart_pending_in_place(&mut self) -> Result<Vec<PluginRestart>, HostError> {
        let mut restarted = self.take_latency_changes()?;
        let mut failure = None;
        for handle in self.pending_restarts()? {
            let attached = self.plugins.get(&handle).is_some_and(|slot| {
                slot.kernel
                    .as_ref()
                    .is_some_and(|cell| cell.strong_count() > 0)
            });
            if !attached {
                continue;
            }
            match self.restart_in_place(handle) {
                Ok(restart) => restarted.push(restart),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(restarted),
        }
    }

    pub fn deactivate(&mut self, handle: PluginHandle) -> Result<(), HostError> {
        let slot = self.slot(handle)?;
        if !slot.active {
            return Err(HostError::NotActive);
        }
        if slot.controller.processor_attached() {
            return Err(HostError::KernelAttached);
        }
        slot.controller.deactivate()?;
        slot.active = false;
        slot.to_audio = None;
        slot.from_audio = None;
        Ok(())
    }

    /// Queues a parameter change for the audio thread without blocking it.
    pub fn push_param(&mut self, handle: PluginHandle, event: ParamEvent) -> Result<(), HostError> {
        let slot = self.slot(handle)?;
        let param = *slot
            .slots
            .get(usize::from(event.param.0))
            .ok_or(HostError::UnknownParam(event.param))?;
        if !param.writable {
            return Err(HostError::ReadOnlyParam(event.param));
        }
        if !event.value.is_finite() {
            return Err(HostError::InvalidValue(event.param));
        }
        let queue = slot
            .to_audio
            .as_mut()
            .filter(|q| !q.is_abandoned())
            .ok_or(HostError::NotActive)?;
        queue.push(event).map_err(|_| HostError::ParamQueueFull)?;
        slot.controller
            .notify_param(&param, param.to_native(event.value));
        Ok(())
    }

    /// Delivers plugin-originated parameter changes (processor and UI).
    pub fn drain_output_params(
        &mut self,
        handle: PluginHandle,
        mut sink: impl FnMut(ParamEvent),
    ) -> Result<usize, HostError> {
        let slot = self.slot(handle)?;
        let mut count = 0;
        for event in slot.ui_edits.drain(..) {
            sink(event);
            count += 1;
        }
        if let Some(queue) = slot.from_audio.as_mut() {
            while let Ok(event) = queue.pop() {
                if let Some(param) = slot.slots.get(usize::from(event.param.0)) {
                    slot.controller
                        .notify_param(param, param.to_native(event.value));
                }
                sink(event);
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn save_state(&mut self, handle: PluginHandle) -> Result<Vec<u8>, HostError> {
        self.slot(handle)?.controller.save_state()
    }

    pub fn load_state(&mut self, handle: PluginHandle, state: &[u8]) -> Result<(), HostError> {
        let slot = self.slot(handle)?;
        slot.controller.load_state(state)?;
        // A state may change which parameters exist.
        if !slot.active {
            slot.slots = slot.controller.param_slots();
        }
        Ok(())
    }

    /// Capture a stopped live instance. Its state now takes precedence over
    /// authored startup parameters on every seek and reactivation.
    pub fn capture_live_state(&mut self, handle: PluginHandle) -> Result<Vec<u8>, HostError> {
        self.change_live_state(handle, |controller| controller.save_state())
    }

    /// Install the last successful capture in a stopped replacement graph.
    pub fn restore_live_state(
        &mut self,
        handle: PluginHandle,
        state: &[u8],
    ) -> Result<(), HostError> {
        self.change_live_state(handle, |controller| controller.load_state(state))
    }

    fn change_live_state<T>(
        &mut self,
        handle: PluginHandle,
        change: impl FnOnce(&mut dyn PluginController) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let slot = self.slot(handle)?;
        let cell = slot
            .kernel
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|_| slot.active)
            .ok_or(HostError::NotActive)?;
        let mut guard = cell.lock();
        // A VST3 editor may have changed only its controller while stopped.
        // A capture at this point would save the old audio component.
        if slot
            .to_audio
            .as_ref()
            .is_some_and(|q| q.slots() != PARAM_QUEUE_CAPACITY)
        {
            return Err(HostError::PendingParamEdits);
        }
        let result = change(&mut *slot.controller)?;
        slot.settings.initial.clear();
        let active = guard.active();
        active.initial = Box::default();
        active.new_values = slot.controller.current_values();
        Ok(result)
    }

    /// Open an editor without a parent in a different process. Closing
    /// stays idempotent if the user already closed the native window.
    pub fn set_floating_editor(
        &mut self,
        handle: PluginHandle,
        open: bool,
    ) -> Result<(), HostError> {
        let slot = self.slot(handle)?;
        if !open {
            slot.editor = None;
        } else if slot.editor.is_none() {
            slot.editor = Some(PluginEditorSession::floating(&mut *slot.controller)?);
        }
        Ok(())
    }

    pub fn editor_open(&mut self, handle: PluginHandle) -> Result<bool, HostError> {
        Ok(self.slot(handle)?.editor.is_some())
    }

    /// Include edits queued by a controller's idle callback. Processor
    /// output alone can include read-only meters and automation feedback.
    pub fn take_state_dirty(&mut self, handle: PluginHandle) -> Result<bool, HostError> {
        let slot = self.slot(handle)?;
        Ok(slot.controller.take_state_dirty() || !slot.ui_edits.is_empty())
    }

    pub fn open_editor(
        &mut self,
        handle: PluginHandle,
        parent: ParentWindowHandle,
    ) -> Result<EditorRect, HostError> {
        let slot = self.slot(handle)?;
        if slot.editor.is_some() {
            return Err(HostError::EditorAlreadyOpen);
        }
        let session = slot.controller.open_editor(parent)?;
        let rect = session.rect();
        slot.editor = Some(session);
        Ok(rect)
    }

    pub fn resize_editor(
        &mut self,
        handle: PluginHandle,
        rect: EditorRect,
    ) -> Result<EditorRect, HostError> {
        let editor = self.slot(handle)?.editor.as_mut();
        Ok(editor.ok_or(HostError::NoEditorOpen)?.resize(rect)?)
    }

    pub fn close_editor(&mut self, handle: PluginHandle) -> Result<(), HostError> {
        let editor = self.slot(handle)?.editor.take();
        editor.ok_or(HostError::NoEditorOpen)?.close();
        Ok(())
    }

    /// Services plugin callbacks; returns editors that need a new parent size.
    pub fn idle(&mut self) -> Result<Vec<(PluginHandle, EditorRect)>, HostError> {
        self.guard.check()?;
        let mut resized = Vec::new();
        for (&handle, slot) in &mut self.plugins {
            let HostedSlot {
                controller,
                to_audio,
                ui_edits,
                editor,
                ..
            } = slot;
            controller.idle(&mut |event| {
                if let Some(queue) = to_audio.as_mut() {
                    // A full queue only delays audio; observers still see the edit.
                    let _ = queue.push(event);
                }
                if ui_edits.len() < PARAM_QUEUE_CAPACITY {
                    ui_edits.push(event);
                }
            });
            if editor.as_mut().is_some_and(PluginEditorSession::closed) {
                *editor = None;
            } else if let Some(rect) = editor.as_mut().and_then(PluginEditorSession::pump) {
                resized.push((handle, rect));
            }
        }
        Ok(resized)
    }

    /// Destroys a plugin. Its kernel must already have been dropped.
    pub fn unload(&mut self, handle: PluginHandle) -> Result<(), HostError> {
        let slot = self.slot(handle)?;
        if slot.active && slot.controller.processor_attached() {
            return Err(HostError::KernelAttached);
        }
        slot.editor = None;
        if slot.active {
            slot.controller.deactivate()?;
            slot.active = false;
        }
        self.plugins.remove(&handle);
        Ok(())
    }
}

/// Resolves compile-time placeholder parameter indices (`UNRESOLVED_EXTERNAL_PARAM`) on
/// `AutomationSegment`s targeting loaded external plugins using the parameter key suffix of
/// `AutomationSegment::node_path` (e.g. `voice.chimera.Breath` -> `"Breath"` or `p766560352`).
/// `resolve(node, key)` looks a key up on the plugin hosting `node` (in this process or in an
/// isolated child), or is `None` when `node` hosts no plugin.
/// Returns human-readable warnings for any parameter keys that could not be resolved.
pub fn resolve_external_automations(
    automations: &mut [muz_types::AutomationSegment],
    mut resolve: impl FnMut(NodeId, &str) -> Option<Result<ParamIdx, PluginError>>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for seg in automations.iter_mut() {
        if seg.param != muz_types::UNRESOLVED_EXTERNAL_PARAM {
            continue;
        }
        let key = seg.node_path.rsplit('.').next().unwrap_or("").trim();
        match resolve(seg.target_node, key) {
            None => {}
            Some(_) if key.is_empty() => warnings.push(format!(
                "automation target `{}` is missing a parameter name",
                seg.node_path
            )),
            Some(Ok(idx)) => seg.param = idx,
            Some(Err(err)) => warnings.push(format!(
                "automation target `{}`: parameter `{key}` could not be resolved on external plugin ({err})",
                seg.node_path
            )),
        }
    }
    warnings
}

/// Computes a deterministic 64-bit fingerprint for an external plugin instance covering its
/// resolved binary bytes, alias configuration, `.state` file bytes, `state_nih_json` bytes,
/// initial parameters, bend/keyswitch/legato settings, sample rate, and render mode.
pub fn plugin_input_fingerprint(
    instance: &DeviceInstanceSpec,
    sample_rate: u32,
    offline: bool,
) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"mz-plugin-v3");
    let device = (
        &instance.spec.type_id,
        &instance.plugin_bundle_id,
        &instance.asset_path,
        &instance.extra,
        instance
            .param_values
            .iter()
            .map(|(id, v)| (*id, v.to_bits()))
            .collect::<Vec<_>>(),
        sample_rate,
        offline,
    );
    serde_json::to_writer(&mut hash, &device).expect("plugin device schema");
    if let Ok(resolved) = device_reference(instance) {
        let canonical = resolved
            .path
            .canonicalize()
            .unwrap_or_else(|_| resolved.path.clone());
        let binary = bundle_binary(&canonical).and_then(|path| {
            let mut file = std::fs::File::open(path).ok()?;
            let mut bytes = Sha256::new();
            std::io::copy(&mut file, &mut bytes).ok()?;
            Some(<[u8; 32]>::from(bytes.finalize()))
        });
        let format = match resolved.format {
            PluginFormat::Clap => "clap",
            PluginFormat::Vst3 => "vst3",
        };
        let options = PluginDeviceOptions::from_instance(instance, &resolved);
        let state = if let Some(json) = &options.state_nih_json {
            Some(("nih", <[u8; 32]>::from(Sha256::digest(json.as_bytes()))))
        } else {
            options
                .state_path
                .as_deref()
                .filter(|p| !p.as_os_str().is_empty())
                .and_then(|path| state::read_state_file(path).ok())
                .map(|bytes| ("file", <[u8; 32]>::from(Sha256::digest(bytes))))
        };
        let config = (
            canonical.as_os_str().as_encoded_bytes(),
            binary,
            format,
            &resolved.plugin_id,
            state,
            options.offline_render,
            options.legato_notes,
            options.bend_range.up.to_bits(),
            options.bend_range.down.to_bits(),
            match options.keyswitch_mode {
                KeyswitchMode::Transient => "transient",
                KeyswitchMode::Latched => "latched",
            },
            options
                .params
                .iter()
                .map(|(name, v)| (name, v.to_bits()))
                .collect::<Vec<_>>(),
            options
                .native_params
                .iter()
                .map(|(id, v)| (*id, v.to_bits()))
                .collect::<Vec<_>>(),
        );
        serde_json::to_writer(&mut hash, &config).expect("plugin configuration schema");
    }
    u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap())
}

// ============================================================================
// Real-time kernel adapter
// ============================================================================

/// A value on its way to `target` in a straight line. Positions are read off the
/// whole line, so they do not depend on how blocks divide it.
#[derive(Clone, Copy, Default)]
struct Line {
    from: f64,
    target: f64,
    frames: u32,
    left: u32,
}

impl Line {
    fn new(from: f64, target: f64, frames: u32) -> Self {
        Self {
            from,
            target,
            frames,
            left: frames,
        }
    }

    /// Moves on by `step` frames, at most `left`, to the value there.
    fn advance(&mut self, step: u32) -> f64 {
        self.left -= step;
        if self.left == 0 {
            return self.target;
        }
        let done = f64::from(self.frames - self.left) / f64::from(self.frames);
        self.from + (self.target - self.from) * done
    }
}

#[derive(Clone, Copy, Default)]
struct Voice {
    active: bool,
    /// In [`Translator::moving`].
    listed: bool,
    tone: DefId,
    note: NoteRef,
    onset_pitch: f64,
    /// Expression bend already included in the note-on tuning.
    onset_bend: f32,
    pitch: f64,
    glide: Line,
    /// Where each expression lane stands. The tuning lane adds to the pitch.
    lanes: [f32; LANES],
    curves: [Line; LANES],
    /// Bit `i` is set when lane `i` has a control point to send. The tuning
    /// lane's stands for the glide too.
    due: u8,
    /// Frames from the last [`Voice::settle`] to the nearest end of the glide or
    /// a curve; 0 when nothing moves.
    next_end: u32,
    /// Frames gone by since the last [`Voice::settle`].
    behind: u32,
}

impl Voice {
    fn new(tone: DefId, note: NoteRef, pitch: f64, bend: f32) -> Self {
        Self {
            active: true,
            tone,
            note,
            onset_pitch: pitch,
            onset_bend: bend,
            pitch,
            lanes: LANES_AT_REST,
            ..Self::default()
        }
    }

    /// Frames to the nearest end of the glide or a curve.
    fn left(&self) -> Option<u32> {
        (self.next_end > 0).then(|| self.next_end - self.behind)
    }

    /// Lets `step` frames pass, at most [`Self::left`]. Between control points
    /// they are only counted.
    fn advance(&mut self, step: u32, tick: bool) {
        self.behind += step;
        if tick || self.behind == self.next_end {
            self.settle(tick);
        }
    }

    /// Brings the pitch and the lanes to the present.
    fn settle(&mut self, tick: bool) {
        let step = std::mem::take(&mut self.behind);
        if step == 0 {
            return;
        }
        if self.glide.left > 0 {
            self.pitch = self.glide.advance(step);
            self.due |= u8::from(tick || self.glide.left == 0) << TUNING_LANE;
        }
        for (lane, curve) in self.curves.iter_mut().enumerate() {
            if curve.left > 0 {
                self.lanes[lane] = curve.advance(step) as f32;
                self.due |= u8::from(tick || curve.left == 0) << lane;
            }
        }
        self.find_next_end();
    }

    /// To be called when the glide or a curve of a settled voice is set.
    fn find_next_end(&mut self) {
        self.next_end = self
            .curves
            .iter()
            .chain([&self.glide])
            .map(|line| line.left)
            .filter(|&left| left > 0)
            .min()
            .unwrap_or(0);
    }

    /// Expression belongs to one note: its curves end with it.
    fn stop_curves(&mut self) {
        self.curves = [Line::default(); LANES];
        self.due = 0;
    }

    /// Puts every lane of a settled voice at rest for a new note. Bit `i` of the
    /// result is set when the plugin may stand elsewhere on lane `i`: a curve
    /// that is passing the resting value was last heard of away from it.
    fn rest_lanes(&mut self) -> u8 {
        let away = (0..LANES)
            .filter(|&i| self.curves[i].left > 0 || self.lanes[i] != LANES_AT_REST[i])
            .fold(0, |bits, i| bits | 1 << i);
        self.lanes = LANES_AT_REST;
        self.stop_curves();
        away
    }
}

/// Pressed keyswitches and wheel/pedal positions the plugin currently holds.
#[derive(Clone, Copy, Default)]
struct Performance {
    bend_range: BendRange,
    keyswitch_mode: KeyswitchMode,
    bend_by_expression: bool,
    legato_notes: bool,
    /// Semitones added to every note when bending by expression.
    bend: f32,
    /// The pitch wheel is away from centre.
    wheel_bent: bool,
    /// Bit `i` is set while `PEDALS[i]` is not at zero.
    pedals_down: u8,
    latched: Option<NoteRef>,
    /// Controls to return to rest at the start of the next block.
    release_wheel: bool,
    release_pedals: u8,
}

#[derive(Clone, Copy, Default)]
struct ParamRamp {
    listed: bool,
    /// A control point is to be sent.
    due: bool,
    line: Line,
}

/// Preallocated gesture-to-plugin-event translation state.
struct Translator {
    slots: Arc<[ParamSlot]>,
    defaults: Box<[f32]>,
    values: Box<[f32]>,
    ramps: Box<[ParamRamp]>,
    ramping: Vec<u16>,
    voices: Box<[Voice]>,
    /// Voices with a glide or an expression curve under way.
    moving: Vec<u16>,
    performance: Performance,
    /// Transient keyswitches and the frames until each is released.
    pressed: Vec<(NoteRef, u32)>,
    events: Vec<TimedEvent>,
    capacity: usize,
    countdown: u32,
    next_note_id: i32,
    dropped: Arc<AtomicU64>,
}

impl Translator {
    fn new(slots: Arc<[ParamSlot]>, spec: &DeviceSpec, max_block_frames: u32) -> Self {
        let capacity = event_capacity(max_block_frames);
        let count = slots.len();
        let mut defaults = vec![0.0; count].into_boxed_slice();
        for param in &spec.params {
            if let Some(value) = defaults.get_mut(usize::from(param.index.0)) {
                *value = param.default_value;
            }
        }
        Self {
            slots,
            values: defaults.clone(),
            defaults,
            ramps: vec![ParamRamp::default(); count].into_boxed_slice(),
            ramping: Vec::with_capacity(count),
            voices: vec![Voice::default(); MAX_VOICES].into_boxed_slice(),
            moving: Vec::with_capacity(MAX_VOICES),
            performance: Performance::default(),
            pressed: Vec::with_capacity(128),
            events: Vec::with_capacity(capacity),
            capacity,
            countdown: CONTROL_FRAMES,
            next_note_id: 0,
            dropped: Arc::default(),
        }
    }

    fn reset(&mut self) {
        self.values.copy_from_slice(&self.defaults);
        self.ramps.fill(ParamRamp::default());
        self.ramping.clear();
        self.voices.fill(Voice::default());
        self.moving.clear();
        self.pressed.clear();
        let performance = &mut self.performance;
        performance.bend = 0.0;
        performance.latched = None;
        performance.release_wheel |= std::mem::take(&mut performance.wheel_bent);
        performance.release_pedals |= std::mem::take(&mut performance.pedals_down);
        self.events.clear();
        self.countdown = CONTROL_FRAMES;
        self.next_note_id = 0;
    }

    /// Takes the plugin's present values as the starting point for ramps.
    fn set_current(&mut self, values: &[(ParamIdx, f32)]) {
        for &(param, value) in values {
            if let Some(slot) = self.defaults.get_mut(usize::from(param.0))
                && value.is_finite()
            {
                *slot = value;
            }
        }
        self.values.copy_from_slice(&self.defaults);
        for &i in &self.ramping {
            let i = usize::from(i);
            let line = &mut self.ramps[i].line;
            *line = Line::new(self.values[i].into(), line.target, line.left);
        }
    }

    /// Returns a wheel or pedal left over from before a reset to rest.
    fn release_controls(&mut self) {
        if std::mem::take(&mut self.performance.release_wheel) {
            self.push(
                0,
                PluginEvent::PitchBend {
                    value: PITCH_BEND_CENTER,
                },
            );
        }
        let pedals = std::mem::take(&mut self.performance.release_pedals);
        for (i, &controller) in PEDALS.iter().enumerate() {
            if pedals & (1 << i) != 0 {
                self.push(
                    0,
                    PluginEvent::ControlChange {
                        controller,
                        value: 0,
                    },
                );
            }
        }
    }

    fn next_id(&mut self) -> i32 {
        let id = self.next_note_id;
        self.next_note_id = id.checked_add(1).unwrap_or(0);
        id
    }

    fn release_note(&mut self, offset: u32, note: NoteRef) {
        self.push(
            offset,
            PluginEvent::NoteOff {
                note,
                velocity: 0.0,
            },
        );
    }

    /// Releases transient keyswitches that fall due in `from..to`.
    fn release_keyswitches(&mut self, from: u32, to: u32) {
        let mut i = 0;
        while i < self.pressed.len() {
            let (note, left) = self.pressed[i];
            if left < to - from {
                self.pressed.swap_remove(i);
                self.release_note(from + left, note);
            } else {
                self.pressed[i].1 = left - (to - from);
                i += 1;
            }
        }
    }

    fn keyswitch(&mut self, offset: u32, key: u8) {
        if key > 127 {
            return;
        }
        let key = i16::from(key);
        match self.performance.keyswitch_mode {
            KeyswitchMode::Latched => {
                if self.performance.latched.is_some_and(|n| n.key == key) {
                    return;
                }
                if let Some(previous) = self.performance.latched.take() {
                    self.release_note(offset, previous);
                }
            }
            KeyswitchMode::Transient => {
                if let Some(i) = self.pressed.iter().position(|(n, _)| n.key == key) {
                    let (note, _) = self.pressed.swap_remove(i);
                    self.release_note(offset, note);
                }
            }
        }
        let note = NoteRef {
            note_id: self.next_id(),
            key,
        };
        self.push(
            offset,
            PluginEvent::NoteOn {
                note,
                velocity: KEYSWITCH_VELOCITY,
                tuning_semitones: 0.0,
            },
        );
        match self.performance.keyswitch_mode {
            KeyswitchMode::Latched => self.performance.latched = Some(note),
            KeyswitchMode::Transient => self.pressed.push((note, KEYSWITCH_HOLD_FRAMES)),
        }
    }

    fn control_change(&mut self, offset: u32, controller: u8, value: f32) {
        let Some(value) = controller_to_midi7(value).filter(|_| controller < 128) else {
            return;
        };
        if let Some(i) = PEDALS.iter().position(|&c| c == controller) {
            let down = &mut self.performance.pedals_down;
            *down = (*down & !(1 << i)) | (u8::from(value > 0) << i);
        }
        self.push(offset, PluginEvent::ControlChange { controller, value });
    }

    fn pitch_bend(&mut self, offset: u32, semitones: f32) {
        if !semitones.is_finite() {
            return;
        }
        let range = self.performance.bend_range;
        if self.performance.bend_by_expression {
            self.performance.bend = range.clamp(semitones);
            for i in 0..self.voices.len() {
                self.voices[i].settle(false);
                let voice = self.voices[i];
                if voice.active {
                    self.emit_tuning(offset, voice);
                }
            }
        } else {
            let value = range.to_midi14(semitones);
            self.performance.wheel_bent = value != PITCH_BEND_CENTER;
            self.push(offset, PluginEvent::PitchBend { value });
        }
    }

    fn has_param_room(&self) -> bool {
        self.events.len() < self.capacity - NOTE_HEADROOM
    }

    fn push(&mut self, offset: u32, event: PluginEvent) {
        let room = match event {
            PluginEvent::NoteOn { .. } | PluginEvent::NoteOff { .. } => {
                self.events.len() < self.capacity
            }
            _ => self.has_param_room(),
        };
        if room {
            let seq = self.events.len() as u32;
            self.events.push(TimedEvent { offset, seq, event });
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn emit_param(&mut self, offset: u32, param: ParamIdx, value: f32, note: Option<NoteRef>) {
        let Some(&slot) = self.slots.get(usize::from(param.0)) else {
            return;
        };
        self.push(
            offset,
            PluginEvent::Param {
                param,
                native_id: slot.native_id,
                cookie: slot.cookie,
                value: slot.to_native(value),
                note,
            },
        );
    }

    fn writable(&self, param: ParamIdx, value: f32) -> bool {
        value.is_finite()
            && self
                .slots
                .get(usize::from(param.0))
                .is_some_and(|s| s.writable)
    }

    /// Sends a plugin-native value without passing it through `f32`.
    fn set_native(&mut self, offset: u32, param: ParamIdx, native: f64) {
        let i = usize::from(param.0);
        let Some(&slot) = self.slots.get(i) else {
            return;
        };
        if !slot.writable || !native.is_finite() {
            return;
        }
        let native = slot.clamp_native(native);
        self.values[i] = slot.from_native(native);
        self.ramps[i].line.left = 0;
        self.push(
            offset,
            PluginEvent::Param {
                param,
                native_id: slot.native_id,
                cookie: slot.cookie,
                value: native,
                note: None,
            },
        );
    }

    fn set_param(&mut self, offset: u32, param: ParamIdx, value: f32) {
        if !self.writable(param, value) {
            return;
        }
        let i = usize::from(param.0);
        self.values[i] = value;
        self.ramps[i].line.left = 0;
        self.emit_param(offset, param, value, None);
    }

    /// Nothing is moving between control points.
    fn at_rest(&self) -> bool {
        self.ramping.is_empty() && self.moving.is_empty()
    }

    /// The first movement after a rest starts a control interval.
    fn start_control_clock(&mut self) {
        if self.at_rest() {
            self.countdown = CONTROL_FRAMES;
        }
    }

    fn start_ramp(&mut self, offset: u32, param: ParamIdx, target: f32, frames: u32) {
        if frames == 0 {
            self.set_param(offset, param, target);
            return;
        }
        if !self.writable(param, target) {
            return;
        }
        self.start_control_clock();
        let i = usize::from(param.0);
        let ramp = &mut self.ramps[i];
        ramp.line = Line::new(self.values[i].into(), target.into(), frames);
        if !ramp.listed {
            ramp.listed = true;
            self.ramping.push(param.0);
        }
    }

    /// Lists a voice whose glide or curve has just been set.
    fn start_moving(&mut self, index: usize) {
        let voice = &mut self.voices[index];
        if !voice.listed {
            voice.listed = true;
            self.moving.push(index as u16);
        }
    }

    /// Moves ramps, glides and expression curves from `from` to `to`, sending
    /// control points. One at `end`, the end of the block, belongs to the first
    /// frame of the next, which sends it with [`Self::send_due`].
    fn advance(&mut self, from: u32, to: u32, end: u32) {
        self.release_keyswitches(from, to);
        let mut at = from;
        while at < to && !self.at_rest() {
            let mut step = self.countdown.min(to - at);
            for &i in &self.ramping {
                let left = self.ramps[usize::from(i)].line.left;
                if left > 0 {
                    step = step.min(left);
                }
            }
            for &v in &self.moving {
                if let Some(left) = self.voices[usize::from(v)].left() {
                    step = step.min(left);
                }
            }
            at += step;
            self.countdown -= step;
            let tick = self.countdown == 0;
            if tick {
                self.countdown = CONTROL_FRAMES;
            }
            for &i in &self.ramping {
                let i = usize::from(i);
                let ramp = &mut self.ramps[i];
                if ramp.line.left > 0 {
                    self.values[i] = ramp.line.advance(step) as f32;
                    ramp.due |= tick || ramp.line.left == 0;
                }
            }
            for &v in &self.moving {
                self.voices[usize::from(v)].advance(step, tick);
            }
            if at < end {
                self.send_due(at);
            }
        }
    }

    /// Sends the control points that are due and forgets what has arrived.
    fn send_due(&mut self, offset: u32) {
        let mut n = 0;
        while n < self.ramping.len() {
            let i = usize::from(self.ramping[n]);
            let ramp = &mut self.ramps[i];
            let due = std::mem::take(&mut ramp.due);
            if ramp.line.left == 0 {
                ramp.listed = false;
                self.ramping.swap_remove(n);
            } else {
                n += 1;
            }
            if due {
                self.emit_param(offset, ParamIdx(i as u16), self.values[i], None);
            }
        }
        let mut n = 0;
        while n < self.moving.len() {
            let i = usize::from(self.moving[n]);
            let voice = &mut self.voices[i];
            let due = std::mem::take(&mut voice.due);
            if voice.next_end == 0 {
                voice.listed = false;
                self.moving.swap_remove(n);
            } else {
                n += 1;
            }
            for lane in (0..LANES).filter(|lane| due & (1 << lane) != 0) {
                self.emit_lane(offset, i, lane);
            }
        }
    }

    fn emit_tuning(&mut self, offset: u32, voice: Voice) {
        let bend = self.performance.bend + voice.lanes[TUNING_LANE];
        self.push(
            offset,
            PluginEvent::NoteTuning {
                note: voice.note,
                semitones_from_key: (voice.pitch - f64::from(voice.note.key)) as f32 + bend,
                semitones_from_onset: (voice.pitch - voice.onset_pitch) as f32
                    + (bend - voice.onset_bend),
            },
        );
    }

    /// Sends where a voice's expression lane stands.
    fn emit_lane(&mut self, offset: u32, voice: usize, lane: usize) {
        let voice = self.voices[voice];
        let value = f64::from(voice.lanes[lane]);
        let (kind, value) = match lane {
            0 | 4 => (NoteExpressionKind::Volume, value.clamp(0.0, 4.0)),
            // The lane is -1 (left) to 1 (right), as the native
            // kernels read it; CLAP pan is 0 to 1 with 0.5 centred.
            1 => (
                NoteExpressionKind::Pan,
                ((value + 1.0) / 2.0).clamp(0.0, 1.0),
            ),
            2 => (NoteExpressionKind::Expression, value.clamp(0.0, 1.0)),
            TUNING_LANE => return self.emit_tuning(offset, voice),
            5 => (NoteExpressionKind::Vibrato, value.clamp(0.0, 1.0)),
            6 => (NoteExpressionKind::Brightness, value.clamp(0.0, 1.0)),
            _ => (NoteExpressionKind::Pressure, value.clamp(0.0, 1.0)),
        };
        self.push(
            offset,
            PluginEvent::NoteExpression {
                note: voice.note,
                kind,
                value,
            },
        );
    }

    /// Moves a voice's expression to `target` over `frames`.
    fn set_expression(
        &mut self,
        offset: u32,
        index: usize,
        param: ParamIdx,
        target: f32,
        frames: u32,
    ) {
        let voice = &mut self.voices[index];
        if !voice.active || !target.is_finite() {
            return;
        }
        let lane = usize::from(param.0);
        if lane >= LANES {
            let note = voice.note;
            let per_voice = self.slots.get(lane).is_some_and(|s| s.per_voice);
            if per_voice && self.writable(param, target) {
                self.emit_param(offset, param, target, Some(note));
            }
            return;
        }
        voice.settle(false);
        let value = voice.lanes[lane];
        let moves = frames > 0 && value != target;
        voice.curves[lane] = if moves {
            Line::new(value.into(), target.into(), frames)
        } else {
            Line::default()
        };
        voice.find_next_end();
        if frames == 0 {
            voice.lanes[lane] = target;
            self.emit_lane(offset, index, lane);
        } else if moves {
            self.start_control_clock();
            self.start_moving(index);
        }
    }

    /// Puts a new note on a voice, which stays listed if it was moving.
    fn start_voice(&mut self, index: usize, tone: DefId, pitch: f64) -> (NoteRef, f32) {
        let note = NoteRef {
            note_id: self.next_id(),
            key: pitch.round().clamp(0.0, 127.0) as i16,
        };
        let bend = self.performance.bend;
        let voice = &mut self.voices[index];
        *voice = Voice {
            listed: voice.listed,
            ..Voice::new(tone, note, pitch, bend)
        };
        (note, (pitch - f64::from(note.key)) as f32 + bend)
    }

    fn note_on(&mut self, offset: u32, index: usize, tone: DefId, pitch: f64, velocity: f32) {
        if !pitch.is_finite() {
            return;
        }
        let previous = self.voices[index];
        if previous.active {
            self.release_note(offset, previous.note);
        }
        let (note, tuning_semitones) = self.start_voice(index, tone, pitch);
        self.push(
            offset,
            PluginEvent::NoteOn {
                note,
                velocity: velocity.clamp(0.0, 1.0),
                tuning_semitones,
            },
        );
    }

    fn apply(&mut self, offset: u32, kind: GestureKind) {
        let index = |slot: u16| usize::from(slot) % MAX_VOICES;
        match kind {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            } => self.note_on(offset, index(voice_slot), tone_id, pitch_midi, velocity),
            GestureKind::NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi,
                glide_frames,
                velocity,
                ..
            } => {
                let i = index(voice_slot);
                if !self.voices[i].active {
                    self.note_on(offset, i, tone_id, target_pitch_midi, velocity);
                    return;
                }
                if !target_pitch_midi.is_finite() {
                    return;
                }
                if self.performance.legato_notes {
                    let previous = self.voices[i].note;
                    let (note, tuning_semitones) = self.start_voice(i, tone_id, target_pitch_midi);
                    // Emit new NoteOn BEFORE old NoteOff so monophonic legato / sequential-syllable
                    // synths observe an overlapping key transition.
                    self.push(
                        offset,
                        PluginEvent::NoteOn {
                            note,
                            velocity: velocity.clamp(0.0, 1.0),
                            tuning_semitones,
                        },
                    );
                    self.release_note(offset, previous);
                    return;
                }
                self.start_control_clock();
                let voice = &mut self.voices[i];
                voice.settle(false);
                // A new tone has expression of its own, which follows on this
                // frame. The same tone retuned keeps what it has.
                let away = if voice.tone == tone_id {
                    0
                } else {
                    voice.rest_lanes()
                };
                voice.tone = tone_id;
                voice.glide = Line::new(voice.pitch, target_pitch_midi, glide_frames);
                if glide_frames == 0 {
                    voice.pitch = target_pitch_midi;
                }
                voice.find_next_end();
                for lane in (0..LANES).filter(|&lane| lane != TUNING_LANE) {
                    if away & (1 << lane) != 0 {
                        self.emit_lane(offset, i, lane);
                    }
                }
                if glide_frames == 0 || away & (1 << TUNING_LANE) != 0 {
                    self.emit_lane(offset, i, TUNING_LANE);
                }
                if glide_frames > 0 {
                    self.start_moving(i);
                }
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                release_velocity,
            } => {
                let voice = &mut self.voices[index(voice_slot)];
                if voice.active && voice.tone == tone_id {
                    voice.active = false;
                    voice.glide.left = 0;
                    voice.behind = 0;
                    voice.stop_curves();
                    voice.find_next_end();
                    let note = voice.note;
                    self.push(
                        offset,
                        PluginEvent::NoteOff {
                            note,
                            velocity: release_velocity.clamp(0.0, 1.0),
                        },
                    );
                }
            }
            GestureKind::VoiceExpression {
                voice_slot,
                param,
                value,
            } => self.set_expression(offset, index(voice_slot), param, value, 0),
            GestureKind::VoiceExpressionRamp {
                voice_slot,
                param,
                target,
                duration_frames,
            } => self.set_expression(offset, index(voice_slot), param, target, duration_frames),
            GestureKind::ParamSet { param, value } => self.set_param(offset, param, value),
            GestureKind::ParamLinearRamp {
                param,
                target,
                duration_frames,
            } => self.start_ramp(offset, param, target, duration_frames),
            GestureKind::ControlChange { cc, value } => self.control_change(offset, cc, value),
            GestureKind::PitchBend { semitones } => self.pitch_bend(offset, semitones),
            GestureKind::Keyswitch { key } => self.keyswitch(offset, key),
            GestureKind::StringTechniqueSet { .. }
            | GestureKind::StringLaneRamp { .. }
            | GestureKind::StringBowTurn { .. } => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MeterSpan {
    start_beat: f64,
    tsig_num: u16,
    tsig_denom: u16,
    bar_beats: f64,
    start_bar: i32,
}

impl MeterSpan {
    fn resolve(meters: &[MeterSpan], beat: f64) -> (u16, u16, i32, f64) {
        let beat = beat.max(0.0);
        let span = if meters.is_empty() {
            MeterSpan {
                start_beat: 0.0,
                tsig_num: 4,
                tsig_denom: 4,
                bar_beats: 4.0,
                start_bar: 0,
            }
        } else {
            let idx = meters.partition_point(|m| m.start_beat <= beat + 1e-9);
            meters[idx.saturating_sub(1)]
        };
        let bar_beats = span.bar_beats.max(1e-6);
        let rel_bars = ((beat - span.start_beat).max(0.0) / bar_beats).floor() as i32;
        let bar_number = span.start_bar.saturating_add(rel_bars);
        let bar_start_beats = span.start_beat + f64::from(rel_bars) * bar_beats;
        (span.tsig_num, span.tsig_denom, bar_number, bar_start_beats)
    }
}

/// A plugin whose latency was read again: it was reactivated in place because
/// it asked to restart, or it announced a new latency while running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PluginRestart {
    pub handle: PluginHandle,
    /// The kernel's node in the graph.
    pub node_id: NodeId,
    pub from_frames: u32,
    pub to_frames: u32,
}

/// The processor of an active plugin, shared by its kernel (which runs it)
/// and its host slot (which may reactivate it in place). The audio side only
/// ever tries to take `busy`; the main thread waits for it.
pub(crate) struct ProcessorCell {
    busy: AtomicBool,
    active: UnsafeCell<ActiveProcessor>,
    latency_frames: AtomicU32,
    bend_by_expression: AtomicBool,
}

struct ActiveProcessor {
    processor: Option<Box<dyn PluginProcessor>>,
    /// Native setup values to replay on reset until a live capture supersedes them.
    initial: Box<[(ParamIdx, f64)]>,
    /// Ramp origins after live state I/O. Only the loader replaces this storage.
    new_values: Vec<(ParamIdx, f32)>,
}

// SAFETY: `active` is only reached through a `CellGuard`, which holds
// `busy`, so at most one thread touches it at a time; its contents are `Send`.
unsafe impl Sync for ProcessorCell {}

struct CellGuard<'a>(&'a ProcessorCell);

impl ProcessorCell {
    fn new(activation: Activation) -> Self {
        Self {
            busy: AtomicBool::new(false),
            active: UnsafeCell::new(ActiveProcessor {
                processor: Some(activation.processor),
                initial: Box::default(),
                new_values: Vec::new(),
            }),
            latency_frames: AtomicU32::new(activation.latency_frames),
            bend_by_expression: AtomicBool::new(activation.bend_by_expression),
        }
    }

    fn try_lock(&self) -> Option<CellGuard<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| CellGuard(self))
    }

    /// Main thread only: the audio side holds the cell for one block at most.
    fn lock(&self) -> CellGuard<'_> {
        loop {
            if let Some(guard) = self.try_lock() {
                return guard;
            }
            thread::yield_now();
        }
    }
}

impl CellGuard<'_> {
    fn active(&mut self) -> &mut ActiveProcessor {
        // SAFETY: the guard holds `busy`, and the borrow is tied to the guard.
        unsafe { &mut *self.0.active.get() }
    }
}

impl Drop for CellGuard<'_> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// `AudioKernel` adapter around an opaque external plugin.
pub struct HostedPluginKernel {
    node_id: NodeId,
    input_digest: u64,
    config: ActivationConfig,
    rate_matches: bool,
    /// The processor and its latency, swappable by
    /// [`MainThreadHost::restart_in_place`].
    cell: Arc<ProcessorCell>,
    params_in: Consumer<ParamEvent>,
    /// Taken from `params_in`, for a plugin block still to come.
    edits: Vec<ParamEvent>,
    params_out: Producer<ParamEvent>,
    translator: Translator,
    apply_initial: bool,
    meters: Box<[MeterSpan]>,
    /// The controller's restart request flag.
    restart: Option<Arc<AtomicBool>>,
    /// The latency the last block reported, to notice a change.
    seen_latency: u32,
}

impl HostedPluginKernel {
    /// Expression lanes whose curves reach the plugin as ramps, sent on as a
    /// point every [`CONTROL_FRAMES`] however long the note is.
    pub const RAMP_LANES: &[u16] = &[0, 1, 2, 3, 4, 5, 6, 7];

    fn new(
        node_id: NodeId,
        input_digest: u64,
        config: ActivationConfig,
        spec: &DeviceSpec,
        slots: Arc<[ParamSlot]>,
        activation: Activation,
        (params_in, params_out): (Consumer<ParamEvent>, Producer<ParamEvent>),
    ) -> Self {
        let mut translator = Translator::new(slots, spec, config.max_block_frames);
        translator.performance.bend_by_expression = activation.bend_by_expression;
        let cell = Arc::new(ProcessorCell::new(activation));
        Self {
            node_id,
            input_digest,
            config,
            rate_matches: true,
            seen_latency: cell.latency_frames.load(Ordering::Acquire),
            cell,
            params_in,
            edits: Vec::with_capacity(PARAM_QUEUE_CAPACITY),
            params_out,
            translator,
            apply_initial: false,
            meters: Box::default(),
            restart: None,
        }
    }

    /// Sets instance parameter values, sent at the first frame after
    /// construction and after every `reset`. Call before rendering.
    pub fn set_initial_params(&mut self, values: &[(ParamIdx, f32)]) {
        let slots = &self.translator.slots;
        let native = values
            .iter()
            .filter(|(_, value)| value.is_finite())
            .filter_map(|&(param, value)| {
                let slot = slots.get(usize::from(param.0))?;
                Some((param, slot.to_native(value)))
            })
            .collect();
        self.set_initial(native);
    }

    fn set_initial(&mut self, values: Box<[(ParamIdx, f64)]>) {
        self.cell.lock().active().initial = values;
        self.apply_initial = true;
    }

    /// Pitch wheel travel used for `GestureKind::PitchBend` (default ±2
    /// semitones). An invalid range is ignored. Call before rendering.
    pub fn set_bend_range(&mut self, range: BendRange) {
        if range.is_valid() {
            self.translator.performance.bend_range = range;
        }
    }

    /// Call before rendering.
    pub fn set_keyswitch_mode(&mut self, mode: KeyswitchMode) {
        self.translator.performance.keyswitch_mode = mode;
    }

    /// When enabled, `GestureKind::NoteGlide` sends an overlapping `NoteOn` for
    /// the target pitch before `NoteOff` of the previous note. Call before rendering.
    pub fn set_legato_notes(&mut self, enabled: bool) {
        self.translator.performance.legato_notes = enabled;
    }

    /// Precomputes time-signature and bar boundaries from `FormSpine` so
    /// `BlockTransport` reports exact `tsig_num`, `tsig_denom`, `bar_number`,
    /// and `bar_start_beats` with zero audio-thread allocations. Call before rendering.
    pub fn set_meter_map(&mut self, spine: &muz_types::FormSpine) {
        let mut raw: Vec<(f64, u16, u16)> = Vec::new();
        for sec in &spine.sections {
            let s_beat = sec.span.start.to_beats().0;
            raw.push((
                s_beat,
                u16::from(sec.meter.beats),
                u16::from(sec.meter.unit),
            ));
            for &(tick, meter) in &sec.meter_changes {
                raw.push((
                    tick.to_beats().0,
                    u16::from(meter.beats),
                    u16::from(meter.unit),
                ));
            }
        }
        raw.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut spans: Vec<MeterSpan> = Vec::with_capacity(raw.len());
        let mut bar_cursor = 0_i32;
        for (start_beat, num, denom) in raw {
            let num = num.max(1);
            let denom = denom.max(1);
            let bar_beats = f64::from(num) * 4.0 / f64::from(denom);
            if let Some(prev) = spans.last_mut() {
                if (start_beat - prev.start_beat).abs() < 1e-9 {
                    prev.tsig_num = num;
                    prev.tsig_denom = denom;
                    prev.bar_beats = bar_beats;
                    continue;
                }
                let elapsed_bars = ((start_beat - prev.start_beat).max(0.0)
                    / prev.bar_beats.max(1e-6))
                .round() as i32;
                bar_cursor = prev.start_bar.saturating_add(elapsed_bars);
            }
            spans.push(MeterSpan {
                start_beat,
                tsig_num: num,
                tsig_denom: denom,
                bar_beats,
                start_bar: bar_cursor,
            });
        }
        self.meters = spans.into_boxed_slice();
    }

    /// Whether the processor was activated for offline rendering.
    pub fn is_offline(&self) -> bool {
        self.config.offline
    }

    pub fn set_input_digest(&mut self, input_digest: u64) {
        self.input_digest = input_digest;
    }

    /// Events discarded because a block exceeded the preallocated capacity.
    pub fn dropped_events(&self) -> u64 {
        self.translator.dropped.load(Ordering::Relaxed)
    }

    /// The count behind [`Self::dropped_events`], for a render owner that reads
    /// and clears it after the kernel has been boxed into a graph.
    /// Reactivation keeps the same count.
    pub fn dropped_event_count(&self) -> Arc<AtomicU64> {
        self.translator.dropped.clone()
    }

    /// False after a `reset` to a rate other than the activated one; the kernel
    /// then renders silence until the plugin is reactivated.
    pub fn sample_rate_matches(&self) -> bool {
        self.rate_matches
    }

    /// Whether the plugin asked to be restarted, or announced a new latency,
    /// since its latest activation. A lock-free load, safe on the audio
    /// thread. The graph owner then calls
    /// [`MainThreadHost::restart_pending_in_place`] (or
    /// [`MainThreadHost::take_latency_changes`], then drops this kernel and
    /// calls [`MainThreadHost::reactivate`] if the plugin is still in
    /// [`MainThreadHost::pending_restarts`]); a plugin that asked to be
    /// restarted keeps processing with its old configuration until then.
    pub fn restart_requested(&self) -> bool {
        self.restart
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// The flag behind [`Self::restart_requested`], for a graph owner that
    /// polls it after the kernel has been boxed into a graph. Reactivation
    /// keeps the same flag.
    pub fn restart_signal(&self) -> Option<Arc<AtomicBool>> {
        self.restart.clone()
    }
}

impl SnapshotBlob for HostedPluginKernel {
    fn snapshot_byte_len(&self) -> usize {
        0
    }

    fn write_snapshot(&self, _rate: u32, _dst: &mut [u8]) -> Result<usize, SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }

    fn read_snapshot(&mut self, _rate: u32, _src: &[u8]) -> Result<(), SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }
}

fn silence(audio: &mut AudioBlock<'_>) {
    for channel in audio.outputs.iter_mut() {
        let frames = audio.frames.min(channel.len());
        channel[..frames].fill(0.0);
    }
}

impl AudioKernel for HostedPluginKernel {
    fn node_id(&self) -> NodeId {
        self.node_id
    }

    fn latency_frames(&self) -> u32 {
        self.cell.latency_frames.load(Ordering::Acquire)
    }

    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::OpaqueCachedStem {
            input_digest: self.input_digest,
        }
    }

    fn reset(&mut self, sample_rate: u32) {
        self.rate_matches = sample_rate == self.config.sample_rate;
        self.translator.reset();
        self.apply_initial = true;
        // A processor being swapped in is fresh already.
        if let Some(mut guard) = self.cell.try_lock()
            && let Some(processor) = guard.active().processor.as_mut()
        {
            processor.reset();
        }
    }

    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        self.render(transport, events, audio);
        // A plugin may change its latency at any time (a restart, a
        // `latency.changed` request); the graph recompensates on the report.
        let latency = self.cell.latency_frames.load(Ordering::Acquire);
        let moved = std::mem::replace(&mut self.seen_latency, latency) != latency;
        ProcessStatus::SOUNDING.with_latency_change(moved)
    }
}

impl HostedPluginKernel {
    fn render(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) {
        if !self.rate_matches {
            silence(audio);
            return;
        }
        let Ok(frames) = u32::try_from(audio.frames) else {
            silence(audio);
            return;
        };
        if frames == 0 {
            return;
        }
        // Never waits: a block that finds the processor being swapped by
        // `restart_in_place` is silent.
        let Some(mut guard) = self.cell.try_lock() else {
            silence(audio);
            return;
        };
        let bend_by_expression = self.cell.bend_by_expression.load(Ordering::Acquire);
        let active = guard.active();
        let Some(processor) = active.processor.as_mut() else {
            silence(audio);
            return;
        };
        let last = frames - 1;
        let translator = &mut self.translator;
        translator.performance.bend_by_expression = bend_by_expression;

        let rate = f64::from(self.config.sample_rate);
        let start_beat = transport.start_beat().0;
        let beats_per_frame = if transport.frames == 0 {
            0.0
        } else {
            (transport.end_beat().0 - start_beat) / f64::from(transport.frames)
        };
        while self.edits.len() < PARAM_QUEUE_CAPACITY {
            let Ok(event) = self.params_in.pop() else {
                break;
            };
            self.edits.push(event);
        }
        let mut events = events.iter().peekable();
        let mut start = 0;
        while start < frames {
            let n = (frames - start).min(self.config.max_block_frames);
            let within = |offset: u32| offset.min(last) < start + n;
            let place = |offset: u32| offset.min(last).saturating_sub(start);
            translator.events.clear();
            if start == 0 {
                translator.release_controls();
                if !active.new_values.is_empty() {
                    translator.set_current(&active.new_values);
                    active.new_values.clear();
                }
            }
            translator.send_due(0);
            if std::mem::take(&mut self.apply_initial) {
                for &(param, value) in &active.initial {
                    translator.set_native(0, param, value);
                }
            }
            self.edits.retain(|event| {
                let now = within(event.sample_offset) && translator.has_param_room();
                if now {
                    translator.set_param(place(event.sample_offset), event.param, event.value);
                }
                !now
            });
            let mut cursor = 0;
            while let Some(event) = events.next_if(|event| within(event.sample_offset)) {
                let offset = place(event.sample_offset).max(cursor);
                translator.advance(cursor, offset, n);
                cursor = offset;
                translator.apply(offset, event.kind);
            }
            translator.advance(cursor, n, n);
            // Unstable sort never allocates; `seq` keeps same-frame order.
            translator
                .events
                .sort_unstable_by_key(|e| (e.offset, e.seq));
            let block_beat = start_beat + beats_per_frame * f64::from(start);
            let (tsig_num, tsig_denom, bar_number, bar_start_beats) =
                MeterSpan::resolve(&self.meters, block_beat);
            processor.process(PluginBlock {
                transport: BlockTransport {
                    start_frame: transport.start_frame.saturating_add(u64::from(start)),
                    start_beat: block_beat,
                    tempo_bpm: beats_per_frame * rate * 60.0,
                    sample_rate: self.config.sample_rate,
                    tsig_num,
                    tsig_denom,
                    bar_number,
                    bar_start_beats,
                },
                events: &translator.events,
                audio: &mut *audio,
                offset: start as usize,
                frames: n as usize,
                feedback: &mut self.params_out,
                dropped: &translator.dropped,
            });
            start += n;
        }
    }
}

// ============================================================================
// Preallocated planar port buffers shared by both plugin formats
// ============================================================================

/// Rejects layouts that could not be presented to the plugin in full, since a
/// plugin may index every port it declared.
pub(crate) fn check_port_layout(channels: &[u32]) -> Result<(), HostError> {
    if channels.len() <= MAX_PORTS && channels.iter().all(|&c| c <= MAX_PORT_CHANNELS) {
        Ok(())
    } else {
        Err(HostError::UnsupportedPortLayout)
    }
}

/// Planar channel storage for every port of one direction. Samples are only
/// accessed through the pointers published to the plugin.
pub(crate) struct PortBuffers {
    _storage: Vec<f32>,
    pointers: Box<[*mut f32]>,
    /// `(first pointer index, channel count)` per port.
    ports: Box<[(usize, usize)]>,
    max_frames: usize,
}

// The pointers target storage owned by the same value.
unsafe impl Send for PortBuffers {}

impl PortBuffers {
    /// `channels` must have passed `check_port_layout`.
    pub(crate) fn new(channels: &[u32], max_frames: usize) -> Self {
        let mut ports = Vec::new();
        let mut total = 0;
        for &count in channels {
            ports.push((total, count as usize));
            total += count as usize;
        }
        let mut storage = vec![0.0_f32; total * max_frames];
        let base = storage.as_mut_ptr();
        let pointers = (0..total)
            // SAFETY: `c < total`, so each offset stays inside `storage`.
            .map(|c| unsafe { base.add(c * max_frames) })
            .collect();
        Self {
            _storage: storage,
            pointers,
            ports: ports.into_boxed_slice(),
            max_frames,
        }
    }

    pub(crate) fn port_count(&self) -> usize {
        self.ports.len()
    }

    pub(crate) fn channel_count(&self, port: usize) -> usize {
        self.ports[port].1
    }

    pub(crate) fn channel_pointers(&mut self, port: usize) -> *mut *mut f32 {
        let (first, _) = self.ports[port];
        // SAFETY: `first <= pointers.len()` by construction.
        unsafe { self.pointers.as_mut_ptr().add(first) }
    }

    fn channel(&mut self, port: usize, channel: usize, frames: usize) -> &mut [f32] {
        let (first, count) = self.ports[port];
        assert!(channel < count && frames <= self.max_frames);
        // SAFETY: the pointer addresses `max_frames` samples owned by `self`.
        unsafe { std::slice::from_raw_parts_mut(self.pointers[first + channel], frames) }
    }

    pub(crate) fn is_quiet(&self, frames: usize) -> bool {
        self._storage
            .chunks_exact(self.max_frames)
            .all(|ch| ch[..frames].iter().all(|&v| v == 0.))
    }

    pub(crate) fn clear(&mut self, frames: usize) {
        for port in 0..self.ports.len() {
            for channel in 0..self.ports[port].1 {
                self.channel(port, channel, frames).fill(0.0);
            }
        }
    }

    /// Copies engine channels into `port`, duplicating the last source channel.
    pub(crate) fn fill(&mut self, port: usize, source: &[&[f32]], offset: usize, frames: usize) {
        if port >= self.ports.len() || source.is_empty() {
            return;
        }
        let count = self.ports[port].1;
        for channel in 0..count {
            let target = self.channel(port, channel, frames);
            if count == 1 && source.len() > 1 {
                for (i, sample) in target.iter_mut().enumerate() {
                    *sample = 0.5 * (source[0][offset + i] + source[1][offset + i]);
                }
            } else {
                let from = source[channel.min(source.len() - 1)];
                target.copy_from_slice(&from[offset..offset + frames]);
            }
        }
    }

    /// Copies the main output port to the engine, replacing non-finite samples.
    pub(crate) fn drain_main(&mut self, audio: &mut AudioBlock<'_>, offset: usize, frames: usize) {
        let count = self.ports.first().map_or(0, |p| p.1);
        for (channel, out) in audio.outputs.iter_mut().enumerate() {
            let out = &mut out[offset..offset + frames];
            if count == 0 {
                out.fill(0.0);
                continue;
            }
            let from = self.channel(0, channel.min(count - 1), frames);
            for (o, &s) in out.iter_mut().zip(from.iter()) {
                *o = if s.is_finite() { s } else { 0.0 };
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_clap_restart;
