//! CLAP discovery, main-thread lifecycle, state, editor and audio processing
//! over `clap-sys`.

use crate::editor::ResizeRequest;
use crate::host::{
    Activation, ActivationConfig, Attachment, HostError, HostedPluginKernel, MAX_PORTS,
    NoteExpressionKind, ParamMapping, ParamSlot, PluginBlock, PluginController, PluginEvent,
    PluginProcessor, PortBuffers, RenderMode, bundle_binary, check_port_layout, event_capacity,
    lookup_native, native_index,
};
use crate::midi::{control_change_bytes, pitch_bend_bytes};
use crate::state::{MAX_STATE_BYTES, decode_clap};
use crate::{
    DiscoveredPlugin, EditorError, EditorMode, EditorRect, EditorView, ParamEvent,
    ParentWindowHandle, PluginEditorSession, PluginParamSummary,
};
use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::*;
use clap_sys::ext::audio_ports::{
    CLAP_EXT_AUDIO_PORTS, clap_audio_port_info, clap_plugin_audio_ports,
};
use clap_sys::ext::gui::*;
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_host_latency, clap_plugin_latency};
use clap_sys::ext::log::{CLAP_EXT_LOG, clap_host_log};
use clap_sys::ext::note_ports::{
    CLAP_EXT_NOTE_PORTS, CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI, clap_note_port_info,
    clap_plugin_note_ports,
};
use clap_sys::ext::params::*;
use clap_sys::ext::render::{
    CLAP_EXT_RENDER, CLAP_RENDER_OFFLINE, CLAP_RENDER_REALTIME, clap_plugin_render,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_host_state, clap_plugin_state};
use clap_sys::ext::thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::fixedpoint::{CLAP_BEATTIME_FACTOR, CLAP_SECTIME_FACTOR};
use clap_sys::host::clap_host;
use clap_sys::id::{CLAP_INVALID_ID, clap_id};
use clap_sys::plugin::{clap_plugin, clap_plugin_descriptor};
use clap_sys::process::{
    CLAP_PROCESS_CONTINUE_IF_NOT_QUIET, CLAP_PROCESS_ERROR, CLAP_PROCESS_SLEEP, clap_process,
};
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::version::{CLAP_VERSION, clap_version_is_compatible};
use muz_types::{DeviceCategory, DeviceSpec, ParamIdx, ParamScale, ParamSpec};
use rtrb::Producer;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};

/// A detuned note-on is a note event and a tuning expression.
const RAW_EVENTS_PER_EVENT: usize = 2;

thread_local! {
    static IN_AUDIO_CALL: Cell<bool> = const { Cell::new(false) };
}

fn audio_call<R>(f: impl FnOnce() -> R) -> R {
    let previous = IN_AUDIO_CALL.replace(true);
    let result = f();
    IN_AUDIO_CALL.set(previous);
    result
}

// ============================================================================
// Module loading
// ============================================================================

/// An initialised `clap_entry`. Modules stay loaded for the life of the
/// process because unloading plugin libraries is not reliably safe.
pub(crate) struct ClapModule {
    factory: *const clap_plugin_factory,
    _library: Option<libloading::Library>,
}

// The factory is immutable after `init`; creation is serialised on main thread.
unsafe impl Send for ClapModule {}
unsafe impl Sync for ClapModule {}

static MODULES: Mutex<BTreeMap<PathBuf, &'static ClapModule>> = Mutex::new(BTreeMap::new());

impl ClapModule {
    /// # Safety
    /// `entry` must point to a `clap_plugin_entry` that stays valid for the
    /// life of the process.
    pub(crate) unsafe fn from_entry(
        entry: *const clap_plugin_entry,
        path: &Path,
        library: Option<libloading::Library>,
    ) -> Result<Self, HostError> {
        let missing = || HostError::MissingEntryPoint { path: path.into() };
        let entry = unsafe { entry.as_ref() }.ok_or_else(missing)?;
        if !clap_version_is_compatible(entry.clap_version) {
            return Err(missing());
        }
        let (Some(init), Some(get_factory)) = (entry.init, entry.get_factory) else {
            return Err(missing());
        };
        let c_path = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| missing())?;
        if !unsafe { init(c_path.as_ptr()) } {
            return Err(HostError::EntryInitFailed { path: path.into() });
        }
        let factory =
            unsafe { get_factory(CLAP_PLUGIN_FACTORY_ID.as_ptr()) }.cast::<clap_plugin_factory>();
        if factory.is_null() {
            if let Some(deinit) = entry.deinit {
                unsafe { deinit() };
            }
            return Err(HostError::MissingFactory { path: path.into() });
        }
        Ok(Self {
            factory,
            _library: library,
        })
    }

    fn load(path: &Path) -> Result<&'static Self, HostError> {
        let binary = bundle_binary(path)
            .and_then(|b| b.canonicalize().ok())
            .ok_or_else(|| HostError::MissingEntryPoint { path: path.into() })?;
        let mut modules = MODULES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&module) = modules.get(&binary) {
            return Ok(module);
        }
        let load_error = |e: libloading::Error| HostError::LibraryLoad {
            path: binary.clone(),
            detail: e.to_string(),
        };
        // SAFETY: loading a plugin runs its initialisers; that is the contract
        // of hosting it.
        let module = unsafe {
            let library = libloading::Library::new(&binary).map_err(load_error)?;
            let entry = *library
                .get::<*const clap_plugin_entry>(b"clap_entry\0")
                .map_err(|_| HostError::MissingEntryPoint {
                    path: binary.clone(),
                })?;
            Self::from_entry(entry, path, Some(library))?
        };
        let module: &'static Self = Box::leak(Box::new(module));
        modules.insert(binary, module);
        Ok(module)
    }

    pub(crate) fn descriptors(&self) -> Vec<Descriptor> {
        // SAFETY: `factory` was validated in `from_entry`.
        unsafe {
            let factory = &*self.factory;
            let (Some(count), Some(get)) =
                (factory.get_plugin_count, factory.get_plugin_descriptor)
            else {
                return Vec::new();
            };
            (0..count(self.factory).min(4096))
                .filter_map(|i| Descriptor::read(get(self.factory, i)))
                .collect()
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Descriptor {
    id: String,
    features: Vec<String>,
}

unsafe fn c_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

fn fixed_string(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

impl Descriptor {
    unsafe fn read(ptr: *const clap_plugin_descriptor) -> Option<Self> {
        let raw = unsafe { ptr.as_ref() }?;
        let id = unsafe { c_string(raw.id) };
        if id.is_empty() || !clap_version_is_compatible(raw.clap_version) {
            return None;
        }
        let mut features = Vec::new();
        let mut cursor = raw.features;
        while !cursor.is_null() && features.len() < 64 {
            let item = unsafe { *cursor };
            if item.is_null() {
                break;
            }
            features.push(unsafe { c_string(item) });
            cursor = unsafe { cursor.add(1) };
        }
        Some(Self { id, features })
    }

    fn is_instrument(&self) -> bool {
        self.features.iter().any(|f| f == "instrument")
    }
}

// ============================================================================
// Host callbacks
// ============================================================================

struct HostShared {
    host: clap_host,
    main_thread: ThreadId,
    /// Raised when the plugin needs the main thread: with
    /// `reactivation_wanted`, `latency_announced` or both.
    restart_requested: Arc<AtomicBool>,
    /// The plugin asked for a deactivate / activate cycle (`request_restart`
    /// or a parameter info rescan).
    reactivation_wanted: AtomicBool,
    /// The plugin called `latency.changed`.
    latency_announced: AtomicBool,
    process_requested: AtomicBool,
    callback_requested: AtomicBool,
    state_dirty: AtomicBool,
    gui_resize: ResizeRequest,
    gui_closed: AtomicBool,
}

impl HostShared {
    fn new() -> Box<Self> {
        let mut shared = Box::new(Self {
            host: clap_host {
                clap_version: CLAP_VERSION,
                host_data: ptr::null_mut(),
                name: c"mz".as_ptr(),
                vendor: c"muz2".as_ptr(),
                url: c"".as_ptr(),
                version: c"0.2.0".as_ptr(),
                get_extension: Some(host_get_extension),
                request_restart: Some(host_request_restart),
                request_process: Some(host_request_process),
                request_callback: Some(host_request_callback),
            },
            main_thread: thread::current().id(),
            restart_requested: Arc::new(AtomicBool::new(false)),
            reactivation_wanted: AtomicBool::new(false),
            latency_announced: AtomicBool::new(false),
            process_requested: AtomicBool::new(false),
            callback_requested: AtomicBool::new(false),
            state_dirty: AtomicBool::new(false),
            gui_resize: ResizeRequest::default(),
            gui_closed: AtomicBool::new(false),
        });
        let data: *const Self = &*shared;
        shared.host.host_data = data.cast_mut().cast();
        shared
    }
}

unsafe fn shared<'a>(host: *const clap_host) -> Option<&'a HostShared> {
    let host = unsafe { host.as_ref() }?;
    unsafe { host.host_data.cast::<HostShared>().as_ref() }
}

static THREAD_CHECK: clap_host_thread_check = clap_host_thread_check {
    is_main_thread: Some(host_is_main_thread),
    is_audio_thread: Some(host_is_audio_thread),
};
static HOST_LOG: clap_host_log = clap_host_log {
    log: Some(host_log),
};
static HOST_PARAMS: clap_host_params = clap_host_params {
    rescan: Some(host_params_rescan),
    clear: Some(host_params_clear),
    request_flush: Some(host_request_process),
};
static HOST_LATENCY: clap_host_latency = clap_host_latency {
    changed: Some(host_latency_changed),
};
static HOST_STATE: clap_host_state = clap_host_state {
    mark_dirty: Some(host_mark_dirty),
};
static HOST_GUI: clap_host_gui = clap_host_gui {
    resize_hints_changed: Some(host_noop),
    request_resize: Some(host_gui_request_resize),
    request_show: Some(host_gui_refuse),
    request_hide: Some(host_gui_refuse),
    closed: Some(host_gui_closed),
};

unsafe extern "C" fn host_get_extension(_: *const clap_host, id: *const c_char) -> *const c_void {
    if id.is_null() {
        return ptr::null();
    }
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_THREAD_CHECK {
        ptr::from_ref(&THREAD_CHECK).cast()
    } else if id == CLAP_EXT_LOG {
        ptr::from_ref(&HOST_LOG).cast()
    } else if id == CLAP_EXT_PARAMS {
        ptr::from_ref(&HOST_PARAMS).cast()
    } else if id == CLAP_EXT_LATENCY {
        ptr::from_ref(&HOST_LATENCY).cast()
    } else if id == CLAP_EXT_STATE {
        ptr::from_ref(&HOST_STATE).cast()
    } else if id == CLAP_EXT_GUI {
        ptr::from_ref(&HOST_GUI).cast()
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn host_request_process(host: *const clap_host) {
    if let Some(s) = unsafe { shared(host) } {
        s.process_requested.store(true, Ordering::Release);
    }
}
unsafe extern "C" fn host_noop(_: *const clap_host) {}
unsafe extern "C" fn host_request_restart(host: *const clap_host) {
    if let Some(s) = unsafe { shared(host) } {
        s.reactivation_wanted.store(true, Ordering::Release);
        s.restart_requested.store(true, Ordering::Release);
    }
}
// CLAP lets a plugin change its latency only while it activates, yet plugins
// (every JUCE-wrapped one) call this from `process` and carry on with the new
// latency. Reactivating such a plugin would put the old latency back, so the
// announcement is kept apart from a restart request and the latency is read
// where the plugin stands (`ClapController::take_latency_change`).
unsafe extern "C" fn host_latency_changed(host: *const clap_host) {
    if let Some(s) = unsafe { shared(host) } {
        s.latency_announced.store(true, Ordering::Release);
        s.restart_requested.store(true, Ordering::Release);
    }
}
unsafe extern "C" fn host_request_callback(host: *const clap_host) {
    if let Some(s) = unsafe { shared(host) } {
        s.callback_requested.store(true, Ordering::Release);
    }
}
unsafe extern "C" fn host_mark_dirty(host: *const clap_host) {
    if let Some(s) = unsafe { shared(host) } {
        s.state_dirty.store(true, Ordering::Release);
    }
}
unsafe extern "C" fn host_is_main_thread(host: *const clap_host) -> bool {
    unsafe { shared(host) }.is_some_and(|s| s.main_thread == thread::current().id())
}
unsafe extern "C" fn host_is_audio_thread(_: *const clap_host) -> bool {
    IN_AUDIO_CALL.get()
}
// Plugin log lines may arrive on the audio thread; they are discarded.
unsafe extern "C" fn host_log(_: *const clap_host, _: i32, _: *const c_char) {}
unsafe extern "C" fn host_params_rescan(host: *const clap_host, flags: u32) {
    if flags & (CLAP_PARAM_RESCAN_INFO | CLAP_PARAM_RESCAN_ALL) != 0 {
        unsafe { host_request_restart(host) };
    }
}
unsafe extern "C" fn host_params_clear(_: *const clap_host, _: clap_id, _: u32) {}
unsafe extern "C" fn host_gui_request_resize(
    host: *const clap_host,
    width: u32,
    height: u32,
) -> bool {
    unsafe { shared(host) }.is_some_and(|s| s.gui_resize.post(EditorRect { width, height }))
}
unsafe extern "C" fn host_gui_refuse(_: *const clap_host) -> bool {
    false
}
unsafe extern "C" fn host_gui_closed(host: *const clap_host, _: bool) {
    if let Some(shared) = unsafe { shared(host) } {
        shared.gui_closed.store(true, Ordering::Release);
    }
}

// ============================================================================
// Instance
// ============================================================================

struct ClapInstance {
    plugin: *const clap_plugin,
    shared: ManuallyDrop<Box<HostShared>>,
    active: AtomicBool,
    _module: &'static ClapModule,
}

// Calls are partitioned by CLAP's threading roles: the controller and editor
// stay on the creating thread and the processor owns the audio-thread calls.
unsafe impl Send for ClapInstance {}
unsafe impl Sync for ClapInstance {}

/// Calls an optional function pointer of the plugin, if present.
macro_rules! plugin_call {
    ($instance:expr, $field:ident $(, $arg:expr)*) => {{
        let plugin = $instance.plugin;
        // SAFETY: `plugin` lives as long as the owning `ClapInstance`.
        unsafe { (*plugin).$field.map(|f| f(plugin $(, $arg)*)) }
    }};
}

impl ClapInstance {
    fn create(module: &'static ClapModule, id: &str) -> Result<Self, HostError> {
        let c_id = CString::new(id).map_err(|_| HostError::CreateFailed)?;
        let shared = HostShared::new();
        // SAFETY: the factory is valid and the host outlives the instance.
        let plugin = unsafe {
            let create = (*module.factory)
                .create_plugin
                .ok_or(HostError::CreateFailed)?;
            create(module.factory, &shared.host, c_id.as_ptr())
        };
        if plugin.is_null() {
            return Err(HostError::CreateFailed);
        }
        let instance = Self {
            plugin,
            shared: ManuallyDrop::new(shared),
            active: AtomicBool::new(false),
            _module: module,
        };
        if plugin_call!(instance, init) != Some(true) {
            return Err(HostError::InitFailed);
        }
        Ok(instance)
    }

    /// # Safety
    /// `T` must be the vtable type the CLAP specification assigns to `id`.
    unsafe fn extension<T>(&self, id: &CStr) -> Option<&T> {
        let ptr = plugin_call!(self, get_extension, id.as_ptr())?;
        unsafe { ptr.cast::<T>().as_ref() }
    }

    fn deactivate(&self) {
        if self.active.swap(false, Ordering::AcqRel) {
            plugin_call!(self, deactivate);
        }
    }
}

impl Drop for ClapInstance {
    fn drop(&mut self) {
        // `destroy` is a main-thread call. If the last owner is elsewhere the
        // instance and its host record are leaked instead.
        if thread::current().id() != self.shared.main_thread {
            return;
        }
        self.deactivate();
        plugin_call!(self, destroy);
        // SAFETY: the plugin is gone, so nothing references the host record.
        unsafe { ManuallyDrop::drop(&mut self.shared) };
    }
}

// ============================================================================
// Parameters, ports, discovery
// ============================================================================

#[derive(Default)]
struct Params {
    specs: Vec<ParamSpec>,
    slots: Vec<ParamSlot>,
    summaries: Vec<PluginParamSummary>,
}

fn read_params(instance: &ClapInstance) -> Params {
    let mut params = Params::default();
    // SAFETY: the extension id matches the vtable type.
    let Some(ext) = (unsafe { instance.extension::<clap_plugin_params>(CLAP_EXT_PARAMS) }) else {
        return params;
    };
    let (Some(count), Some(get_info)) = (ext.count, ext.get_info) else {
        return params;
    };
    // SAFETY: calls follow the params extension contract on the main thread.
    let count = unsafe { count(instance.plugin) }.min(u32::from(u16::MAX) + 1);
    for i in 0..count {
        let mut info: clap_param_info = unsafe { std::mem::zeroed() };
        let ok = unsafe { get_info(instance.plugin, i, &mut info) };
        let flag = |bit| ok && info.flags & bit != 0;
        let stepped = flag(CLAP_PARAM_IS_STEPPED);
        let (min, max) = (info.min_value, info.max_value);
        let scale = if stepped && min == 0.0 && max == 1.0 {
            ParamScale::Boolean
        } else if stepped && min == 0.0 && max > 1.0 && max < f64::from(u16::MAX) {
            ParamScale::Stepped {
                steps: max as u16 + 1,
            }
        } else {
            ParamScale::Linear {
                min: min as f32,
                max: max as f32,
            }
        };
        let id = if ok { info.id } else { CLAP_INVALID_ID };
        if ok && id != CLAP_INVALID_ID {
            params.summaries.push(PluginParamSummary {
                id,
                name: fixed_string(&info.name),
                module: fixed_string(&info.module),
                min,
                max,
                default: info.default_value,
                is_stepped: stepped,
            });
        }
        // A failed query still occupies its index so later ones stay aligned.
        params.specs.push(ParamSpec {
            domain: Default::default(),
            index: ParamIdx(i as u16),
            id: id.to_string(),
            label: fixed_string(&info.name),
            scale,
            default_value: info.default_value as f32,
            automatable: flag(CLAP_PARAM_IS_AUTOMATABLE),
            per_voice: flag(CLAP_PARAM_IS_AUTOMATABLE_PER_NOTE_ID),
        });
        params.slots.push(ParamSlot {
            native_id: id,
            cookie: info.cookie as usize,
            min,
            max,
            mapping: if stepped {
                ParamMapping::Integer
            } else {
                ParamMapping::Plain
            },
            writable: ok && id != CLAP_INVALID_ID && !flag(CLAP_PARAM_IS_READONLY),
            per_voice: flag(CLAP_PARAM_IS_AUTOMATABLE_PER_NOTE_ID),
        });
    }
    params
}

/// Channel counts per port, or `None` when the extension is absent.
fn audio_ports(instance: &ClapInstance, is_input: bool) -> Option<Vec<u32>> {
    // SAFETY: the extension id matches the vtable type.
    let ext = unsafe { instance.extension::<clap_plugin_audio_ports>(CLAP_EXT_AUDIO_PORTS) }?;
    let (count, get) = (ext.count?, ext.get?);
    // SAFETY: main-thread port queries with an owned out-parameter.
    let count = unsafe { count(instance.plugin, is_input) };
    Some(
        (0..count.min(MAX_PORTS as u32 + 1))
            .map(|i| unsafe {
                let mut info: clap_audio_port_info = std::mem::zeroed();
                if get(instance.plugin, i, is_input, &mut info) {
                    info.channel_count
                } else {
                    0
                }
            })
            .collect(),
    )
}

fn port_layout(instance: &ClapInstance, instrument: bool) -> (Vec<u32>, Vec<u32>) {
    let inputs = audio_ports(instance, true);
    let outputs = audio_ports(instance, false);
    match (inputs, outputs) {
        (None, None) => (if instrument { vec![] } else { vec![2] }, vec![2]),
        (i, o) => (i.unwrap_or_default(), o.unwrap_or_default()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoteDialect {
    None,
    Clap,
    Midi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NotePort {
    /// How notes are sent.
    dialect: NoteDialect,
    /// The port also takes raw MIDI, for controllers and pitch bend.
    midi: bool,
}

fn note_port(instance: &ClapInstance, instrument: bool) -> NotePort {
    let fallback = NotePort {
        dialect: if instrument {
            NoteDialect::Clap
        } else {
            NoteDialect::None
        },
        midi: false,
    };
    // SAFETY: the extension id matches the vtable type.
    let Some(ext) = (unsafe { instance.extension::<clap_plugin_note_ports>(CLAP_EXT_NOTE_PORTS) })
    else {
        return fallback;
    };
    let (Some(count), Some(get)) = (ext.count, ext.get) else {
        return fallback;
    };
    // SAFETY: main-thread port queries with an owned out-parameter.
    unsafe {
        let mut info: clap_note_port_info = std::mem::zeroed();
        if count(instance.plugin, true) == 0 || !get(instance.plugin, 0, true, &mut info) {
            return NotePort {
                dialect: NoteDialect::None,
                midi: false,
            };
        }
        let midi = info.supported_dialects & CLAP_NOTE_DIALECT_MIDI != 0;
        let dialect = if info.supported_dialects & CLAP_NOTE_DIALECT_CLAP != 0 {
            NoteDialect::Clap
        } else if midi {
            NoteDialect::Midi
        } else {
            NoteDialect::None
        };
        NotePort { dialect, midi }
    }
}

/// The note expression standing in for a controller on ports without MIDI,
/// with the expression value for the seven-bit data.
fn controller_expression(controller: u8, value: u8) -> Option<(clap_note_expression, f64)> {
    let expression = match controller {
        1 => CLAP_NOTE_EXPRESSION_VIBRATO,
        7 => CLAP_NOTE_EXPRESSION_VOLUME,
        10 => CLAP_NOTE_EXPRESSION_PAN,
        11 => CLAP_NOTE_EXPRESSION_EXPRESSION,
        74 => CLAP_NOTE_EXPRESSION_BRIGHTNESS,
        _ => return None,
    };
    // All five accept `0..=1`; for volume that is silence to unity gain.
    Some((expression, f64::from(value.min(127)) / 127.0))
}

/// The `clap.render` mode for an activation. Plugins with a hard real-time
/// requirement (hardware proxies) stay in real-time mode.
fn select_render_mode(offline: bool, hard_realtime: bool) -> RenderMode {
    match (offline, hard_realtime) {
        (false, _) => RenderMode::Realtime,
        (true, false) => RenderMode::Offline,
        (true, true) => RenderMode::RealtimeRequired,
    }
}

/// Tells an inactive plugin how it will be driven. Main thread only. `None`
/// when the plugin has no render extension or refused the mode.
fn apply_render_mode(instance: &ClapInstance, offline: bool) -> Option<RenderMode> {
    // SAFETY: the extension id matches the vtable type.
    let ext = unsafe { instance.extension::<clap_plugin_render>(CLAP_EXT_RENDER) }?;
    let set = ext.set?;
    // SAFETY: main-thread calls on a live, inactive plugin.
    unsafe {
        let hard = ext
            .has_hard_realtime_requirement
            .is_some_and(|f| f(instance.plugin));
        let mode = select_render_mode(offline, hard);
        let raw = if mode == RenderMode::Offline {
            CLAP_RENDER_OFFLINE
        } else {
            CLAP_RENDER_REALTIME
        };
        set(instance.plugin, raw).then_some(mode)
    }
}

fn device_spec(id: &str, inputs: &[u32], outputs: &[u32], params: Vec<ParamSpec>) -> DeviceSpec {
    let channels = |ports: &[u32], i: usize| ports.get(i).map_or(0, |&c| c.min(255) as u8);
    DeviceSpec {
        type_id: format!("clap:{id}"),
        category: DeviceCategory::ExternalPlugin,
        audio_in_channels: channels(inputs, 0),
        audio_out_channels: channels(outputs, 0),
        sidechain_in_channels: channels(inputs, 1),
        params,
        supports_exact_checkpoint: false,
    }
}

pub(crate) fn scan_module(module: &'static ClapModule, path: &str) -> Vec<DiscoveredPlugin> {
    module
        .descriptors()
        .into_iter()
        .map(|descriptor| {
            let instrument = descriptor.is_instrument();
            // A plugin that cannot be instantiated is still listed, without
            // parameters.
            let spec = match ClapInstance::create(module, &descriptor.id) {
                Ok(instance) => {
                    let (inputs, outputs) = port_layout(&instance, instrument);
                    device_spec(
                        &descriptor.id,
                        &inputs,
                        &outputs,
                        read_params(&instance).specs,
                    )
                }
                Err(_) => {
                    let inputs: &[u32] = if instrument { &[] } else { &[2] };
                    device_spec(&descriptor.id, inputs, &[2], Vec::new())
                }
            };
            DiscoveredPlugin {
                bundle_id: descriptor.id,
                path: path.to_owned(),
                spec,
            }
        })
        .collect()
}

pub(crate) fn scan_clap(path: &Path) -> Vec<DiscoveredPlugin> {
    let (Some(name), Ok(module)) = (path.to_str(), ClapModule::load(path)) else {
        return Vec::new();
    };
    scan_module(module, name)
}

/// The id of the first plugin a module lists.
pub(crate) fn first_plugin_id(path: &Path) -> Result<Option<String>, HostError> {
    Ok(ClapModule::load(path)?
        .descriptors()
        .into_iter()
        .next()
        .map(|d| d.id))
}

// ============================================================================
// Controller (main thread)
// ============================================================================

pub struct ClapController {
    instance: Arc<ClapInstance>,
    spec: DeviceSpec,
    slots: Arc<[ParamSlot]>,
    summaries: Vec<PluginParamSummary>,
    instrument: bool,
    render_mode: Option<RenderMode>,
    attached: Arc<AtomicBool>,
}

impl ClapController {
    /// Creates and initialises a plugin; the calling thread becomes its main
    /// thread.
    pub fn load(path: &Path, bundle_id: &str) -> Result<Self, HostError> {
        Self::from_module(ClapModule::load(path)?, bundle_id)
    }

    pub(crate) fn from_module(
        module: &'static ClapModule,
        bundle_id: &str,
    ) -> Result<Self, HostError> {
        let descriptor = module
            .descriptors()
            .into_iter()
            .find(|d| d.id == bundle_id)
            .ok_or_else(|| HostError::PluginNotFound {
                bundle_id: bundle_id.to_owned(),
            })?;
        let instance = ClapInstance::create(module, bundle_id)?;
        let instrument = descriptor.is_instrument();
        let (inputs, outputs) = port_layout(&instance, instrument);
        let params = read_params(&instance);
        Ok(Self {
            spec: device_spec(bundle_id, &inputs, &outputs, params.specs),
            instance: Arc::new(instance),
            slots: params.slots.into(),
            summaries: params.summaries,
            instrument,
            render_mode: None,
            attached: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether the plugin asked to be reactivated, or announced a new
    /// latency, since the last activation.
    pub fn restart_requested(&self) -> bool {
        self.instance
            .shared
            .restart_requested
            .load(Ordering::Acquire)
    }

    /// Returns and clears the plugin's unsaved-state flag.
    pub fn take_state_dirty(&self) -> bool {
        self.instance
            .shared
            .state_dirty
            .swap(false, Ordering::AcqRel)
    }

    /// What the plugin reports through `clap.latency` now. Main thread only.
    fn plugin_latency(&self) -> u32 {
        // SAFETY: the extension id matches the vtable type.
        unsafe {
            self.instance
                .extension::<clap_plugin_latency>(CLAP_EXT_LATENCY)
                .and_then(|ext| ext.get)
                .map_or(0, |get| get(self.instance.plugin))
        }
    }

    fn state_extension(&self) -> Result<&clap_plugin_state, HostError> {
        // SAFETY: the extension id matches the vtable type.
        unsafe { self.instance.extension(CLAP_EXT_STATE) }.ok_or(HostError::StateUnsupported)
    }
}

unsafe extern "C" fn write_state(
    stream: *const clap_ostream,
    buffer: *const c_void,
    size: u64,
) -> i64 {
    // SAFETY: `ctx` is the `Vec` passed by `save_state`.
    unsafe {
        let out = &mut *(*stream).ctx.cast::<Vec<u8>>();
        let size = size as usize;
        if buffer.is_null() || size > MAX_STATE_BYTES - out.len() {
            return -1;
        }
        out.extend_from_slice(std::slice::from_raw_parts(buffer.cast::<u8>(), size));
        size as i64
    }
}

unsafe extern "C" fn read_state(
    stream: *const clap_istream,
    buffer: *mut c_void,
    size: u64,
) -> i64 {
    // SAFETY: `ctx` is the remaining-bytes cursor passed by `load_state`.
    unsafe {
        let rest = &mut *(*stream).ctx.cast::<&[u8]>();
        if buffer.is_null() {
            return -1;
        }
        let n = rest.len().min(usize::try_from(size).unwrap_or(usize::MAX));
        ptr::copy_nonoverlapping(rest.as_ptr(), buffer.cast::<u8>(), n);
        *rest = &rest[n..];
        n as i64
    }
}

impl PluginController for ClapController {
    fn take_state_dirty(&self) -> bool {
        ClapController::take_state_dirty(self)
    }
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    fn param_slots(&self) -> Arc<[ParamSlot]> {
        self.slots.clone()
    }

    fn activate(&mut self, config: ActivationConfig) -> Result<Activation, HostError> {
        let config = config.validate()?;
        if self.instance.active.load(Ordering::Acquire) {
            return Err(HostError::AlreadyActive);
        }
        let (inputs, outputs) = port_layout(&self.instance, self.instrument);
        check_port_layout(&inputs)?;
        check_port_layout(&outputs)?;
        let notes = note_port(&self.instance, self.instrument);
        // Set while inactive so plugins that configure at activation see it.
        self.render_mode = apply_render_mode(&self.instance, config.offline);
        if plugin_call!(
            self.instance,
            activate,
            f64::from(config.sample_rate),
            1,
            config.max_block_frames
        ) != Some(true)
        {
            return Err(HostError::ActivateFailed);
        }
        self.instance.active.store(true, Ordering::Release);
        // Cleared after `activate` returns: a plugin announces its latency
        // through `latency.changed` during activation, which the read below
        // already honours, so it is no request to restart again.
        let shared = &self.instance.shared;
        shared.latency_announced.store(false, Ordering::Release);
        shared.reactivation_wanted.store(false, Ordering::Release);
        shared.restart_requested.store(false, Ordering::Release);
        let latency_frames = self.plugin_latency();
        let (attachment, attached) = Attachment::new();
        self.attached = attached;
        let max = config.max_block_frames as usize;
        let processor = ClapProcessor {
            inputs: ClapPorts::new(&inputs, max),
            outputs: ClapPorts::new(&outputs, max),
            events: Vec::with_capacity(
                RAW_EVENTS_PER_EVENT * event_capacity(config.max_block_frames),
            ),
            lost: 0,
            ids: native_index(&self.slots),
            slots: self.slots.clone(),
            notes,
            started: false,
            failed: false,
            steady_time: 0,
            sleeping: None,
            instance: self.instance.clone(),
            _attachment: attachment,
        };
        Ok(Activation {
            processor: Box::new(processor),
            latency_frames,
            bend_by_expression: !notes.midi && notes.dialect == NoteDialect::Clap,
        })
    }

    fn processor_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }

    fn restart_signal(&self) -> Option<Arc<AtomicBool>> {
        Some(self.instance.shared.restart_requested.clone())
    }

    fn take_latency_change(&mut self) -> Option<u32> {
        let shared = &self.instance.shared;
        if !self.instance.active.load(Ordering::Acquire)
            || !shared.latency_announced.swap(false, Ordering::AcqRel)
        {
            return None;
        }
        // A restart asked for as well reads the latency when it reactivates.
        if shared.reactivation_wanted.load(Ordering::Acquire) {
            return None;
        }
        shared.restart_requested.store(false, Ordering::Release);
        // A request that raced the store above keeps its signal.
        if shared.reactivation_wanted.load(Ordering::Acquire)
            || shared.latency_announced.load(Ordering::Acquire)
        {
            shared.restart_requested.store(true, Ordering::Release);
        }
        Some(self.plugin_latency())
    }

    fn deactivate(&mut self) -> Result<(), HostError> {
        if self.processor_attached() {
            return Err(HostError::KernelAttached);
        }
        if !self.instance.active.load(Ordering::Acquire) {
            return Err(HostError::NotActive);
        }
        self.instance.deactivate();
        Ok(())
    }

    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        let save = self.state_extension()?.save;
        let save = save.ok_or(HostError::StateUnsupported)?;
        let mut bytes = Vec::new();
        let stream = clap_ostream {
            ctx: ptr::from_mut(&mut bytes).cast(),
            write: Some(write_state),
        };
        // SAFETY: the stream and its context outlive the call.
        if unsafe { save(self.instance.plugin, &stream) } {
            Ok(bytes)
        } else {
            Err(HostError::StateFailed)
        }
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), HostError> {
        let load = self.state_extension()?.load;
        let load = load.ok_or(HostError::StateUnsupported)?;
        let state = decode_clap(state)?;
        let mut rest: &[u8] = &state;
        let stream = clap_istream {
            ctx: ptr::from_mut(&mut rest).cast(),
            read: Some(read_state),
        };
        // SAFETY: the stream and its context outlive the call.
        if !unsafe { load(self.instance.plugin, &stream) } {
            return Err(HostError::StateFailed);
        }
        self.idle(&mut |_| {});
        if !self.instance.active.load(Ordering::Acquire) {
            let params = read_params(&self.instance);
            self.spec.params = params.specs;
            self.slots = params.slots.into();
            self.summaries = params.summaries;
        }
        Ok(())
    }

    fn open_editor(
        &mut self,
        parent: ParentWindowHandle,
    ) -> Result<PluginEditorSession, HostError> {
        // SAFETY: the extension id matches the vtable type.
        let gui = unsafe {
            self.instance
                .extension::<clap_plugin_gui>(CLAP_EXT_GUI)
                .copied()
        }
        .ok_or(EditorError::NoGui)?;
        let view = ClapEditorView {
            gui,
            created: false,
            instance: self.instance.clone(),
        };
        Ok(PluginEditorSession::open(Box::new(view), parent)?)
    }

    fn idle(&mut self, _ui_edit: &mut dyn FnMut(ParamEvent)) {
        // UI edits reach the processor inside CLAP, which reports them as
        // output events.
        if self
            .instance
            .shared
            .callback_requested
            .swap(false, Ordering::AcqRel)
        {
            plugin_call!(self.instance, on_main_thread);
        }
    }

    fn current_values(&mut self) -> Vec<(ParamIdx, f32)> {
        // SAFETY: the extension id matches the vtable type.
        let get = unsafe {
            self.instance
                .extension::<clap_plugin_params>(CLAP_EXT_PARAMS)
                .and_then(|ext| ext.get_value)
        };
        let Some(get) = get else {
            return Vec::new();
        };
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                let mut value = 0.0;
                // SAFETY: main-thread query with an owned out-parameter.
                unsafe { get(self.instance.plugin, slot.native_id, &mut value) }
                    .then(|| (ParamIdx(i as u16), slot.from_native(value)))
            })
            .collect()
    }

    fn unheard_lanes(&self) -> Vec<u16> {
        // Note expression needs a port that takes CLAP notes.
        match note_port(&self.instance, self.instrument).dialect {
            NoteDialect::Clap => Vec::new(),
            NoteDialect::None | NoteDialect::Midi => HostedPluginKernel::RAMP_LANES.to_vec(),
        }
    }

    fn param_summaries(&self) -> Vec<PluginParamSummary> {
        self.summaries.clone()
    }

    fn render_mode(&self) -> Option<RenderMode> {
        self.render_mode
    }
}

// ============================================================================
// Editor
// ============================================================================

struct ClapEditorView {
    gui: clap_plugin_gui,
    created: bool,
    instance: Arc<ClapInstance>,
}

fn window_api(parent: ParentWindowHandle) -> &'static CStr {
    match parent {
        ParentWindowHandle::Standalone => c"",
        ParentWindowHandle::X11Window(_) => CLAP_WINDOW_API_X11,
        ParentWindowHandle::WaylandSurface(_) => CLAP_WINDOW_API_WAYLAND,
    }
}

fn clap_parent(parent: ParentWindowHandle) -> clap_window {
    clap_window {
        api: window_api(parent).as_ptr(),
        specific: match parent {
            ParentWindowHandle::Standalone => unreachable!("standalone editors have no parent"),
            ParentWindowHandle::X11Window(id) => clap_window_handle { x11: id as _ },
            ParentWindowHandle::WaylandSurface(surface) => clap_window_handle {
                ptr: surface as *mut c_void,
            },
        },
    }
}

impl EditorView for ClapEditorView {
    fn supports(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> bool {
        let floating = mode == EditorMode::Floating;
        // SAFETY: gui calls are made on the main thread with a live plugin.
        self.gui.is_api_supported.is_some_and(|f| unsafe {
            f(self.instance.plugin, window_api(parent).as_ptr(), floating)
        })
    }

    fn create(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> Result<(), EditorError> {
        let floating = mode == EditorMode::Floating;
        self.instance
            .shared
            .gui_closed
            .store(false, Ordering::Release);
        // Drop any size requested while no editor existed.
        self.instance.shared.gui_resize.take();
        // SAFETY: as above.
        let ok = self.gui.create.is_some_and(|f| unsafe {
            f(self.instance.plugin, window_api(parent).as_ptr(), floating)
        });
        self.created = ok;
        ok.then_some(()).ok_or(EditorError::CreateFailed)
    }

    fn size(&mut self) -> Option<EditorRect> {
        let mut rect = EditorRect::default();
        // SAFETY: as above, with owned out-parameters.
        let ok =
            unsafe { self.gui.get_size?(self.instance.plugin, &mut rect.width, &mut rect.height) };
        ok.then_some(rect)
    }

    fn attach(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> Result<(), EditorError> {
        let window = clap_parent(parent);
        let attach = match mode {
            EditorMode::Embedded => self.gui.set_parent,
            EditorMode::Floating => self.gui.set_transient,
        };
        // SAFETY: as above; `window` outlives the call.
        let ok = attach.is_some_and(|f| unsafe { f(self.instance.plugin, &window) });
        // A floating window is usable even without a transient relationship.
        (ok || mode == EditorMode::Floating)
            .then_some(())
            .ok_or(EditorError::AttachFailed)
    }

    fn show(&mut self) -> Result<(), EditorError> {
        // SAFETY: as above.
        let ok = self
            .gui
            .show
            .is_some_and(|f| unsafe { f(self.instance.plugin) });
        ok.then_some(()).ok_or(EditorError::ShowFailed)
    }

    fn resize(&mut self, rect: EditorRect) -> Result<EditorRect, EditorError> {
        let plugin = self.instance.plugin;
        // SAFETY: as above, with owned in/out parameters.
        unsafe {
            if !self.gui.can_resize.is_some_and(|f| f(plugin)) {
                return self
                    .size()
                    .filter(|&current| current == rect)
                    .ok_or(EditorError::NotResizable);
            }
            let mut accepted = rect;
            if let Some(adjust) = self.gui.adjust_size
                && !adjust(plugin, &mut accepted.width, &mut accepted.height)
            {
                return Err(EditorError::ResizeRejected);
            }
            self.gui
                .set_size
                .filter(|f| f(plugin, accepted.width, accepted.height))
                .map(|_| accepted)
                .ok_or(EditorError::ResizeRejected)
        }
    }

    fn take_resize_request(&mut self) -> Option<EditorRect> {
        self.instance.shared.gui_resize.take()
    }

    fn apply_resize_request(&mut self, rect: EditorRect) -> Result<EditorRect, EditorError> {
        // `request_resize` already carried the plugin's own size; only the
        // parent window has to follow.
        Ok(rect)
    }

    fn closed(&self) -> bool {
        self.instance.shared.gui_closed.load(Ordering::Acquire)
    }

    fn destroy(&mut self) {
        if std::mem::take(&mut self.created) {
            // SAFETY: as above; the view was created and not yet destroyed.
            unsafe {
                if !self.closed()
                    && let Some(hide) = self.gui.hide
                {
                    hide(self.instance.plugin);
                }
                if let Some(destroy) = self.gui.destroy {
                    destroy(self.instance.plugin);
                }
            }
            self.instance.shared.gui_resize.take();
        }
    }
}

// ============================================================================
// Processor (audio thread)
// ============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
union RawEvent {
    header: clap_event_header,
    note: clap_event_note,
    expression: clap_event_note_expression,
    param: clap_event_param_value,
    midi: clap_event_midi,
}

fn header<T>(time: u32, type_: u16) -> clap_event_header {
    clap_event_header {
        size: size_of::<T>() as u32,
        time,
        space_id: CLAP_CORE_EVENT_SPACE_ID,
        type_,
        flags: 0,
    }
}

struct ClapPorts {
    buffers: Box<[clap_audio_buffer]>,
    samples: PortBuffers,
}

// `buffers` only points into `samples`.
unsafe impl Send for ClapPorts {}

impl ClapPorts {
    fn new(channels: &[u32], max_frames: usize) -> Self {
        let mut samples = PortBuffers::new(channels, max_frames);
        let buffers = (0..samples.port_count())
            .map(|port| clap_audio_buffer {
                data32: samples.channel_pointers(port),
                data64: ptr::null_mut(),
                channel_count: samples.channel_count(port) as u32,
                latency: 0,
                constant_mask: 0,
            })
            .collect();
        Self { buffers, samples }
    }
}

struct ClapProcessor {
    inputs: ClapPorts,
    outputs: ClapPorts,
    events: Vec<RawEvent>,
    /// Events of this block that `events` had no room for.
    lost: u64,
    ids: Box<[(u32, u16)]>,
    slots: Arc<[ParamSlot]>,
    notes: NotePort,
    started: bool,
    failed: bool,
    steady_time: i64,
    sleeping: Option<(u64, f64)>,
    instance: Arc<ClapInstance>,
    // Must stay last: releases the controller only after `instance`.
    _attachment: Attachment,
}

struct OutputContext<'a> {
    feedback: &'a mut Producer<ParamEvent>,
    ids: &'a [(u32, u16)],
    slots: &'a [ParamSlot],
    offset: u32,
}

unsafe extern "C" fn input_size(list: *const clap_input_events) -> u32 {
    // SAFETY: `ctx` is the event vector borrowed for this `process` call.
    unsafe { (&*(*list).ctx.cast::<Vec<RawEvent>>()).len() as u32 }
}

unsafe extern "C" fn input_get(
    list: *const clap_input_events,
    index: u32,
) -> *const clap_event_header {
    // SAFETY: as above.
    unsafe {
        let events = &*(*list).ctx.cast::<Vec<RawEvent>>();
        events
            .get(index as usize)
            .map_or(ptr::null(), |e| &raw const e.header)
    }
}

unsafe extern "C" fn output_push(
    list: *const clap_output_events,
    event: *const clap_event_header,
) -> bool {
    // SAFETY: `ctx` is the `OutputContext` borrowed for this `process` call and
    // `event` is a complete event of the size named in its header.
    unsafe {
        let context = &mut *(*list).ctx.cast::<OutputContext<'_>>();
        let Some(head) = event.as_ref() else {
            return false;
        };
        if head.space_id != CLAP_CORE_EVENT_SPACE_ID
            || head.type_ != CLAP_EVENT_PARAM_VALUE
            || (head.size as usize) < size_of::<clap_event_param_value>()
        {
            return true;
        }
        let value = ptr::read_unaligned(event.cast::<clap_event_param_value>());
        let Some(param) = lookup_native(context.ids, value.param_id) else {
            return true;
        };
        context
            .feedback
            .push(ParamEvent {
                param,
                value: context.slots[usize::from(param.0)].from_native(value.value),
                sample_offset: context.offset.saturating_add(head.time),
            })
            .is_ok()
    }
}

impl ClapProcessor {
    fn push(&mut self, event: RawEvent) {
        if self.events.len() < self.events.capacity() {
            self.events.push(event);
        } else {
            self.lost += 1;
        }
    }

    /// `note_id`, `channel` and `key` of `-1` address every voice.
    fn push_expression(
        &mut self,
        time: u32,
        expression_id: clap_note_expression,
        (note_id, channel, key): (i32, i16, i16),
        value: f64,
    ) {
        self.push(RawEvent {
            expression: clap_event_note_expression {
                header: header::<clap_event_note_expression>(time, CLAP_EVENT_NOTE_EXPRESSION),
                expression_id,
                note_id,
                port_index: 0,
                channel,
                key,
                value,
            },
        });
    }

    fn push_tuning(&mut self, time: u32, note_id: i32, key: i16, semitones: f32) {
        self.push_expression(
            time,
            CLAP_NOTE_EXPRESSION_TUNING,
            (note_id, 0, key),
            f64::from(semitones.clamp(-120.0, 120.0)),
        );
    }

    fn push_midi(&mut self, time: u32, data: [u8; 3]) {
        self.push(RawEvent {
            midi: clap_event_midi {
                header: header::<clap_event_midi>(time, CLAP_EVENT_MIDI),
                port_index: 0,
                data,
            },
        });
    }

    fn push_note(&mut self, time: u32, on: bool, note_id: i32, key: i16, velocity: f32) {
        match self.notes.dialect {
            NoteDialect::None => {}
            NoteDialect::Clap => {
                let kind = if on {
                    CLAP_EVENT_NOTE_ON
                } else {
                    CLAP_EVENT_NOTE_OFF
                };
                self.push(RawEvent {
                    note: clap_event_note {
                        header: header::<clap_event_note>(time, kind),
                        note_id,
                        port_index: 0,
                        channel: 0,
                        key,
                        velocity: f64::from(velocity),
                    },
                });
            }
            NoteDialect::Midi => {
                let status = if on { 0x90 } else { 0x80 };
                // A zero note-on velocity would read as note-off.
                let velocity = ((velocity * 127.0).round() as u8).max(u8::from(on));
                self.push_midi(time, [status, key as u8 & 0x7f, velocity.min(127)]);
            }
        }
    }

    fn translate(&mut self, time: u32, event: PluginEvent) {
        match event {
            PluginEvent::Param {
                native_id,
                cookie,
                value,
                note,
                ..
            } => self.push(RawEvent {
                param: clap_event_param_value {
                    header: header::<clap_event_param_value>(time, CLAP_EVENT_PARAM_VALUE),
                    param_id: native_id,
                    cookie: cookie as *mut c_void,
                    note_id: note.map_or(-1, |n| n.note_id),
                    port_index: note.map_or(-1, |_| 0),
                    channel: note.map_or(-1, |_| 0),
                    key: note.map_or(-1, |n| n.key),
                    value,
                },
            }),
            PluginEvent::NoteOn {
                note,
                velocity,
                tuning_semitones,
            } => {
                self.push_note(time, true, note.note_id, note.key, velocity);
                if self.notes.dialect == NoteDialect::Clap && tuning_semitones != 0.0 {
                    self.push_tuning(time, note.note_id, note.key, tuning_semitones);
                }
            }
            PluginEvent::NoteOff { note, velocity } => {
                self.push_note(time, false, note.note_id, note.key, velocity);
            }
            PluginEvent::NoteTuning {
                note,
                semitones_from_key,
                ..
            } => {
                if self.notes.dialect == NoteDialect::Clap {
                    self.push_tuning(time, note.note_id, note.key, semitones_from_key);
                }
            }
            PluginEvent::NoteExpression { note, kind, value } => {
                if self.notes.dialect == NoteDialect::Clap {
                    let expr_id = match kind {
                        NoteExpressionKind::Volume => CLAP_NOTE_EXPRESSION_VOLUME,
                        NoteExpressionKind::Pan => CLAP_NOTE_EXPRESSION_PAN,
                        NoteExpressionKind::Vibrato => CLAP_NOTE_EXPRESSION_VIBRATO,
                        NoteExpressionKind::Expression => CLAP_NOTE_EXPRESSION_EXPRESSION,
                        NoteExpressionKind::Brightness => CLAP_NOTE_EXPRESSION_BRIGHTNESS,
                        NoteExpressionKind::Pressure => CLAP_NOTE_EXPRESSION_PRESSURE,
                    };
                    self.push_expression(time, expr_id, (note.note_id, 0, note.key), value);
                }
            }
            PluginEvent::ControlChange { controller, value } => {
                if self.notes.midi {
                    self.push_midi(time, control_change_bytes(controller, value));
                } else if self.notes.dialect == NoteDialect::Clap
                    && let Some((expression, value)) = controller_expression(controller, value)
                {
                    self.push_expression(time, expression, (-1, -1, -1), value);
                }
            }
            // Without MIDI input the kernel bends through note tuning instead.
            PluginEvent::PitchBend { value } => {
                if self.notes.midi {
                    self.push_midi(time, pitch_bend_bytes(value));
                }
            }
        }
    }
}

impl PluginProcessor for ClapProcessor {
    fn reset(&mut self) {
        audio_call(|| plugin_call!(self.instance, reset));
        self.steady_time = 0;
        self.sleeping = None;
    }

    fn process(&mut self, block: PluginBlock<'_, '_>) {
        let PluginBlock {
            transport,
            events,
            audio,
            offset,
            frames,
            feedback,
            dropped,
        } = block;
        let requested = self
            .instance
            .shared
            .process_requested
            .swap(false, Ordering::AcqRel);
        let input_quiet = || {
            audio
                .inputs
                .iter()
                .chain(audio.sidechain)
                .all(|ch| ch[offset..offset + frames].iter().all(|&v| v == 0.))
        };
        let next_frame = transport.start_frame.saturating_add(frames as u64);
        if self.sleeping.take() == Some((transport.start_frame, transport.tempo_bpm))
            && !requested
            && events.is_empty()
            && input_quiet()
        {
            for ch in audio.outputs.iter_mut() {
                ch[offset..offset + frames].fill(0.);
            }
            self.steady_time += frames as i64;
            self.sleeping = Some((next_frame, transport.tempo_bpm));
            return;
        }
        if !self.started && !self.failed {
            let started = audio_call(|| plugin_call!(self.instance, start_processing));
            self.started = started != Some(false);
            self.failed = !self.started;
        }

        self.inputs.samples.clear(frames);
        self.outputs.samples.clear(frames);
        self.inputs.samples.fill(0, audio.inputs, offset, frames);
        self.inputs.samples.fill(1, audio.sidechain, offset, frames);
        for buffer in self
            .inputs
            .buffers
            .iter_mut()
            .chain(&mut self.outputs.buffers)
        {
            buffer.constant_mask = 0;
        }

        self.events.clear();
        for event in events {
            self.translate(event.offset, event.event);
        }
        let lost = std::mem::take(&mut self.lost);
        if lost > 0 {
            dropped.fetch_add(lost, Ordering::Relaxed);
        }

        let seconds = transport.start_frame as f64 / f64::from(transport.sample_rate.max(1));
        let has_tsig = transport.tsig_num > 0 && transport.tsig_denom > 0;
        let mut transport_flags = CLAP_TRANSPORT_HAS_TEMPO
            | CLAP_TRANSPORT_HAS_BEATS_TIMELINE
            | CLAP_TRANSPORT_HAS_SECONDS_TIMELINE
            | CLAP_TRANSPORT_IS_PLAYING;
        if has_tsig {
            transport_flags |= CLAP_TRANSPORT_HAS_TIME_SIGNATURE;
        }
        let clap_transport = clap_event_transport {
            header: header::<clap_event_transport>(0, CLAP_EVENT_TRANSPORT),
            flags: transport_flags,
            song_pos_beats: (transport.start_beat * CLAP_BEATTIME_FACTOR as f64).round() as i64,
            song_pos_seconds: (seconds * CLAP_SECTIME_FACTOR as f64).round() as i64,
            tempo: transport.tempo_bpm,
            tempo_inc: 0.0,
            loop_start_beats: 0,
            loop_end_beats: 0,
            loop_start_seconds: 0,
            loop_end_seconds: 0,
            bar_start: (transport.bar_start_beats * CLAP_BEATTIME_FACTOR as f64).round() as i64,
            bar_number: transport.bar_number,
            tsig_num: transport.tsig_num,
            tsig_denom: transport.tsig_denom,
        };

        if !self.failed {
            let in_events = clap_input_events {
                ctx: ptr::from_mut(&mut self.events).cast(),
                size: Some(input_size),
                get: Some(input_get),
            };
            let mut context = OutputContext {
                feedback,
                ids: &self.ids,
                slots: &self.slots,
                offset: offset as u32,
            };
            let out_events = clap_output_events {
                ctx: ptr::from_mut(&mut context).cast(),
                try_push: Some(output_push),
            };
            let data = clap_process {
                steady_time: self.steady_time,
                frames_count: frames as u32,
                transport: &clap_transport,
                audio_inputs: self.inputs.buffers.as_ptr(),
                audio_outputs: self.outputs.buffers.as_mut_ptr(),
                audio_inputs_count: self.inputs.buffers.len() as u32,
                audio_outputs_count: self.outputs.buffers.len() as u32,
                in_events: &in_events,
                out_events: &out_events,
            };
            let status = audio_call(|| plugin_call!(self.instance, process, &data));
            if status.is_none_or(|s| s == CLAP_PROCESS_ERROR) {
                self.outputs.samples.clear(frames);
            } else if matches!(
                status,
                Some(CLAP_PROCESS_SLEEP | CLAP_PROCESS_CONTINUE_IF_NOT_QUIET)
            ) && input_quiet()
                && self.outputs.samples.is_quiet(frames)
            {
                audio_call(|| plugin_call!(self.instance, stop_processing));
                self.started = false;
                self.sleeping = Some((next_frame, transport.tempo_bpm));
            }
        }
        self.steady_time += frames as i64;
        self.outputs.samples.drain_main(audio, offset, frames);
    }
}

impl Drop for ClapProcessor {
    fn drop(&mut self) {
        if self.started {
            audio_call(|| plugin_call!(self.instance, stop_processing));
        }
    }
}

#[cfg(test)]
mod tests;
