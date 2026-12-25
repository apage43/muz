//! VST3 discovery (`moduleinfo.json` and factory descriptors), main-thread
//! lifecycle, state, editor and audio processing over the `vst3` bindings.

use crate::editor::ResizeRequest;
use crate::host::{
    Activation, ActivationConfig, Attachment, HostError, MAX_PORTS, ParamMapping, ParamSlot,
    PluginBlock, PluginController, PluginEvent, PluginProcessor, PortBuffers, bundle_binary,
    check_port_layout, event_capacity, lookup_native, native_index,
};
use crate::midi::PITCH_BEND_MAX;
use crate::state::{MAX_STATE_BYTES, decode_vst3, encode_frame};
use crate::{
    DiscoveredPlugin, EditorError, EditorMode, EditorRect, EditorView, ParamEvent,
    ParentWindowHandle, PluginEditorSession, PluginParamSummary,
};
use muz_types::{DeviceCategory, DeviceSpec, ParamIdx, ParamScale, ParamSpec};
use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_void};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComPtr, ComWrapper, Interface};

const AUDIO_CLASS: &str = "Audio Module Class";
const MAX_PARAMS: i32 = u16::MAX as i32 + 1;
const MAX_QUEUES: usize = 4096;
/// Points a plugin can report per parameter and block; the last stands for more.
const OUTPUT_POINTS: usize = 32;
const MAX_UI_EDITS: usize = 4096;
/// Full range of the tuning note expression in semitones (`0.5` is centred).
const TUNING_SPAN: f64 = 240.0;
/// `IMidiMapping` numbers the host sends: controllers `0..=127`, aftertouch
/// (128, unused) and the pitch wheel.
const MIDI_TARGETS: usize = ControllerNumbers_::kPitchBend as usize + 1;
const MAX_UNITS: i32 = 4096;

// ============================================================================
// Class metadata
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClassRecord {
    cid: [u8; 16],
    sub_categories: Vec<String>,
}

impl ClassRecord {
    fn bundle_id(&self) -> String {
        self.cid.iter().map(|b| format!("{b:02X}")).collect()
    }

    fn is_instrument(&self) -> bool {
        self.sub_categories.iter().any(|c| c == "Instrument")
    }
}

fn parse_cid(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut cid = [0; 16];
    for (i, byte) in cid.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(cid)
}

/// Strips comments and trailing commas, which `moduleinfo.json` permits.
fn relax_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    // Byte position of a comma that has only whitespace and comments after it.
    let mut pending_comma = None;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => {
                while chars.next().is_some_and(|c| c != '\n') {}
                out.push('\n');
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = ' ';
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
                out.push(' ');
            }
            (c, _) if c.is_whitespace() => out.push(c),
            (c, _) => {
                if matches!(c, ']' | '}')
                    && let Some(at) = pending_comma
                {
                    out.remove(at);
                }
                pending_comma = (c == ',').then_some(out.len());
                in_string = c == '"';
                out.push(c);
            }
        }
    }
    out
}

fn moduleinfo_classes(bundle: &Path) -> Option<Vec<ClassRecord>> {
    let contents = bundle.join("Contents");
    let text = [
        contents.join("Resources").join("moduleinfo.json"),
        contents.join("moduleinfo.json"),
    ]
    .iter()
    .find_map(|p| std::fs::read_to_string(p).ok())?;
    let json: serde_json::Value = serde_json::from_str(&relax_json(&text)).ok()?;
    let classes = json.get("Classes")?.as_array()?;
    Some(
        classes
            .iter()
            .filter(|c| c.get("Category").and_then(|v| v.as_str()) == Some(AUDIO_CLASS))
            .filter_map(|c| {
                Some(ClassRecord {
                    cid: parse_cid(c.get("CID")?.as_str()?)?,
                    sub_categories: c
                        .get("Sub Categories")
                        .and_then(|v| v.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|v| Some(v.as_str()?.to_owned()))
                                .collect()
                        })
                        .unwrap_or_default(),
                })
            })
            .collect(),
    )
}

fn fixed_string(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn wide_string(chars: &[u16]) -> String {
    let len = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
    String::from_utf16_lossy(&chars[..len])
}

// ============================================================================
// Module loading
// ============================================================================

/// A loaded factory. Modules stay loaded for the life of the process.
pub(crate) struct Vst3Module {
    factory: ComPtr<IPluginFactory>,
    _library: Option<libloading::Library>,
}

static MODULES: Mutex<BTreeMap<PathBuf, &'static Vst3Module>> = Mutex::new(BTreeMap::new());

impl Vst3Module {
    pub(crate) fn from_factory(
        factory: ComPtr<IPluginFactory>,
        library: Option<libloading::Library>,
    ) -> Self {
        Self {
            factory,
            _library: library,
        }
    }

    fn load(path: &Path) -> Result<&'static Self, HostError> {
        let missing = || HostError::MissingEntryPoint { path: path.into() };
        let binary = bundle_binary(path)
            .and_then(|b| b.canonicalize().ok())
            .ok_or_else(missing)?;
        let mut modules = MODULES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&module) = modules.get(&binary) {
            return Ok(module);
        }
        // SAFETY: loading a plugin runs its initialisers; the entry points have
        // the signatures fixed by the VST3 Linux module contract.
        let module = unsafe {
            use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
            let library = Library::open(Some(&binary), RTLD_NOW | RTLD_LOCAL).map_err(|e| {
                HostError::LibraryLoad {
                    path: binary.clone(),
                    detail: e.to_string(),
                }
            })?;
            // `ModuleEntry` receives the raw `dlopen` handle.
            let handle = library.into_raw();
            let library: libloading::Library = Library::from_raw(handle).into();
            let entry = *library
                .get::<unsafe extern "C" fn(*mut c_void) -> bool>(b"ModuleEntry\0")
                .map_err(|_| missing())?;
            if !entry(handle) {
                return Err(HostError::EntryInitFailed { path: path.into() });
            }
            let get_factory = *library
                .get::<unsafe extern "system" fn() -> *mut IPluginFactory>(b"GetPluginFactory\0")
                .map_err(|_| missing())?;
            let factory = ComPtr::from_raw(get_factory())
                .ok_or_else(|| HostError::MissingFactory { path: path.into() })?;
            Self::from_factory(factory, Some(library))
        };
        let module: &'static Self = Box::leak(Box::new(module));
        modules.insert(binary, module);
        Ok(module)
    }

    pub(crate) fn classes(&self) -> Vec<ClassRecord> {
        let extended = self.factory.cast::<IPluginFactory2>();
        // SAFETY: factory queries with owned, zeroed out-structures.
        unsafe {
            (0..self.factory.countClasses().clamp(0, 4096))
                .filter_map(|i| {
                    if let Some(factory) = &extended {
                        let mut info: PClassInfo2 = std::mem::zeroed();
                        if factory.getClassInfo2(i, &mut info) == kResultOk {
                            return (fixed_string(&info.category) == AUDIO_CLASS).then(|| {
                                ClassRecord {
                                    cid: info.cid.map(|b| b as u8),
                                    sub_categories: fixed_string(&info.subCategories)
                                        .split('|')
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned)
                                        .collect(),
                                }
                            });
                        }
                    }
                    let mut info: PClassInfo = std::mem::zeroed();
                    (self.factory.getClassInfo(i, &mut info) == kResultOk
                        && fixed_string(&info.category) == AUDIO_CLASS)
                        .then(|| ClassRecord {
                            cid: info.cid.map(|b| b as u8),
                            sub_categories: Vec::new(),
                        })
                })
                .collect()
        }
    }

    fn create<I: Interface>(&self, cid: &[u8; 16]) -> Option<ComPtr<I>> {
        let mut object = ptr::null_mut();
        // SAFETY: both identifiers are 16 bytes and outlive the call.
        unsafe {
            let result = self.factory.createInstance(
                cid.as_ptr().cast(),
                I::IID.as_ptr().cast(),
                &mut object,
            );
            if result != kResultOk {
                return None;
            }
            ComPtr::from_raw(object.cast::<I>())
        }
    }
}

// ============================================================================
// Host-side COM objects
// ============================================================================

struct HostApplication;

impl Class for HostApplication {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApplication {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        let Some(name) = (unsafe { name.as_mut() }) else {
            return kInvalidArgument;
        };
        name.fill(0);
        for (slot, unit) in name.iter_mut().zip("mz".encode_utf16()) {
            *slot = unit;
        }
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        _cid: *mut TUID,
        _iid: *mut TUID,
        obj: *mut *mut c_void,
    ) -> tresult {
        if let Some(obj) = unsafe { obj.as_mut() } {
            *obj = ptr::null_mut();
        }
        kNotImplemented
    }
}

#[derive(Default)]
struct ComponentHandler {
    edits: Mutex<Vec<(u32, f64)>>,
    restart_requested: Arc<AtomicBool>,
}

/// `restartComponent` flags that need the component deactivated and activated
/// again: new latency, a new bus layout, a reload, or parameter ids that no
/// longer match the host's slots. Value and title refreshes do not.
const RESTART_FLAGS: int32 = RestartFlags_::kReloadComponent
    | RestartFlags_::kIoChanged
    | RestartFlags_::kLatencyChanged
    | RestartFlags_::kParamIDMappingChanged;

impl Class for ComponentHandler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for ComponentHandler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
        let mut edits = self.edits.lock().unwrap_or_else(|e| e.into_inner());
        if edits.len() < MAX_UI_EDITS {
            edits.push((id, value));
        }
        kResultOk
    }

    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }

    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        if flags & RESTART_FLAGS != 0 {
            self.restart_requested.store(true, Ordering::Release);
        }
        kResultOk
    }
}

/// Growable in-memory `IBStream` used for state transfer.
#[derive(Default)]
struct MemoryStream {
    /// `(contents, cursor)`.
    data: Mutex<(Vec<u8>, usize)>,
}

impl MemoryStream {
    fn with(bytes: &[u8]) -> ComWrapper<Self> {
        ComWrapper::new(Self {
            data: Mutex::new((bytes.to_vec(), 0)),
        })
    }

    fn contents(&self) -> Vec<u8> {
        self.data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }

    fn rewind(&self) {
        self.data.lock().unwrap_or_else(|e| e.into_inner()).1 = 0;
    }
}

impl Class for MemoryStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for MemoryStream {
    unsafe fn read(&self, buffer: *mut c_void, count: int32, read: *mut int32) -> tresult {
        if buffer.is_null() || count < 0 {
            return kInvalidArgument;
        }
        let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let (bytes, cursor) = &mut *data;
        let n = bytes.len().saturating_sub(*cursor).min(count as usize);
        if n > 0 {
            // SAFETY: the caller provides `count >= n` writable bytes.
            unsafe { ptr::copy_nonoverlapping(bytes[*cursor..].as_ptr(), buffer.cast(), n) };
            *cursor += n;
        }
        if let Some(read) = unsafe { read.as_mut() } {
            *read = n as int32;
        }
        kResultOk
    }

    unsafe fn write(&self, buffer: *mut c_void, count: int32, written: *mut int32) -> tresult {
        if buffer.is_null() || count < 0 {
            return kInvalidArgument;
        }
        let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let (bytes, cursor) = &mut *data;
        let n = count as usize;
        let Some(end) = cursor.checked_add(n).filter(|&end| end <= MAX_STATE_BYTES) else {
            return kOutOfMemory;
        };
        if end > bytes.len() {
            bytes.resize(end, 0);
        }
        // SAFETY: the caller provides `count` readable bytes.
        let source = unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), n) };
        bytes[*cursor..end].copy_from_slice(source);
        *cursor = end;
        if let Some(written) = unsafe { written.as_mut() } {
            *written = count;
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        use vst3::Steinberg::IBStream_::IStreamSeekMode_::{kIBSeekCur, kIBSeekEnd, kIBSeekSet};
        let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let base = if mode == kIBSeekSet as int32 {
            0
        } else if mode == kIBSeekCur as int32 {
            data.1 as i64
        } else if mode == kIBSeekEnd as int32 {
            data.0.len() as i64
        } else {
            return kInvalidArgument;
        };
        let Some(target) = base
            .checked_add(pos)
            .filter(|t| (0..=MAX_STATE_BYTES as i64).contains(t))
        else {
            return kInvalidArgument;
        };
        data.1 = target as usize;
        if let Some(result) = unsafe { result.as_mut() } {
            *result = target;
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        let Some(pos) = (unsafe { pos.as_mut() }) else {
            return kInvalidArgument;
        };
        *pos = self.data.lock().unwrap_or_else(|e| e.into_inner()).1 as int64;
        kResultOk
    }
}

struct PlugFrame {
    resize: Arc<ResizeRequest>,
}

impl Class for PlugFrame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for PlugFrame {
    unsafe fn resizeView(&self, _view: *mut IPlugView, size: *mut ViewRect) -> tresult {
        match unsafe { size.as_ref() } {
            Some(size) if self.resize.post(editor_rect(size)) => kResultOk,
            _ => kInvalidArgument,
        }
    }
}

struct QueueData {
    id: ParamID,
    /// Host-side `ParamIdx` for input queues.
    index: usize,
    points: Vec<(int32, f64)>,
}

/// One parameter's automation points. Accessed only during `process`.
struct ValueQueue {
    data: UnsafeCell<QueueData>,
}

// The processor and the plugin use the queue from one thread at a time.
unsafe impl Send for ValueQueue {}
unsafe impl Sync for ValueQueue {}

impl ValueQueue {
    #[allow(clippy::mut_from_ref)]
    fn data(&self) -> &mut QueueData {
        // SAFETY: exclusive by the single-threaded `process` contract, and no
        // reference is held across a plugin call.
        unsafe { &mut *self.data.get() }
    }

    fn add(&self, offset: int32, value: f64) -> int32 {
        let points = &mut self.data().points;
        let full = points.len() == points.capacity();
        match points.last_mut() {
            // Keep the newest value when coincident or out of room.
            Some(last) if full || last.0 == offset => *last = (offset, value),
            _ => points.push((offset, value)),
        }
        points.len() as int32 - 1
    }
}

impl Class for ValueQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ValueQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.data().id
    }

    unsafe fn getPointCount(&self) -> int32 {
        self.data().points.len() as int32
    }

    unsafe fn getPoint(&self, index: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
        let point = usize::try_from(index)
            .ok()
            .and_then(|i| self.data().points.get(i).copied());
        match (point, unsafe { offset.as_mut() }, unsafe { value.as_mut() }) {
            (Some(point), Some(offset), Some(value)) => {
                (*offset, *value) = point;
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn addPoint(&self, offset: int32, value: ParamValue, index: *mut int32) -> tresult {
        let at = self.add(offset, value);
        if let Some(index) = unsafe { index.as_mut() } {
            *index = at;
        }
        kResultOk
    }
}

struct ParameterChanges {
    queues: Box<[ComWrapper<ValueQueue>]>,
    used: UnsafeCell<usize>,
    /// `queue + 1` for each `ParamIdx` written by the host this block.
    by_param: UnsafeCell<Box<[u32]>>,
}

// As for `ValueQueue`.
unsafe impl Send for ParameterChanges {}
unsafe impl Sync for ParameterChanges {}

impl ParameterChanges {
    /// `points` is how many frames of a block each parameter can change on.
    fn new(params: usize, points: usize) -> ComWrapper<Self> {
        let queues = (0..params.min(MAX_QUEUES))
            .map(|_| {
                ComWrapper::new(ValueQueue {
                    data: UnsafeCell::new(QueueData {
                        id: 0,
                        index: 0,
                        points: Vec::with_capacity(points),
                    }),
                })
            })
            .collect();
        ComWrapper::new(Self {
            queues,
            used: UnsafeCell::new(0),
            by_param: UnsafeCell::new(vec![0; params].into_boxed_slice()),
        })
    }

    fn used(&self) -> usize {
        // SAFETY: single-threaded `process` contract.
        unsafe { *self.used.get() }
    }

    fn claim(&self, id: ParamID, index: usize) -> Option<usize> {
        let at = self.used();
        let data = self.queues.get(at)?.data();
        data.id = id;
        data.index = index;
        data.points.clear();
        // SAFETY: as above.
        unsafe { *self.used.get() = at + 1 };
        Some(at)
    }

    fn clear(&self) {
        // SAFETY: as above.
        let by_param = unsafe { &mut *self.by_param.get() };
        for queue in &self.queues[..self.used()] {
            if let Some(slot) = by_param.get_mut(queue.data().index) {
                *slot = 0;
            }
        }
        // SAFETY: as above.
        unsafe { *self.used.get() = 0 };
    }

    /// Host-side insertion in constant time. Returns false when out of queues.
    fn host_add(&self, param: usize, id: ParamID, offset: int32, value: f64) -> bool {
        // SAFETY: as above.
        let by_param = unsafe { &mut *self.by_param.get() };
        let Some(slot) = by_param.get_mut(param) else {
            return false;
        };
        if *slot == 0 {
            let Some(at) = self.claim(id, param) else {
                return false;
            };
            *slot = at as u32 + 1;
        }
        self.queues[*slot as usize - 1].add(offset, value);
        true
    }

    fn queue_pointer(&self, at: usize) -> *mut IParamValueQueue {
        self.queues[at]
            .as_com_ref::<IParamValueQueue>()
            .map_or(ptr::null_mut(), |q| q.as_ptr())
    }
}

impl Class for ParameterChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for ParameterChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        self.used() as int32
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        match usize::try_from(index) {
            Ok(i) if i < self.used() => self.queue_pointer(i),
            _ => ptr::null_mut(),
        }
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut int32,
    ) -> *mut IParamValueQueue {
        let Some(&id) = (unsafe { id.as_ref() }) else {
            return ptr::null_mut();
        };
        let found = (0..self.used()).find(|&i| self.queues[i].data().id == id);
        let Some(at) = found.or_else(|| self.claim(id, usize::MAX)) else {
            return ptr::null_mut();
        };
        if let Some(index) = unsafe { index.as_mut() } {
            *index = at as int32;
        }
        self.queue_pointer(at)
    }
}

struct EventList {
    events: UnsafeCell<Vec<Event>>,
}

// As for `ValueQueue`.
unsafe impl Send for EventList {}
unsafe impl Sync for EventList {}

impl EventList {
    fn new(capacity: usize) -> ComWrapper<Self> {
        ComWrapper::new(Self {
            events: UnsafeCell::new(Vec::with_capacity(capacity)),
        })
    }

    #[allow(clippy::mut_from_ref)]
    fn events(&self) -> &mut Vec<Event> {
        // SAFETY: single-threaded `process` contract.
        unsafe { &mut *self.events.get() }
    }

    fn push(&self, event: Event) -> bool {
        let events = self.events();
        let room = events.len() < events.capacity();
        if room {
            events.push(event);
        }
        room
    }
}

impl Class for EventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for EventList {
    unsafe fn getEventCount(&self) -> int32 {
        self.events().len() as int32
    }

    unsafe fn getEvent(&self, index: int32, event: *mut Event) -> tresult {
        let found = usize::try_from(index)
            .ok()
            .and_then(|i| self.events().get(i).copied());
        match (found, unsafe { event.as_mut() }) {
            (Some(found), Some(event)) => {
                *event = found;
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn addEvent(&self, event: *mut Event) -> tresult {
        match unsafe { event.as_ref() } {
            Some(&event) if self.push(event) => kResultOk,
            _ => kResultFalse,
        }
    }
}

// ============================================================================
// Instance
// ============================================================================

struct Objects {
    component: ComPtr<IComponent>,
    processor: Option<ComPtr<IAudioProcessor>>,
    controller: Option<ComPtr<IEditController>>,
    separate_controller: bool,
    connection: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    handler: ComWrapper<ComponentHandler>,
    _application: ComWrapper<HostApplication>,
}

struct Vst3Instance {
    objects: ManuallyDrop<Objects>,
    active: AtomicBool,
    main_thread: ThreadId,
}

// Calls are partitioned by VST3's threading roles: the controller and editor
// stay on the creating thread and the processor owns the audio calls.
unsafe impl Send for Vst3Instance {}
unsafe impl Sync for Vst3Instance {}

fn unknown_pointer<C: Class, I: Interface>(object: &ComWrapper<C>) -> *mut I {
    object
        .as_com_ref::<I>()
        .map_or(ptr::null_mut(), |r| r.as_ptr())
}

impl Vst3Instance {
    fn create(module: &Vst3Module, cid: &[u8; 16]) -> Result<Self, HostError> {
        let component = module
            .create::<IComponent>(cid)
            .ok_or(HostError::CreateFailed)?;
        let application = ComWrapper::new(HostApplication);
        let context = unknown_pointer::<_, IHostApplication>(&application).cast::<FUnknown>();
        // SAFETY: the host context lives as long as the component.
        if unsafe { component.initialize(context) } != kResultOk {
            return Err(HostError::InitFailed);
        }
        let mut instance = Self {
            objects: ManuallyDrop::new(Objects {
                component,
                processor: None,
                controller: None,
                separate_controller: false,
                connection: None,
                handler: ComWrapper::new(ComponentHandler::default()),
                _application: application,
            }),
            active: AtomicBool::new(false),
            main_thread: thread::current().id(),
        };
        let objects = &mut *instance.objects;
        objects.processor = objects.component.cast::<IAudioProcessor>();
        if objects.processor.is_none() {
            return Err(HostError::CreateFailed);
        }
        objects.controller = objects.component.cast::<IEditController>();
        if objects.controller.is_none() {
            let mut class: TUID = [0; 16];
            // SAFETY: owned out-parameter, then standard initialisation.
            unsafe {
                if objects.component.getControllerClassId(&mut class) == kResultOk
                    && let Some(controller) =
                        module.create::<IEditController>(&class.map(|b| b as u8))
                    && controller.initialize(context) == kResultOk
                {
                    objects.controller = Some(controller);
                    objects.separate_controller = true;
                }
            }
        }
        if let Some(controller) = &objects.controller {
            // SAFETY: every pointer passed stays owned by `objects`.
            unsafe {
                if objects.separate_controller
                    && let Some(a) = objects.component.cast::<IConnectionPoint>()
                    && let Some(b) = controller.cast::<IConnectionPoint>()
                {
                    a.connect(b.as_ptr());
                    b.connect(a.as_ptr());
                    objects.connection = Some((a, b));
                }
                controller.setComponentHandler(unknown_pointer(&objects.handler));
                let stream = MemoryStream::with(&[]);
                if objects.component.getState(unknown_pointer(&stream)) == kResultOk {
                    stream.rewind();
                    controller.setComponentState(unknown_pointer(&stream));
                }
            }
        }
        Ok(instance)
    }

    fn processor(&self) -> &ComPtr<IAudioProcessor> {
        self.objects
            .processor
            .as_ref()
            .expect("checked in `create`")
    }

    fn bus_channels(&self, media: MediaTypes, direction: BusDirections) -> Vec<u32> {
        let (media, direction) = (media as MediaType, direction as BusDirection);
        // SAFETY: bus queries with owned out-structures.
        unsafe {
            let count = self.objects.component.getBusCount(media, direction);
            (0..count.clamp(0, MAX_PORTS as i32 + 1))
                .map(|i| {
                    let mut info: BusInfo = std::mem::zeroed();
                    let ok = self
                        .objects
                        .component
                        .getBusInfo(media, direction, i, &mut info)
                        == kResultOk;
                    if ok {
                        info.channelCount.max(0) as u32
                    } else {
                        0
                    }
                })
                .collect()
        }
    }

    /// `unit id -> "Parent/Child"` below the root unit.
    fn unit_paths(&self) -> BTreeMap<UnitID, String> {
        let mut units = BTreeMap::new();
        let Some(info) = self
            .objects
            .controller
            .as_ref()
            .and_then(|c| c.cast::<IUnitInfo>())
        else {
            return BTreeMap::new();
        };
        // SAFETY: unit queries with owned, zeroed out-structures.
        unsafe {
            for i in 0..info.getUnitCount().clamp(0, MAX_UNITS) {
                let mut unit: UnitInfo = std::mem::zeroed();
                if info.getUnitInfo(i, &mut unit) == kResultOk {
                    units.insert(unit.id, (unit.parentUnitId, wide_string(&unit.name)));
                }
            }
        }
        units
            .keys()
            .map(|&id| {
                let mut names = Vec::new();
                let mut at = id;
                while at != kRootUnitId && names.len() < 32 {
                    let Some((parent, name)) = units.get(&at) else {
                        break;
                    };
                    names.push(name.as_str());
                    at = *parent;
                }
                names.reverse();
                (id, names.join("/"))
            })
            .collect()
    }

    /// Parameters receiving MIDI controllers on channel 1, by controller
    /// number, as `(parameter id, input queue index)`, and the number of
    /// queue indices needed. Main thread only.
    fn midi_targets(&self, ids: &[(u32, u16)], params: usize) -> (MidiTargets, usize) {
        let mut targets: MidiTargets = Box::new([None; MIDI_TARGETS]);
        // Mapped parameters absent from the list get queue indices of their own.
        let mut unlisted: Vec<u32> = Vec::new();
        if let Some(mapping) = self
            .objects
            .controller
            .as_ref()
            .and_then(|c| c.cast::<IMidiMapping>())
        {
            for (number, target) in targets.iter_mut().enumerate() {
                let mut id = kNoParamId;
                // SAFETY: main-thread mapping query with an owned out-parameter.
                let result =
                    unsafe { mapping.getMidiControllerAssignment(0, 0, number as i16, &mut id) };
                if result != kResultOk || id == kNoParamId {
                    continue;
                }
                let index = match lookup_native(ids, id) {
                    Some(param) => usize::from(param.0),
                    None => {
                        let at = unlisted.iter().position(|&u| u == id).unwrap_or_else(|| {
                            unlisted.push(id);
                            unlisted.len() - 1
                        });
                        params + at
                    }
                };
                *target = Some((id, index));
            }
        }
        (targets, params + unlisted.len())
    }

    fn params(&self) -> (Vec<ParamSpec>, Vec<ParamSlot>, Vec<PluginParamSummary>) {
        let mut specs = Vec::new();
        let mut slots = Vec::new();
        let mut summaries = Vec::new();
        let Some(controller) = &self.objects.controller else {
            return (specs, slots, summaries);
        };
        let units = self.unit_paths();
        // SAFETY: parameter queries with owned, zeroed out-structures.
        unsafe {
            for i in 0..controller.getParameterCount().clamp(0, MAX_PARAMS) {
                let mut info: ParameterInfo = std::mem::zeroed();
                let ok = controller.getParameterInfo(i, &mut info) == kResultOk;
                let flag = |bit: u32| ok && info.flags as u32 & bit != 0;
                let steps = info.stepCount.clamp(0, i32::from(u16::MAX) - 1) as u32;
                let slot = ParamSlot {
                    native_id: info.id,
                    cookie: 0,
                    min: 0.0,
                    max: 1.0,
                    mapping: if steps == 0 {
                        ParamMapping::Plain
                    } else {
                        ParamMapping::NormalizedSteps(steps)
                    },
                    writable: ok && !flag(ParameterInfo_::ParameterFlags_::kIsReadOnly as u32),
                    per_voice: false,
                };
                if ok {
                    summaries.push(PluginParamSummary {
                        id: info.id,
                        name: wide_string(&info.title),
                        module: units.get(&info.unitId).cloned().unwrap_or_default(),
                        min: 0.0,
                        max: 1.0,
                        default: info.defaultNormalizedValue,
                        is_stepped: steps > 0,
                    });
                }
                // A failed query still occupies its index.
                specs.push(ParamSpec {
                    domain: Default::default(),
                    index: ParamIdx(i as u16),
                    id: info.id.to_string(),
                    label: wide_string(&info.title),
                    scale: match steps {
                        0 => ParamScale::Linear { min: 0.0, max: 1.0 },
                        1 => ParamScale::Boolean,
                        n => ParamScale::Stepped {
                            steps: n as u16 + 1,
                        },
                    },
                    default_value: slot.from_native(info.defaultNormalizedValue),
                    automatable: flag(ParameterInfo_::ParameterFlags_::kCanAutomate as u32),
                    per_voice: false,
                });
                slots.push(slot);
            }
        }
        (specs, slots, summaries)
    }
}

impl Drop for Vst3Instance {
    fn drop(&mut self) {
        // Termination is a main-thread call; off it, the objects are leaked.
        if thread::current().id() != self.main_thread {
            return;
        }
        // SAFETY: teardown in the reverse of creation order, exactly once.
        unsafe {
            let objects = &*self.objects;
            if self.active.swap(false, Ordering::AcqRel) {
                objects.component.setActive(0);
            }
            if let Some((a, b)) = &objects.connection {
                a.disconnect(b.as_ptr());
                b.disconnect(a.as_ptr());
            }
            if let Some(controller) = &objects.controller {
                controller.setComponentHandler(ptr::null_mut());
                if objects.separate_controller {
                    controller.terminate();
                }
            }
            objects.component.terminate();
            ManuallyDrop::drop(&mut self.objects);
        }
    }
}

fn device_spec(
    class: &ClassRecord,
    inputs: &[u32],
    outputs: &[u32],
    params: Vec<ParamSpec>,
) -> DeviceSpec {
    let channels = |ports: &[u32], i: usize| ports.get(i).map_or(0, |&c| c.min(255) as u8);
    DeviceSpec {
        type_id: format!("vst3:{}", class.bundle_id()),
        category: DeviceCategory::ExternalPlugin,
        audio_in_channels: channels(inputs, 0),
        audio_out_channels: channels(outputs, 0),
        sidechain_in_channels: channels(inputs, 1),
        params,
        supports_exact_checkpoint: false,
    }
}

fn instance_spec(
    instance: &Vst3Instance,
    class: &ClassRecord,
) -> (DeviceSpec, Vec<ParamSlot>, Vec<PluginParamSummary>) {
    let inputs = instance.bus_channels(MediaTypes_::kAudio, BusDirections_::kInput);
    let outputs = instance.bus_channels(MediaTypes_::kAudio, BusDirections_::kOutput);
    let (params, slots, summaries) = instance.params();
    (
        device_spec(class, &inputs, &outputs, params),
        slots,
        summaries,
    )
}

pub(crate) fn scan_classes(
    module: Option<&Vst3Module>,
    classes: &[ClassRecord],
    path: &str,
) -> Vec<DiscoveredPlugin> {
    classes
        .iter()
        .map(|class| {
            let spec = module
                .and_then(|m| Vst3Instance::create(m, &class.cid).ok())
                .map(|instance| instance_spec(&instance, class).0)
                .unwrap_or_else(|| {
                    let inputs: &[u32] = if class.is_instrument() { &[] } else { &[2] };
                    device_spec(class, inputs, &[2], Vec::new())
                });
            DiscoveredPlugin {
                bundle_id: class.bundle_id(),
                path: path.to_owned(),
                spec,
            }
        })
        .collect()
}

pub(crate) fn scan_vst3(path: &Path) -> Vec<DiscoveredPlugin> {
    let Some(name) = path.to_str() else {
        return Vec::new();
    };
    let described = moduleinfo_classes(path);
    let module = Vst3Module::load(path).ok();
    let classes = match described {
        Some(classes) => classes,
        None => module.map(Vst3Module::classes).unwrap_or_default(),
    };
    scan_classes(module, &classes, name)
}

/// The class id of the first audio effect or instrument in a bundle.
pub(crate) fn first_class_id(path: &Path) -> Result<Option<String>, HostError> {
    Ok(Vst3Module::load(path)?
        .classes()
        .first()
        .map(ClassRecord::bundle_id))
}

// ============================================================================
// Controller (main thread)
// ============================================================================

pub struct Vst3Controller {
    instance: Arc<Vst3Instance>,
    spec: DeviceSpec,
    slots: Arc<[ParamSlot]>,
    ids: Box<[(u32, u16)]>,
    summaries: Vec<PluginParamSummary>,
    attached: Arc<AtomicBool>,
}

impl Vst3Controller {
    /// Creates and initialises a plugin; the calling thread becomes its main
    /// thread. `bundle_id` is the 32-digit hexadecimal class id.
    pub fn load(path: &Path, bundle_id: &str) -> Result<Self, HostError> {
        Self::from_module(Vst3Module::load(path)?, bundle_id)
    }

    pub(crate) fn from_module(module: &Vst3Module, bundle_id: &str) -> Result<Self, HostError> {
        let not_found = || HostError::PluginNotFound {
            bundle_id: bundle_id.to_owned(),
        };
        let cid = parse_cid(bundle_id).ok_or_else(not_found)?;
        let class = module
            .classes()
            .into_iter()
            .find(|c| c.cid == cid)
            .ok_or_else(not_found)?;
        let instance = Vst3Instance::create(module, &cid)?;
        let (spec, slots, summaries) = instance_spec(&instance, &class);
        Ok(Self {
            instance: Arc::new(instance),
            spec,
            ids: native_index(&slots),
            slots: slots.into(),
            summaries,
            attached: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether the plugin asked to be reactivated since the last activation.
    pub fn restart_requested(&self) -> bool {
        self.instance
            .objects
            .handler
            .restart_requested
            .load(Ordering::Acquire)
    }
}

impl PluginController for Vst3Controller {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }

    fn param_slots(&self) -> Arc<[ParamSlot]> {
        self.slots.clone()
    }

    fn activate(&mut self, config: ActivationConfig) -> Result<Activation, HostError> {
        let config = config.validate()?;
        let instance = &self.instance;
        if instance.active.load(Ordering::Acquire) {
            return Err(HostError::AlreadyActive);
        }
        let component = &instance.objects.component;
        let processor = instance.processor();
        let audio = MediaTypes_::kAudio as MediaType;
        let input = BusDirections_::kInput as BusDirection;
        let output = BusDirections_::kOutput as BusDirection;
        let sample32 = SymbolicSampleSizes_::kSample32 as int32;
        for direction in [BusDirections_::kInput, BusDirections_::kOutput] {
            check_port_layout(&instance.bus_channels(MediaTypes_::kAudio, direction))?;
        }
        // SAFETY: configuration calls on the main thread while inactive, with
        // owned in/out storage.
        let latency_frames = unsafe {
            if processor.canProcessSampleSize(sample32) != kResultOk {
                return Err(HostError::ActivateFailed);
            }
            let arrangements = |direction| {
                let count = component.getBusCount(audio, direction);
                let mut list: Vec<SpeakerArrangement> = (0..count.clamp(0, MAX_PORTS as i32 + 1))
                    .map(|i| {
                        let mut arrangement = 0;
                        processor.getBusArrangement(direction, i, &mut arrangement);
                        arrangement
                    })
                    .collect();
                if let Some(main) = list.first_mut() {
                    *main = SpeakerArr::kStereo;
                }
                list
            };
            let mut inputs = arrangements(input);
            let mut outputs = arrangements(output);
            // A refusal leaves the plugin's own layout, which is re-queried.
            processor.setBusArrangements(
                inputs.as_mut_ptr(),
                inputs.len() as int32,
                outputs.as_mut_ptr(),
                outputs.len() as int32,
            );
            for i in 0..inputs.len() {
                component.activateBus(audio, input, i as int32, u8::from(i < 2));
            }
            for i in 0..outputs.len() {
                component.activateBus(audio, output, i as int32, u8::from(i == 0));
            }
            let events = MediaTypes_::kEvent as MediaType;
            if component.getBusCount(events, input) > 0 {
                component.activateBus(events, input, 0, 1);
            }
            let mut setup = ProcessSetup {
                processMode: if config.offline {
                    ProcessModes_::kOffline as int32
                } else {
                    ProcessModes_::kRealtime as int32
                },
                symbolicSampleSize: sample32,
                maxSamplesPerBlock: config.max_block_frames as int32,
                sampleRate: f64::from(config.sample_rate),
            };
            if processor.setupProcessing(&mut setup) != kResultOk {
                return Err(HostError::ActivateFailed);
            }
            let result = component.setActive(1);
            if result != kResultOk && result != kNotImplemented {
                return Err(HostError::ActivateFailed);
            }
            instance.active.store(true, Ordering::Release);
            processor.getLatencySamples()
        };
        instance
            .objects
            .handler
            .restart_requested
            .store(false, Ordering::Release);
        let max = config.max_block_frames as usize;
        let (midi, queues) = instance.midi_targets(&self.ids, self.slots.len());
        let bend_by_expression = midi[ControllerNumbers_::kPitchBend as usize].is_none();
        let (attachment, attached) = Attachment::new();
        self.attached = attached;
        let processor = Vst3Processor {
            inputs: BusPorts::new(
                &instance.bus_channels(MediaTypes_::kAudio, BusDirections_::kInput),
                max,
            ),
            outputs: BusPorts::new(
                &instance.bus_channels(MediaTypes_::kAudio, BusDirections_::kOutput),
                max,
            ),
            // The host adds points in frame order, so one a frame loses none.
            input_changes: ParameterChanges::new(queues, max),
            midi,
            output_changes: ParameterChanges::new(self.slots.len(), OUTPUT_POINTS),
            events: EventList::new(event_capacity(config.max_block_frames)),
            slots: self.slots.clone(),
            ids: self.ids.clone(),
            offline: config.offline,
            started: false,
            instance: instance.clone(),
            _attachment: attachment,
        };
        Ok(Activation {
            processor: Box::new(processor),
            latency_frames,
            bend_by_expression,
        })
    }

    fn processor_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }

    fn restart_signal(&self) -> Option<Arc<AtomicBool>> {
        Some(self.instance.objects.handler.restart_requested.clone())
    }

    fn deactivate(&mut self) -> Result<(), HostError> {
        if self.processor_attached() {
            return Err(HostError::KernelAttached);
        }
        if !self.instance.active.swap(false, Ordering::AcqRel) {
            return Err(HostError::NotActive);
        }
        // SAFETY: main-thread deactivation with no live processor.
        unsafe { self.instance.objects.component.setActive(0) };
        Ok(())
    }

    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        let objects = &self.instance.objects;
        let component = MemoryStream::with(&[]);
        // SAFETY: streams outlive the calls.
        if unsafe { objects.component.getState(unknown_pointer(&component)) } != kResultOk {
            return Err(HostError::StateFailed);
        }
        let controller = MemoryStream::with(&[]);
        let saved = objects
            .controller
            .as_ref()
            .is_some_and(|c| unsafe { c.getState(unknown_pointer(&controller)) == kResultOk });
        let controller = if saved {
            controller.contents()
        } else {
            Vec::new()
        };
        Ok(encode_frame(&component.contents(), &controller))
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), HostError> {
        let state = decode_vst3(state)?;
        let objects = &self.instance.objects;
        let stream = MemoryStream::with(&state.component);
        // SAFETY: streams outlive the calls.
        unsafe {
            if objects.component.setState(unknown_pointer(&stream)) != kResultOk {
                return Err(HostError::StateFailed);
            }
            if let Some(edit) = &objects.controller {
                stream.rewind();
                edit.setComponentState(unknown_pointer(&stream));
                if let Some(controller) = &state.controller {
                    let stream = MemoryStream::with(controller);
                    edit.setState(unknown_pointer(&stream));
                }
            }
        }
        if !self.instance.active.load(Ordering::Acquire) {
            let (params, slots, summaries) = self.instance.params();
            self.spec.params = params;
            self.ids = native_index(&slots);
            self.slots = slots.into();
            self.summaries = summaries;
        }
        Ok(())
    }

    fn current_values(&mut self) -> Vec<(ParamIdx, f32)> {
        let Some(controller) = &self.instance.objects.controller else {
            return Vec::new();
        };
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                // SAFETY: main-thread controller query.
                let value = unsafe { controller.getParamNormalized(slot.native_id) };
                (0.0..=1.0)
                    .contains(&value)
                    .then(|| (ParamIdx(i as u16), slot.from_native(value)))
            })
            .collect()
    }

    fn unheard_lanes(&self) -> Vec<u16> {
        // VST3 has no pressure expression.
        vec![7]
    }

    fn param_summaries(&self) -> Vec<PluginParamSummary> {
        self.summaries.clone()
    }

    fn open_editor(
        &mut self,
        parent: ParentWindowHandle,
    ) -> Result<PluginEditorSession, HostError> {
        let controller = self
            .instance
            .objects
            .controller
            .as_ref()
            .ok_or(EditorError::NoGui)?;
        // SAFETY: `createView` returns an owned reference or null.
        let view = unsafe { ComPtr::from_raw(controller.createView(ViewType::kEditor)) }
            .ok_or(EditorError::NoGui)?;
        let resize = Arc::new(ResizeRequest::default());
        let view = Vst3EditorView {
            view: Some(view),
            frame: ComWrapper::new(PlugFrame {
                resize: resize.clone(),
            }),
            resize,
            attached: false,
            _instance: self.instance.clone(),
        };
        Ok(PluginEditorSession::open(Box::new(view), parent)?)
    }

    fn notify_param(&mut self, slot: &ParamSlot, native: f64) {
        if let Some(controller) = &self.instance.objects.controller {
            // SAFETY: main-thread controller call.
            unsafe { controller.setParamNormalized(slot.native_id, native) };
        }
    }

    fn idle(&mut self, ui_edit: &mut dyn FnMut(ParamEvent)) {
        let edits = std::mem::take(
            &mut *self
                .instance
                .objects
                .handler
                .edits
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for (id, value) in edits {
            if let Some(param) = lookup_native(&self.ids, id) {
                ui_edit(ParamEvent {
                    param,
                    value: self.slots[usize::from(param.0)].from_native(value),
                    sample_offset: 0,
                });
            }
        }
    }
}

// ============================================================================
// Editor
// ============================================================================

fn editor_rect(rect: &ViewRect) -> EditorRect {
    EditorRect {
        width: rect.right.saturating_sub(rect.left).max(0) as u32,
        height: rect.bottom.saturating_sub(rect.top).max(0) as u32,
    }
}

fn view_rect(rect: EditorRect) -> ViewRect {
    ViewRect {
        left: 0,
        top: 0,
        right: rect.width.min(i32::MAX as u32) as i32,
        bottom: rect.height.min(i32::MAX as u32) as i32,
    }
}

fn platform_type(parent: ParentWindowHandle) -> (*mut c_void, FIDString) {
    match parent {
        ParentWindowHandle::Standalone => unreachable!("VST3 views only embed"),
        ParentWindowHandle::X11Window(id) => {
            (id as usize as *mut c_void, kPlatformTypeX11EmbedWindowID)
        }
        ParentWindowHandle::WaylandSurface(surface) => {
            (surface as *mut c_void, kPlatformTypeWaylandSurfaceID)
        }
    }
}

struct Vst3EditorView {
    view: Option<ComPtr<IPlugView>>,
    frame: ComWrapper<PlugFrame>,
    resize: Arc<ResizeRequest>,
    attached: bool,
    // Declared after the view so the plugin outlives it.
    _instance: Arc<Vst3Instance>,
}

impl EditorView for Vst3EditorView {
    fn supports(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> bool {
        // `IPlugView` only embeds.
        mode == EditorMode::Embedded
            && self.view.as_ref().is_some_and(|view| {
                // SAFETY: main-thread view call.
                unsafe { view.isPlatformTypeSupported(platform_type(parent).1) == kResultOk }
            })
    }

    fn create(&mut self, _: ParentWindowHandle, _: EditorMode) -> Result<(), EditorError> {
        let view = self.view.as_ref().ok_or(EditorError::CreateFailed)?;
        // SAFETY: the frame outlives the view.
        unsafe { view.setFrame(unknown_pointer(&self.frame)) };
        Ok(())
    }

    fn size(&mut self) -> Option<EditorRect> {
        let mut rect = view_rect(EditorRect::default());
        // SAFETY: owned out-parameter.
        let ok = unsafe { self.view.as_ref()?.getSize(&mut rect) == kResultOk };
        ok.then(|| editor_rect(&rect))
    }

    fn attach(&mut self, parent: ParentWindowHandle, _: EditorMode) -> Result<(), EditorError> {
        let view = self.view.as_ref().ok_or(EditorError::AttachFailed)?;
        let (handle, kind) = platform_type(parent);
        // SAFETY: the caller guarantees the parent handle is live.
        self.attached = unsafe { view.attached(handle, kind) == kResultOk };
        self.attached.then_some(()).ok_or(EditorError::AttachFailed)
    }

    fn show(&mut self) -> Result<(), EditorError> {
        Ok(())
    }

    fn resize(&mut self, rect: EditorRect) -> Result<EditorRect, EditorError> {
        let view = self.view.as_ref().ok_or(EditorError::ResizeRejected)?;
        let mut target = view_rect(rect);
        // SAFETY: owned in/out parameter.
        unsafe {
            if view.canResize() != kResultOk {
                return self
                    .size()
                    .filter(|&current| current == rect)
                    .ok_or(EditorError::NotResizable);
            }
            view.checkSizeConstraint(&mut target);
            if view.onSize(&mut target) != kResultOk {
                return Err(EditorError::ResizeRejected);
            }
        }
        Ok(editor_rect(&target))
    }

    fn take_resize_request(&mut self) -> Option<EditorRect> {
        self.resize.take()
    }

    fn apply_resize_request(&mut self, rect: EditorRect) -> Result<EditorRect, EditorError> {
        let view = self.view.as_ref().ok_or(EditorError::ResizeRejected)?;
        let mut target = view_rect(rect);
        // SAFETY: owned in/out parameter.
        let ok = unsafe { view.onSize(&mut target) == kResultOk };
        ok.then_some(rect).ok_or(EditorError::ResizeRejected)
    }

    fn destroy(&mut self) {
        if let Some(view) = self.view.take() {
            // SAFETY: detach once, then release the view.
            unsafe {
                if std::mem::take(&mut self.attached) {
                    view.removed();
                }
                view.setFrame(ptr::null_mut());
            }
        }
    }
}

// ============================================================================
// Processor (audio thread)
// ============================================================================

struct BusPorts {
    buses: Box<[AudioBusBuffers]>,
    samples: PortBuffers,
}

// `buses` only points into `samples`.
unsafe impl Send for BusPorts {}

impl BusPorts {
    fn new(channels: &[u32], max_frames: usize) -> Self {
        let mut samples = PortBuffers::new(channels, max_frames);
        let buses = (0..samples.port_count())
            .map(|port| AudioBusBuffers {
                numChannels: samples.channel_count(port) as int32,
                silenceFlags: 0,
                __field0: AudioBusBuffers__type0 {
                    channelBuffers32: samples.channel_pointers(port),
                },
            })
            .collect();
        Self { buses, samples }
    }
}

type MidiTargets = Box<[Option<(u32, usize)>; MIDI_TARGETS]>;

struct Vst3Processor {
    midi: MidiTargets,
    inputs: BusPorts,
    outputs: BusPorts,
    input_changes: ComWrapper<ParameterChanges>,
    output_changes: ComWrapper<ParameterChanges>,
    events: ComWrapper<EventList>,
    slots: Arc<[ParamSlot]>,
    ids: Box<[(u32, u16)]>,
    offline: bool,
    started: bool,
    instance: Arc<Vst3Instance>,
    // Must stay last: releases the controller only after `instance`.
    _attachment: Attachment,
}

impl Vst3Processor {
    /// VST3 takes MIDI controllers as changes to their mapped parameters;
    /// unmapped ones have no destination.
    /// Returns false when there was no room for it.
    fn send_midi(&mut self, offset: u32, number: usize, value: f64) -> bool {
        match self.midi.get(number) {
            Some(&Some((id, index))) => {
                self.input_changes
                    .host_add(index, id, offset as int32, value)
            }
            _ => true,
        }
    }

    /// Returns false when there was no room for the event.
    fn translate(&mut self, offset: u32, beat: f64, event: PluginEvent) -> bool {
        let note_event = |kind: u32, body: Event__type0| Event {
            busIndex: 0,
            sampleOffset: offset as int32,
            ppqPosition: beat,
            flags: 0,
            r#type: kind as u16,
            __field0: body,
        };
        match event {
            PluginEvent::Param {
                param,
                native_id,
                value,
                note: None,
                ..
            } => {
                self.input_changes
                    .host_add(usize::from(param.0), native_id, offset as int32, value)
            }
            // Per-voice parameters are never advertised for VST3.
            PluginEvent::Param { .. } => true,
            PluginEvent::ControlChange { controller, value } => {
                self.send_midi(offset, usize::from(controller), f64::from(value) / 127.0)
            }
            PluginEvent::PitchBend { value } => self.send_midi(
                offset,
                ControllerNumbers_::kPitchBend as usize,
                f64::from(value.min(PITCH_BEND_MAX)) / f64::from(PITCH_BEND_MAX),
            ),
            PluginEvent::NoteOn {
                note,
                velocity,
                tuning_semitones,
            } => self.events.push(note_event(
                Event_::EventTypes_::kNoteOnEvent,
                Event__type0 {
                    noteOn: NoteOnEvent {
                        channel: 0,
                        pitch: note.key,
                        tuning: tuning_semitones * 100.0,
                        velocity: velocity.max(1.0 / 127.0),
                        length: 0,
                        noteId: note.note_id,
                    },
                },
            )),
            PluginEvent::NoteOff { note, velocity } => self.events.push(note_event(
                Event_::EventTypes_::kNoteOffEvent,
                Event__type0 {
                    noteOff: NoteOffEvent {
                        channel: 0,
                        pitch: note.key,
                        velocity,
                        noteId: note.note_id,
                        tuning: 0.0,
                    },
                },
            )),
            PluginEvent::NoteTuning {
                note,
                semitones_from_onset,
                ..
            } => {
                // Relative to the note-on, whose own detune the plugin keeps.
                self.events.push(note_event(
                    Event_::EventTypes_::kNoteExpressionValueEvent,
                    Event__type0 {
                        noteExpressionValue: NoteExpressionValueEvent {
                            typeId: NoteExpressionTypeIDs_::kTuningTypeID,
                            noteId: note.note_id,
                            value: (0.5 + f64::from(semitones_from_onset) / TUNING_SPAN)
                                .clamp(0.0, 1.0),
                        },
                    },
                ))
            }
            PluginEvent::NoteExpression { note, kind, value } => {
                use crate::host::NoteExpressionKind;
                let (type_id, norm) = match kind {
                    NoteExpressionKind::Volume => (
                        NoteExpressionTypeIDs_::kVolumeTypeID,
                        (value / 4.0).clamp(0.0, 1.0),
                    ),
                    NoteExpressionKind::Pan => {
                        (NoteExpressionTypeIDs_::kPanTypeID, value.clamp(0.0, 1.0))
                    }
                    NoteExpressionKind::Vibrato => (
                        NoteExpressionTypeIDs_::kVibratoTypeID,
                        value.clamp(0.0, 1.0),
                    ),
                    NoteExpressionKind::Expression => (
                        NoteExpressionTypeIDs_::kExpressionTypeID,
                        value.clamp(0.0, 1.0),
                    ),
                    NoteExpressionKind::Brightness => (
                        NoteExpressionTypeIDs_::kBrightnessTypeID,
                        value.clamp(0.0, 1.0),
                    ),
                    NoteExpressionKind::Pressure => return true,
                };
                self.events.push(note_event(
                    Event_::EventTypes_::kNoteExpressionValueEvent,
                    Event__type0 {
                        noteExpressionValue: NoteExpressionValueEvent {
                            typeId: type_id,
                            noteId: note.note_id,
                            value: norm,
                        },
                    },
                ))
            }
        }
    }
}

impl PluginProcessor for Vst3Processor {
    fn reset(&mut self) {
        // VST3 flushes voices and tails by cycling the processing state; the
        // next block restarts it.
        if std::mem::take(&mut self.started) {
            // SAFETY: audio-thread call on an active processor.
            unsafe { self.instance.processor().setProcessing(0) };
        }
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
        if !self.started {
            // `kNotImplemented` is a normal answer, so the result is ignored.
            // SAFETY: audio-thread call on an active processor.
            unsafe { self.instance.processor().setProcessing(1) };
            self.started = true;
        }

        self.inputs.samples.clear(frames);
        self.outputs.samples.clear(frames);
        self.inputs.samples.fill(0, audio.inputs, offset, frames);
        self.inputs.samples.fill(1, audio.sidechain, offset, frames);
        for bus in self.inputs.buses.iter_mut().chain(&mut self.outputs.buses) {
            bus.silenceFlags = 0;
        }

        self.input_changes.clear();
        self.output_changes.clear();
        self.events.events().clear();
        let beats_per_frame = transport.tempo_bpm / 60.0 / f64::from(transport.sample_rate.max(1));
        for event in events {
            let beat = transport.start_beat + beats_per_frame * f64::from(event.offset);
            if !self.translate(event.offset, beat, event.event) {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        }

        use ProcessContext_::StatesAndFlags_ as Flags;
        // SAFETY: `ProcessContext` is plain data for which zero is valid.
        let mut context: ProcessContext = unsafe { std::mem::zeroed() };
        context.state = Flags::kPlaying
            | Flags::kTempoValid
            | Flags::kProjectTimeMusicValid
            | Flags::kContTimeValid;
        context.sampleRate = f64::from(transport.sample_rate);
        context.projectTimeSamples = transport.start_frame as i64;
        context.continousTimeSamples = transport.start_frame as i64;
        context.projectTimeMusic = transport.start_beat;
        context.tempo = transport.tempo_bpm;

        let mut data = ProcessData {
            processMode: if self.offline {
                ProcessModes_::kOffline as int32
            } else {
                ProcessModes_::kRealtime as int32
            },
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
            numSamples: frames as int32,
            numInputs: self.inputs.buses.len() as int32,
            numOutputs: self.outputs.buses.len() as int32,
            inputs: self.inputs.buses.as_mut_ptr(),
            outputs: self.outputs.buses.as_mut_ptr(),
            inputParameterChanges: unknown_pointer(&self.input_changes),
            outputParameterChanges: unknown_pointer(&self.output_changes),
            inputEvents: unknown_pointer(&self.events),
            outputEvents: ptr::null_mut(),
            processContext: &mut context,
        };
        // SAFETY: every pointer in `data` is owned by `self` or this frame.
        if unsafe { self.instance.processor().process(&mut data) } != kResultOk {
            self.outputs.samples.clear(frames);
        }

        for queue in &self.output_changes.queues[..self.output_changes.used()] {
            let data = queue.data();
            if let (Some(&(at, value)), Some(param)) =
                (data.points.last(), lookup_native(&self.ids, data.id))
            {
                // A full queue only drops a UI notification.
                let _ = feedback.push(ParamEvent {
                    param,
                    value: self.slots[usize::from(param.0)].from_native(value),
                    sample_offset: (offset as u32).saturating_add(at.max(0) as u32),
                });
            }
        }
        self.outputs.samples.drain_main(audio, offset, frames);
    }
}

impl Drop for Vst3Processor {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests;
