//! Test doubles for render callers (cargo feature `testing`): an in-process
//! external plugin that delays its input by the latency it reports and can
//! change that latency and ask for a restart the way a hosted plugin does,
//! announce its real latency only once it processes, or crash the process
//! while rendering the way a broken plugin does. Played as an instrument it
//! hums the last note struck, with a phase that depends on everything played
//! before.

use muz_plugins::{
    Activation, ActivationConfig, EditorError, EditorMode, EditorRect, EditorView, HostError,
    NoteExpressionKind, ParamMapping, ParamSlot, ParentWindowHandle, PluginBlock, PluginController,
    PluginEditorSession, PluginEvent, PluginProcessor,
};
use muz_types::{DeviceCategory, DeviceInstanceSpec, DeviceSpec, ParamIdx, ParamScale, ParamSpec};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use std::time::Duration;

thread_local! {
    static NEXT_HOST_TIMEOUT: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// Limit the next isolated host's block wait on this test thread only.
pub fn limit_next_host(timeout: Duration) {
    NEXT_HOST_TIMEOUT.with(|t| t.set(Some(timeout)));
}

pub(crate) fn take_host_timeout() -> Option<Duration> {
    NEXT_HOST_TIMEOUT.with(std::cell::Cell::take)
}

/// Shared state of one registered fake plugin.
#[derive(Debug, Default)]
pub struct FakePlugin {
    latency: AtomicU32,
    priming: AtomicU32,
    activations: AtomicU32,
    restart: Arc<AtomicBool>,
    refuse_activation: AtomicBool,
    crash: Arc<AtomicBool>,
    /// The latency the plugin runs with and announces while processing,
    /// when it differs from the one it reports at activation.
    running_latency: Option<u32>,
    announced: AtomicBool,
    after_settle: Mutex<Option<fn()>>,
    editor: AtomicBool,
    close_window: AtomicBool,
    dirty: AtomicBool,
    no_state: AtomicBool,
    /// Each note tuning received, in semitones from the key.
    tunings: Mutex<Vec<f32>>,
    unheard_lanes: Mutex<Vec<u16>>,
    /// Events to count as lost in the next block of a render.
    losing: AtomicU64,
}

static REGISTRY: Mutex<BTreeMap<String, Arc<FakePlugin>>> = Mutex::new(BTreeMap::new());

impl FakePlugin {
    /// Registers a fake plugin under `bundle_id` (replacing an earlier one)
    /// reporting `latency_frames`. A device whose `plugin_bundle_id` is
    /// `bundle_id` loads it through [`fake_plugin_loader`].
    pub fn register(bundle_id: &str, latency_frames: u32) -> Arc<Self> {
        let plugin = Arc::new(Self {
            latency: AtomicU32::new(latency_frames),
            ..Self::default()
        });
        REGISTRY
            .lock()
            .unwrap()
            .insert(bundle_id.to_owned(), plugin.clone());
        plugin
    }

    /// Registers a fake plugin that reports `activation_frames` whenever it
    /// is activated but delays by `running_frames`, which it announces from
    /// the first block it processes after each activation without asking for
    /// a restart, as a plugin that settles its latency only while processing
    /// does (CLAP `latency.changed` from `process`). Reactivating it puts
    /// `activation_frames` back.
    pub fn register_settling(
        bundle_id: &str,
        activation_frames: u32,
        running_frames: u32,
    ) -> Arc<Self> {
        let plugin = Arc::new(Self {
            latency: AtomicU32::new(activation_frames),
            running_latency: Some(running_frames),
            ..Self::default()
        });
        REGISTRY
            .lock()
            .unwrap()
            .insert(bundle_id.to_owned(), plugin.clone());
        plugin
    }

    /// Set the initial delay line content for a processor with non-silent startup.
    pub fn prime_with(&self, value: f32) {
        self.priming.store(value.to_bits(), Ordering::Release);
    }

    /// Reports a new latency and asks the host for a restart, as a plugin
    /// does through `request_restart`. The running processor keeps its old
    /// delay until it is reactivated.
    pub fn change_latency(&self, frames: u32) {
        self.latency.store(frames, Ordering::Release);
        self.restart.store(true, Ordering::Release);
    }

    /// Announces the running latency again without asking for a restart, as
    /// a [`Self::register_settling`] plugin may at any time.
    pub fn announce_latency(&self) {
        self.announced.store(true, Ordering::Release);
        self.restart.store(true, Ordering::Release);
    }

    pub fn editor_visible(&self) -> bool {
        self.editor.load(Ordering::Acquire)
    }
    pub fn close_window(&self) {
        self.close_window.store(true, Ordering::Release);
    }
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }
    pub fn disable_state(&self) {
        self.no_state.store(true, Ordering::Release);
    }

    /// Loses `count` events in the next block after the one that settles the
    /// plugin, as if it had no room for them.
    pub fn lose_events(&self, count: u64) {
        self.losing.store(count, Ordering::Release);
    }

    /// Whether the events of [`Self::lose_events`] are yet to be lost.
    pub fn losing_events(&self) -> bool {
        self.losing.load(Ordering::Acquire) > 0
    }

    /// Report no input for these per-note expression lanes.
    pub fn ignore_lanes(&self, lanes: &[u16]) {
        *self.unheard_lanes.lock().unwrap() = lanes.to_vec();
    }

    /// The note tunings received so far, in semitones from the key.
    pub fn take_tunings(&self) -> Vec<f32> {
        std::mem::take(&mut self.tunings.lock().unwrap())
    }

    pub fn activations(&self) -> u32 {
        self.activations.load(Ordering::Acquire)
    }

    pub fn restart_pending(&self) -> bool {
        self.restart.load(Ordering::Acquire)
    }

    /// Makes every later activation fail, as a plugin that cannot be
    /// reactivated does.
    pub fn refuse_activation(&self) {
        self.refuse_activation.store(true, Ordering::Release);
    }

    /// Run a fault injection after the first block used to settle latency.
    pub fn after_settle(&self, inject: fn()) {
        *self.after_settle.lock().unwrap() = Some(inject);
    }

    /// Makes the plugin abort the whole process the next time it processes
    /// a block, as a plugin that crashes does.
    pub fn crash_while_rendering(&self) {
        self.crash.store(true, Ordering::Release);
    }
}

/// A [`crate::PluginLoader`] for devices naming a registered fake plugin.
pub fn fake_plugin_loader(dev: &DeviceInstanceSpec) -> Option<Box<dyn PluginController>> {
    let id = dev.plugin_bundle_id.as_deref()?;
    let plugin = REGISTRY.lock().unwrap().get(id)?.clone();
    Some(Box::new(FakeController {
        spec: DeviceSpec {
            type_id: format!("clap:{id}"),
            category: DeviceCategory::ExternalPlugin,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![ParamSpec {
                domain: Default::default(),
                index: ParamIdx(0),
                id: "1".to_owned(),
                label: "Breath".to_owned(),
                scale: ParamScale::Linear { min: 0.0, max: 1.0 },
                default_value: 0.0,
                automatable: true,
                per_voice: false,
            }],
            supports_exact_checkpoint: false,
        },
        plugin,
        attached: Arc::new(AtomicBool::new(false)),
        state: Vec::new(),
    }))
}

struct FakeController {
    state: Vec<u8>,
    spec: DeviceSpec,
    plugin: Arc<FakePlugin>,
    attached: Arc<AtomicBool>,
}

impl PluginController for FakeController {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }
    fn param_slots(&self) -> Arc<[ParamSlot]> {
        Arc::from([ParamSlot {
            native_id: 1,
            cookie: 0,
            min: 0.0,
            max: 1.0,
            mapping: ParamMapping::Plain,
            writable: true,
            per_voice: false,
        }])
    }
    fn activate(&mut self, _: ActivationConfig) -> Result<Activation, HostError> {
        if self.plugin.refuse_activation.load(Ordering::Acquire) {
            return Err(HostError::ActivateFailed);
        }
        self.plugin.activations.fetch_add(1, Ordering::AcqRel);
        self.plugin.announced.store(false, Ordering::Release);
        self.plugin.restart.store(false, Ordering::Release);
        let reported = self.plugin.latency.load(Ordering::Acquire);
        let delay = self.plugin.running_latency.unwrap_or(reported) as usize;
        self.attached = Arc::new(AtomicBool::new(true));
        Ok(Activation {
            processor: Box::new(DelayProcessor {
                delay,
                priming: f32::from_bits(self.plugin.priming.load(Ordering::Acquire)),
                lines: [delay_line(delay), delay_line(delay)],
                attached: self.attached.clone(),
                crash: self.plugin.crash.clone(),
                settled: false,
                after_settle: *self.plugin.after_settle.lock().unwrap(),
                announce: self.plugin.running_latency.map(|_| self.plugin.clone()),
                plugin: self.plugin.clone(),
                hum: None,
                volume: 1.0,
                phase: 0.0,
            }),
            latency_frames: reported,
            bend_by_expression: false,
        })
    }
    fn processor_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }
    fn deactivate(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    fn take_state_dirty(&self) -> bool {
        self.plugin.dirty.swap(false, Ordering::AcqRel)
    }
    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        if self.plugin.no_state.load(Ordering::Acquire) {
            return Err(HostError::StateUnsupported);
        }
        Ok(self.state.clone())
    }
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), HostError> {
        if self.plugin.no_state.load(Ordering::Acquire) {
            return Err(HostError::StateUnsupported);
        }
        self.state = bytes.to_owned();
        Ok(())
    }
    fn open_editor(
        &mut self,
        parent: ParentWindowHandle,
    ) -> Result<PluginEditorSession, HostError> {
        let editor = FakeWindow(self.plugin.clone());
        Ok(PluginEditorSession::open(Box::new(editor), parent)?)
    }
    fn unheard_lanes(&self) -> Vec<u16> {
        self.plugin.unheard_lanes.lock().unwrap().clone()
    }
    fn restart_signal(&self) -> Option<Arc<AtomicBool>> {
        Some(self.plugin.restart.clone())
    }
    fn take_latency_change(&mut self) -> Option<u32> {
        if !self.plugin.announced.swap(false, Ordering::AcqRel) {
            return None;
        }
        self.plugin.restart.store(false, Ordering::Release);
        self.plugin.running_latency
    }
}

/// A native floating view that never opens a display connection.
struct FakeWindow(Arc<FakePlugin>);
impl EditorView for FakeWindow {
    fn supports(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> bool {
        parent == ParentWindowHandle::Standalone && mode == EditorMode::Floating
    }
    fn create(&mut self, _: ParentWindowHandle, _: EditorMode) -> Result<(), EditorError> {
        self.0.close_window.store(false, Ordering::Release);
        Ok(())
    }
    fn size(&mut self) -> Option<EditorRect> {
        None
    }
    fn attach(&mut self, _: ParentWindowHandle, _: EditorMode) -> Result<(), EditorError> {
        panic!("a standalone editor must never borrow a display handle")
    }
    fn show(&mut self) -> Result<(), EditorError> {
        self.0.editor.store(true, Ordering::Release);
        Ok(())
    }
    fn resize(&mut self, _: EditorRect) -> Result<EditorRect, EditorError> {
        Err(EditorError::NotResizable)
    }
    fn closed(&self) -> bool {
        self.0.close_window.load(Ordering::Acquire)
    }
    fn destroy(&mut self) {
        assert!(self.0.editor.swap(false, Ordering::AcqRel));
    }
}

fn delay_line(delay: usize) -> VecDeque<f32> {
    let mut line = VecDeque::with_capacity(delay + 1);
    line.resize(delay, 0.0);
    line
}

/// Delays each input channel by `delay` frames.
struct DelayProcessor {
    delay: usize,
    priming: f32,
    settled: bool,
    after_settle: Option<fn()>,
    lines: [VecDeque<f32>; 2],
    attached: Arc<AtomicBool>,
    crash: Arc<AtomicBool>,
    /// The plugin to announce the running latency to, until the first block.
    announce: Option<Arc<FakePlugin>>,
    plugin: Arc<FakePlugin>,
    /// The note sounding and its key.
    hum: Option<(i32, i16)>,
    /// Its volume expression.
    volume: f32,
    phase: f32,
}

impl PluginProcessor for DelayProcessor {
    fn reset(&mut self) {
        for line in &mut self.lines {
            line.clear();
            line.resize(self.delay, self.priming);
        }
        self.hum = None;
        self.phase = 0.0;
    }

    fn process(&mut self, block: PluginBlock<'_, '_>) {
        if self.settled
            && let Some(inject) = self.after_settle.take()
        {
            inject();
        }
        if self.settled {
            block.dropped.fetch_add(
                self.plugin.losing.swap(0, Ordering::AcqRel),
                Ordering::Relaxed,
            );
        }
        self.settled = true;
        if self.crash.load(Ordering::Acquire) {
            std::process::abort();
        }
        if let Some(plugin) = self.announce.take() {
            plugin.announced.store(true, Ordering::Release);
            plugin.restart.store(true, Ordering::Release);
        }
        for timed in block.events {
            match timed.event {
                PluginEvent::NoteOn { note, .. } => {
                    self.hum = Some((note.note_id, note.key));
                    self.volume = 1.0;
                }
                PluginEvent::NoteExpression {
                    note,
                    kind: NoteExpressionKind::Volume,
                    value,
                } if self.hum.is_some_and(|(id, _)| id == note.note_id) => {
                    self.volume = value as f32;
                }
                PluginEvent::NoteOff { note, .. }
                    if self.hum.is_some_and(|(id, _)| id == note.note_id) =>
                {
                    self.hum = None;
                }
                PluginEvent::NoteTuning {
                    semitones_from_key, ..
                } => self.plugin.tunings.lock().unwrap().push(semitones_from_key),
                _ => {}
            }
        }
        let step = self.hum.map_or(0.0, |(_, key)| 0.0005 * f32::from(key));
        let phase = self.phase;
        let level = if self.hum.is_some() {
            0.2 * self.volume
        } else {
            0.0
        };
        self.phase = (phase + step * block.frames as f32).fract();
        let audio = block.audio;
        for (channel, line) in self.lines.iter_mut().enumerate() {
            for i in block.offset..block.offset + block.frames {
                let input = audio
                    .inputs
                    .get(channel)
                    .and_then(|c| c.get(i))
                    .copied()
                    .unwrap_or(0.0);
                let tone = (phase + step * (i - block.offset) as f32).fract() - 0.5;
                line.push_back(input + level * tone);
                let output = line.pop_front().unwrap_or(0.0);
                if let Some(slot) = audio.outputs.get_mut(channel).and_then(|c| c.get_mut(i)) {
                    *slot = output;
                }
            }
        }
    }
}

impl Drop for DelayProcessor {
    fn drop(&mut self) {
        self.attached.store(false, Ordering::Release);
    }
}
