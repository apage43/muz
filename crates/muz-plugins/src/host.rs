//! Format-neutral host layer: discovery, the single-owner `main_thread` host,
//! dense parameter queues, and the `AudioKernel` adapter for external plugins.
//!
//! Everything reachable from `HostedPluginKernel::process` works on storage that
//! was allocated before activation; parameters are addressed only by
//! `ParamIdx`.

use crate::{
    DiscoveredPlugin, EditorError, EditorRect, ParentWindowHandle, PluginEditorSession, clap_host,
    vst3_host,
};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::{
    DefId, DeviceSpec, GestureEvent, GestureKind, NodeId, ParamIdx, RenderHorizon, TransportSlice,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, ThreadId};

/// Capacity of each direction of the parameter queue pair.
pub const PARAM_QUEUE_CAPACITY: usize = 4096;
/// Upper bound on events handed to a plugin per `process` call.
const MAX_BLOCK_EVENTS: usize = 8192;
/// Event slots reserved for note traffic so parameter floods cannot strand notes.
const NOTE_HEADROOM: usize = 1024;
/// Control-rate interval for parameter ramps and pitch glides.
const CONTROL_FRAMES: u32 = 64;
const MAX_VOICES: usize = 256;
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
pub(crate) fn bundle_binary(path: &Path) -> Option<PathBuf> {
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
    Editor(EditorError),
    EditorAlreadyOpen,
    NoEditorOpen,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for HostError {}

impl From<EditorError> for HostError {
    fn from(error: EditorError) -> Self {
        Self::Editor(error)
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
    fn save_state(&mut self) -> Result<Vec<u8>, HostError>;
    fn load_state(&mut self, state: &[u8]) -> Result<(), HostError>;
    fn open_editor(&mut self, parent: ParentWindowHandle)
    -> Result<PluginEditorSession, HostError>;
    /// Mirrors a parameter value into main-thread plugin objects that need it.
    fn notify_param(&mut self, _slot: &ParamSlot, _native: f64) {}
    /// Runs deferred plugin callbacks and reports edits made in the plugin UI
    /// that the host must forward to the processor.
    fn idle(&mut self, _ui_edit: &mut dyn FnMut(ParamEvent)) {}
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
        let path = Path::new(&plugin.path);
        let controller: Box<dyn PluginController> =
            match plugin.format().ok_or(HostError::UnsupportedFormat)? {
                PluginFormat::Clap => {
                    Box::new(clap_host::ClapController::load(path, &plugin.bundle_id)?)
                }
                PluginFormat::Vst3 => {
                    Box::new(vst3_host::Vst3Controller::load(path, &plugin.bundle_id)?)
                }
            };
        self.attach(controller)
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

    /// Activates the plugin and returns its audio-thread kernel.
    pub fn activate(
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
        let (to_audio, params_in) = RingBuffer::new(PARAM_QUEUE_CAPACITY);
        let (params_out, from_audio) = RingBuffer::new(PARAM_QUEUE_CAPACITY);
        slot.to_audio = Some(to_audio);
        slot.from_audio = Some(from_audio);
        slot.active = true;
        Ok(HostedPluginKernel::new(
            node_id,
            input_digest,
            config,
            slot.controller.spec(),
            slot.slots.clone(),
            activation,
            (params_in, params_out),
        ))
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
        self.slot(handle)?.controller.load_state(state)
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
            if let Some(rect) = editor.as_mut().and_then(PluginEditorSession::pump) {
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

// ============================================================================
// Real-time kernel adapter
// ============================================================================

#[derive(Clone, Copy, Default)]
struct Voice {
    active: bool,
    gliding: bool,
    tone: DefId,
    note: NoteRef,
    onset_pitch: f64,
    pitch: f64,
    target: f64,
    glide_left: u32,
}

#[derive(Clone, Copy, Default)]
struct ParamRamp {
    listed: bool,
    target: f32,
    left: u32,
}

/// Preallocated gesture-to-plugin-event translation state.
struct Translator {
    slots: Arc<[ParamSlot]>,
    defaults: Box<[f32]>,
    values: Box<[f32]>,
    ramps: Box<[ParamRamp]>,
    ramping: Vec<u16>,
    voices: Box<[Voice]>,
    gliding: Vec<u16>,
    events: Vec<TimedEvent>,
    countdown: u32,
    next_note_id: i32,
    dropped: u64,
}

impl Translator {
    fn new(slots: Arc<[ParamSlot]>, spec: &DeviceSpec) -> Self {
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
            gliding: Vec::with_capacity(MAX_VOICES),
            events: Vec::with_capacity(MAX_BLOCK_EVENTS),
            countdown: CONTROL_FRAMES,
            next_note_id: 0,
            dropped: 0,
        }
    }

    fn reset(&mut self) {
        self.values.copy_from_slice(&self.defaults);
        self.ramps.fill(ParamRamp::default());
        self.ramping.clear();
        self.voices.fill(Voice::default());
        self.gliding.clear();
        self.events.clear();
        self.countdown = CONTROL_FRAMES;
        self.next_note_id = 0;
    }

    fn has_param_room(&self) -> bool {
        self.events.len() < MAX_BLOCK_EVENTS - NOTE_HEADROOM
    }

    fn push(&mut self, offset: u32, event: PluginEvent) {
        let room = match event {
            PluginEvent::NoteOn { .. } | PluginEvent::NoteOff { .. } => {
                self.events.len() < MAX_BLOCK_EVENTS
            }
            _ => self.has_param_room(),
        };
        if room {
            let seq = self.events.len() as u32;
            self.events.push(TimedEvent { offset, seq, event });
        } else {
            self.dropped += 1;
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

    fn set_param(&mut self, offset: u32, param: ParamIdx, value: f32) {
        if !self.writable(param, value) {
            return;
        }
        let i = usize::from(param.0);
        self.values[i] = value;
        self.ramps[i].left = 0;
        self.emit_param(offset, param, value, None);
    }

    fn start_ramp(&mut self, offset: u32, param: ParamIdx, target: f32, frames: u32) {
        if frames == 0 {
            self.set_param(offset, param, target);
            return;
        }
        if !self.writable(param, target) {
            return;
        }
        if self.ramping.is_empty() && self.gliding.is_empty() {
            self.countdown = CONTROL_FRAMES;
        }
        let ramp = &mut self.ramps[usize::from(param.0)];
        ramp.target = target;
        ramp.left = frames;
        if !ramp.listed {
            ramp.listed = true;
            self.ramping.push(param.0);
        }
    }

    /// Moves ramps and glides from `from` to `to`, emitting control points.
    fn advance(&mut self, from: u32, to: u32, last_offset: u32) {
        let mut at = from;
        while at < to && !(self.ramping.is_empty() && self.gliding.is_empty()) {
            let mut step = self.countdown.min(to - at);
            for &i in &self.ramping {
                let left = self.ramps[usize::from(i)].left;
                if left > 0 {
                    step = step.min(left);
                }
            }
            for &v in &self.gliding {
                let left = self.voices[usize::from(v)].glide_left;
                if left > 0 {
                    step = step.min(left);
                }
            }
            at += step;
            self.countdown -= step;
            let tick = self.countdown == 0;
            let offset = at.min(last_offset);

            let mut n = 0;
            while n < self.ramping.len() {
                let i = usize::from(self.ramping[n]);
                let ramp = &mut self.ramps[i];
                if ramp.left == 0 {
                    ramp.listed = false;
                    self.ramping.swap_remove(n);
                    continue;
                }
                self.values[i] += (ramp.target - self.values[i]) * (step as f32 / ramp.left as f32);
                ramp.left -= step;
                let done = ramp.left == 0;
                if done {
                    self.values[i] = ramp.target;
                    ramp.listed = false;
                    self.ramping.swap_remove(n);
                } else {
                    n += 1;
                }
                if tick || done {
                    self.emit_param(offset, ParamIdx(i as u16), self.values[i], None);
                }
            }

            let mut n = 0;
            while n < self.gliding.len() {
                let voice = &mut self.voices[usize::from(self.gliding[n])];
                if voice.glide_left == 0 {
                    voice.gliding = false;
                    self.gliding.swap_remove(n);
                    continue;
                }
                voice.pitch +=
                    (voice.target - voice.pitch) * f64::from(step) / f64::from(voice.glide_left);
                voice.glide_left -= step;
                let done = voice.glide_left == 0;
                if done {
                    voice.pitch = voice.target;
                    voice.gliding = false;
                }
                let snapshot = *voice;
                if done {
                    self.gliding.swap_remove(n);
                } else {
                    n += 1;
                }
                if tick || done {
                    self.emit_tuning(offset, snapshot);
                }
            }

            if tick {
                self.countdown = CONTROL_FRAMES;
            }
        }
    }

    fn emit_tuning(&mut self, offset: u32, voice: Voice) {
        self.push(
            offset,
            PluginEvent::NoteTuning {
                note: voice.note,
                semitones_from_key: (voice.pitch - f64::from(voice.note.key)) as f32,
                semitones_from_onset: (voice.pitch - voice.onset_pitch) as f32,
            },
        );
    }

    fn note_on(&mut self, offset: u32, index: usize, tone: DefId, pitch: f64, velocity: f32) {
        if !pitch.is_finite() {
            return;
        }
        let previous = self.voices[index];
        if previous.active {
            self.push(
                offset,
                PluginEvent::NoteOff {
                    note: previous.note,
                    velocity: 0.0,
                },
            );
        }
        let note = NoteRef {
            note_id: self.next_note_id,
            key: pitch.round().clamp(0.0, 127.0) as i16,
        };
        self.next_note_id = self.next_note_id.checked_add(1).unwrap_or(0);
        self.voices[index] = Voice {
            active: true,
            gliding: previous.gliding,
            tone,
            note,
            onset_pitch: pitch,
            pitch,
            target: pitch,
            glide_left: 0,
        };
        self.push(
            offset,
            PluginEvent::NoteOn {
                note,
                velocity: velocity.clamp(0.0, 1.0),
                tuning_semitones: (pitch - f64::from(note.key)) as f32,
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
                if self.ramping.is_empty() && self.gliding.is_empty() {
                    self.countdown = CONTROL_FRAMES;
                }
                let voice = &mut self.voices[i];
                voice.tone = tone_id;
                voice.target = target_pitch_midi;
                voice.glide_left = glide_frames;
                if glide_frames == 0 {
                    voice.pitch = target_pitch_midi;
                    let snapshot = *voice;
                    self.emit_tuning(offset, snapshot);
                } else if !voice.gliding {
                    voice.gliding = true;
                    self.gliding.push(i as u16);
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
                    voice.glide_left = 0;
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
            } => {
                // Index 0 is the performance layer's velocity channel, already
                // carried by the note itself.
                let voice = self.voices[index(voice_slot)];
                let per_voice = self
                    .slots
                    .get(usize::from(param.0))
                    .is_some_and(|s| s.per_voice);
                if param.0 != 0 && voice.active && per_voice && self.writable(param, value) {
                    self.emit_param(offset, param, value, Some(voice.note));
                }
            }
            GestureKind::ParamSet { param, value } => self.set_param(offset, param, value),
            GestureKind::ParamLinearRamp {
                param,
                target,
                duration_frames,
            } => self.start_ramp(offset, param, target, duration_frames),
            GestureKind::ControlChange { .. }
            | GestureKind::PitchBend { .. }
            | GestureKind::Keyswitch { .. } => {}
        }
    }
}

/// `AudioKernel` adapter around an opaque external plugin.
pub struct HostedPluginKernel {
    node_id: NodeId,
    input_digest: u64,
    latency_frames: u32,
    config: ActivationConfig,
    rate_matches: bool,
    processor: Box<dyn PluginProcessor>,
    params_in: Consumer<ParamEvent>,
    params_out: Producer<ParamEvent>,
    translator: Translator,
    initial: Box<[(ParamIdx, f32)]>,
    apply_initial: bool,
}

impl HostedPluginKernel {
    fn new(
        node_id: NodeId,
        input_digest: u64,
        config: ActivationConfig,
        spec: &DeviceSpec,
        slots: Arc<[ParamSlot]>,
        activation: Activation,
        (params_in, params_out): (Consumer<ParamEvent>, Producer<ParamEvent>),
    ) -> Self {
        let translator = Translator::new(slots, spec);
        Self {
            node_id,
            input_digest,
            latency_frames: activation.latency_frames,
            config,
            rate_matches: true,
            processor: activation.processor,
            params_in,
            params_out,
            translator,
            initial: Box::default(),
            apply_initial: false,
        }
    }

    /// Sets instance parameter values, sent at the first frame after
    /// construction and after every `reset`. Call before rendering.
    pub fn set_initial_params(&mut self, values: &[(ParamIdx, f32)]) {
        self.initial = values.into();
        self.apply_initial = true;
    }

    pub fn set_input_digest(&mut self, input_digest: u64) {
        self.input_digest = input_digest;
    }

    /// Events discarded because a block exceeded the preallocated capacity.
    pub fn dropped_events(&self) -> u64 {
        self.translator.dropped
    }

    /// False after a `reset` to a rate other than the activated one; the kernel
    /// then renders silence until the plugin is reactivated.
    pub fn sample_rate_matches(&self) -> bool {
        self.rate_matches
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
        self.latency_frames
    }

    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::OpaqueCachedStem {
            input_digest: self.input_digest,
        }
    }

    fn reset(&mut self, sample_rate: u32) {
        self.rate_matches = sample_rate == self.config.sample_rate;
        self.translator.reset();
        self.apply_initial = !self.initial.is_empty();
        self.processor.reset();
    }

    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) {
        if !self.rate_matches || audio.sample_rate != self.config.sample_rate {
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
        let last = frames - 1;
        let translator = &mut self.translator;
        translator.events.clear();
        if self.apply_initial {
            self.apply_initial = false;
            for &(param, value) in &self.initial {
                translator.set_param(0, param, value);
            }
        }
        while translator.has_param_room() {
            let Ok(event) = self.params_in.pop() else {
                break;
            };
            translator.set_param(event.sample_offset.min(last), event.param, event.value);
        }
        let mut cursor = 0;
        for event in events {
            let offset = event.sample_offset.min(last).max(cursor);
            translator.advance(cursor, offset, last);
            cursor = offset;
            translator.apply(offset, event.kind);
        }
        translator.advance(cursor, frames, last);
        // Unstable sort never allocates; `seq` keeps same-frame order.
        translator
            .events
            .sort_unstable_by_key(|e| (e.offset, e.seq));

        let rate = f64::from(self.config.sample_rate);
        let start_beat = transport.start_beat().0;
        let beats_per_frame = if transport.frames == 0 {
            0.0
        } else {
            (transport.end_beat().0 - start_beat) / f64::from(transport.frames)
        };
        let mut start = 0;
        let mut first = 0;
        while start < frames {
            let n = (frames - start).min(self.config.max_block_frames);
            let end = first + translator.events[first..].partition_point(|e| e.offset < start + n);
            for event in &mut translator.events[first..end] {
                event.offset -= start;
            }
            self.processor.process(PluginBlock {
                transport: BlockTransport {
                    start_frame: transport.start_frame.saturating_add(u64::from(start)),
                    start_beat: start_beat + beats_per_frame * f64::from(start),
                    tempo_bpm: beats_per_frame * rate * 60.0,
                    sample_rate: self.config.sample_rate,
                },
                events: &translator.events[first..end],
                audio: &mut *audio,
                offset: start as usize,
                frames: n as usize,
                feedback: &mut self.params_out,
            });
            first = end;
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
mod tests;
