//! Drives the real CLAP FFI paths against an in-process plugin, with a fake GUI
//! vtable so no display connection is ever opened.

use super::*;
use crate::host::MainThreadHost;
use crate::test_alloc::heap_ops_during;
use crate::{HostedPluginKernel, PluginDeviceOptions, PluginError};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{DefId, GestureEvent, GestureKind, NodeId, ScoreTick, TransportSlice};
use std::cell::RefCell;

thread_local! {
    static STATUS: Cell<i32> = const { Cell::new(clap_sys::process::CLAP_PROCESS_CONTINUE) };
    static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static QUIET: Cell<bool> = const { Cell::new(false) };
    /// `Some(hard_realtime)` exposes `clap.render`.
    static RENDER: Cell<Option<bool>> = const { Cell::new(None) };
    /// Non-zero exposes one note input port with these dialects.
    static DIALECTS: Cell<u32> = const { Cell::new(0) };
    /// What the plugin reports through `clap.latency`.
    static LATENCY_FRAMES: Cell<u32> = const { Cell::new(64) };
    /// Whether `activate` announces its latency through `latency.changed`.
    static ANNOUNCE_LATENCY: Cell<bool> = const { Cell::new(false) };
}

fn log(line: impl FnOnce() -> String) {
    if !QUIET.get() {
        LOG.with_borrow_mut(|l| l.push(line()));
    }
}

fn take_log() -> Vec<String> {
    LOG.with_borrow_mut(std::mem::take)
}

struct Fake {
    plugin: clap_plugin,
    host: *const clap_host,
    values: [f64; 3],
}

unsafe fn fake<'a>(plugin: *const clap_plugin) -> &'a mut Fake {
    unsafe { &mut *(*plugin).plugin_data.cast::<Fake>() }
}

struct Features([*const c_char; 2]);
unsafe impl Sync for Features {}
static FEATURES: Features = Features([c"instrument".as_ptr(), ptr::null()]);

static DESCRIPTOR: clap_plugin_descriptor = clap_plugin_descriptor {
    clap_version: CLAP_VERSION,
    id: c"test.gain".as_ptr(),
    name: c"Gain".as_ptr(),
    vendor: c"test".as_ptr(),
    url: c"".as_ptr(),
    manual_url: c"".as_ptr(),
    support_url: c"".as_ptr(),
    version: c"1".as_ptr(),
    description: c"".as_ptr(),
    features: FEATURES.0.as_ptr(),
};

unsafe extern "C" fn init(plugin: *const clap_plugin) -> bool {
    let host = unsafe { fake(plugin) }.host;
    let check = unsafe {
        (*host).get_extension.unwrap()(host, CLAP_EXT_THREAD_CHECK.as_ptr())
            .cast::<clap_host_thread_check>()
    };
    let main = unsafe { (*check).is_main_thread.unwrap()(host) };
    log(|| format!("init main={main}"));
    true
}
unsafe extern "C" fn destroy(plugin: *const clap_plugin) {
    log(|| "destroy".into());
    drop(unsafe { Box::from_raw((*plugin).plugin_data.cast::<Fake>()) });
}
unsafe extern "C" fn activate(plugin: *const clap_plugin, rate: f64, min: u32, max: u32) -> bool {
    log(|| format!("activate {rate} {min} {max}"));
    if ANNOUNCE_LATENCY.get() {
        let host = unsafe { fake(plugin) }.host;
        let latency = unsafe {
            &*(*host).get_extension.unwrap()(host, CLAP_EXT_LATENCY.as_ptr())
                .cast::<clap_host_latency>()
        };
        // Legal during activation: the host reads the latency afterwards.
        unsafe { latency.changed.unwrap()(host) };
    }
    true
}
unsafe extern "C" fn deactivate(_: *const clap_plugin) {
    log(|| "deactivate".into());
}
unsafe extern "C" fn start_processing(plugin: *const clap_plugin) -> bool {
    let host = unsafe { fake(plugin) }.host;
    let audio = unsafe { host_is_audio_thread(host) };
    log(|| format!("start audio={audio}"));
    true
}
unsafe extern "C" fn stop_processing(_: *const clap_plugin) {
    log(|| "stop".into());
}
unsafe extern "C" fn reset(_: *const clap_plugin) {
    log(|| "reset".into());
}
unsafe extern "C" fn on_main_thread(_: *const clap_plugin) {
    log(|| "on_main_thread".into());
}

unsafe extern "C" fn process(plugin: *const clap_plugin, data: *const clap_process) -> i32 {
    let fake = unsafe { fake(plugin) };
    let data = unsafe { &*data };
    let events = unsafe { &*data.in_events };
    for i in 0..unsafe { events.size.unwrap()(events) } {
        let head = unsafe { events.get.unwrap()(events, i) };
        let (time, kind) = unsafe { ((*head).time, (*head).type_) };
        match kind {
            CLAP_EVENT_PARAM_VALUE => {
                let e = unsafe { *head.cast::<clap_event_param_value>() };
                let index = [100, 7, 42].iter().position(|&id| id == e.param_id);
                fake.values[index.unwrap()] = e.value;
                assert_eq!(e.cookie as usize, index.unwrap() + 1);
                log(|| format!("{time} param {} {}", e.param_id, e.value));
            }
            CLAP_EVENT_NOTE_ON | CLAP_EVENT_NOTE_OFF => {
                let e = unsafe { *head.cast::<clap_event_note>() };
                let name = if kind == CLAP_EVENT_NOTE_ON {
                    "on"
                } else {
                    "off"
                };
                log(|| format!("{time} {name} {} id={}", e.key, e.note_id));
            }
            CLAP_EVENT_NOTE_EXPRESSION => {
                let e = unsafe { *head.cast::<clap_event_note_expression>() };
                match e.expression_id {
                    CLAP_NOTE_EXPRESSION_TUNING => log(|| format!("{time} tune {}", e.value)),
                    id => log(|| {
                        format!(
                            "{time} expression {id} note={} key={} {:.3}",
                            e.note_id, e.key, e.value
                        )
                    }),
                }
            }
            CLAP_EVENT_MIDI => {
                let e = unsafe { *head.cast::<clap_event_midi>() };
                let [status, a, b] = e.data;
                log(|| format!("{time} midi {status:02x} {a} {b}"));
            }
            other => panic!("unexpected event {other}"),
        }
    }
    let transport = unsafe { &*data.transport };
    assert!(transport.tempo > 0.0);
    let frames = data.frames_count as usize;
    assert_eq!((data.audio_inputs_count, data.audio_outputs_count), (1, 1));
    let input = unsafe { &*data.audio_inputs };
    let output = unsafe { &*data.audio_outputs };
    for c in 0..2 {
        for i in 0..frames {
            unsafe {
                *(*output.data32.add(c)).add(i) =
                    *(*input.data32.add(c)).add(i) * fake.values[0] as f32;
            }
        }
    }
    // Report one plugin-side parameter change.
    let report = clap_event_param_value {
        header: header::<clap_event_param_value>(1, CLAP_EVENT_PARAM_VALUE),
        param_id: 7,
        cookie: ptr::null_mut(),
        note_id: -1,
        port_index: -1,
        channel: -1,
        key: -1,
        value: 2.0,
    };
    let out = unsafe { &*data.out_events };
    unsafe { out.try_push.unwrap()(out, &report.header) };
    STATUS.get()
}

unsafe extern "C" fn param_count(_: *const clap_plugin) -> u32 {
    3
}
unsafe extern "C" fn param_info(
    _: *const clap_plugin,
    index: u32,
    info: *mut clap_param_info,
) -> bool {
    let info = unsafe { &mut *info };
    let (id, name, max, flags) = [
        (100, "gain", 4.0, CLAP_PARAM_IS_AUTOMATABLE),
        (7, "mode", 2.0, CLAP_PARAM_IS_STEPPED),
        (42, "bypass", 1.0, CLAP_PARAM_IS_STEPPED),
    ][index as usize];
    info.id = id;
    info.flags = flags;
    info.cookie = (index as usize + 1) as *mut c_void;
    info.min_value = 0.0;
    info.max_value = max;
    info.default_value = if index == 0 { 1.0 } else { 0.0 };
    if index == 0 {
        for (slot, byte) in info.module.iter_mut().zip("amp/main".bytes()) {
            *slot = byte as c_char;
        }
    }
    for (slot, byte) in info.name.iter_mut().zip(name.bytes()) {
        *slot = byte as c_char;
    }
    true
}
unsafe extern "C" fn param_value(plugin: *const clap_plugin, id: u32, out: *mut f64) -> bool {
    let Some(index) = [100, 7, 42].iter().position(|&known| known == id) else {
        return false;
    };
    unsafe { *out = fake(plugin).values[index] };
    true
}
static PARAMS: clap_plugin_params = clap_plugin_params {
    count: Some(param_count),
    get_info: Some(param_info),
    get_value: Some(param_value),
    value_to_text: None,
    text_to_value: None,
    flush: None,
};

unsafe extern "C" fn port_count(_: *const clap_plugin, _: bool) -> u32 {
    1
}
unsafe extern "C" fn port_info(
    _: *const clap_plugin,
    _: u32,
    _: bool,
    info: *mut clap_audio_port_info,
) -> bool {
    unsafe { (*info).channel_count = 2 };
    true
}
static AUDIO_PORTS: clap_plugin_audio_ports = clap_plugin_audio_ports {
    count: Some(port_count),
    get: Some(port_info),
};

unsafe extern "C" fn latency(_: *const clap_plugin) -> u32 {
    LATENCY_FRAMES.get()
}
static LATENCY: clap_plugin_latency = clap_plugin_latency { get: Some(latency) };

unsafe extern "C" fn save(plugin: *const clap_plugin, stream: *const clap_ostream) -> bool {
    let bytes: Vec<u8> = unsafe { fake(plugin) }
        .values
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    // Exercise chunked writes.
    bytes.chunks(5).all(|chunk| unsafe {
        (*stream).write.unwrap()(stream, chunk.as_ptr().cast(), chunk.len() as u64)
            == chunk.len() as i64
    })
}
unsafe extern "C" fn load(plugin: *const clap_plugin, stream: *const clap_istream) -> bool {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 7];
    loop {
        let n = unsafe { (*stream).read.unwrap()(stream, chunk.as_mut_ptr().cast(), 7) };
        if n <= 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n as usize]);
    }
    if bytes.len() != 24 {
        return false;
    }
    for (value, b) in unsafe { fake(plugin) }
        .values
        .iter_mut()
        .zip(bytes.as_chunks::<8>().0)
    {
        *value = f64::from_le_bytes(*b);
    }
    true
}
static STATE: clap_plugin_state = clap_plugin_state {
    save: Some(save),
    load: Some(load),
};

unsafe extern "C" fn hard_realtime(_: *const clap_plugin) -> bool {
    RENDER.get() == Some(true)
}
unsafe extern "C" fn set_render(_: *const clap_plugin, mode: i32) -> bool {
    log(|| format!("render {mode}"));
    true
}
static RENDER_EXT: clap_plugin_render = clap_plugin_render {
    has_hard_realtime_requirement: Some(hard_realtime),
    set: Some(set_render),
};

unsafe extern "C" fn note_port_count(_: *const clap_plugin, input: bool) -> u32 {
    u32::from(input)
}
unsafe extern "C" fn note_port_info(
    _: *const clap_plugin,
    _: u32,
    _: bool,
    info: *mut clap_note_port_info,
) -> bool {
    unsafe { (*info).supported_dialects = DIALECTS.get() };
    true
}
static NOTE_PORTS: clap_plugin_note_ports = clap_plugin_note_ports {
    count: Some(note_port_count),
    get: Some(note_port_info),
};

unsafe extern "C" fn supported(_: *const clap_plugin, api: *const c_char, floating: bool) -> bool {
    // Embeds on X11 only; Wayland is floating only.
    (unsafe { CStr::from_ptr(api) } == CLAP_WINDOW_API_X11) != floating
}
unsafe extern "C" fn gui_create(_: *const clap_plugin, api: *const c_char, floating: bool) -> bool {
    let api = unsafe { CStr::from_ptr(api) };
    log(|| format!("gui.create {api:?} floating={floating}"));
    true
}
unsafe extern "C" fn gui_destroy(_: *const clap_plugin) {
    log(|| "gui.destroy".into());
}
unsafe extern "C" fn gui_size(_: *const clap_plugin, w: *mut u32, h: *mut u32) -> bool {
    unsafe { (*w, *h) = (640, 480) };
    true
}
unsafe extern "C" fn gui_can_resize(_: *const clap_plugin) -> bool {
    true
}
unsafe extern "C" fn gui_adjust(_: *const clap_plugin, w: *mut u32, _: *mut u32) -> bool {
    unsafe { *w = (*w).min(1000) };
    true
}
unsafe extern "C" fn gui_set_size(_: *const clap_plugin, w: u32, h: u32) -> bool {
    log(|| format!("gui.set_size {w} {h}"));
    true
}
unsafe extern "C" fn gui_set_parent(_: *const clap_plugin, w: *const clap_window) -> bool {
    let id = unsafe { (*w).specific.x11 };
    log(|| format!("gui.set_parent {id}"));
    true
}
unsafe extern "C" fn gui_set_transient(_: *const clap_plugin, w: *const clap_window) -> bool {
    let surface = unsafe { (*w).specific.ptr } as usize;
    log(|| format!("gui.set_transient {surface}"));
    true
}
unsafe extern "C" fn gui_show(_: *const clap_plugin) -> bool {
    log(|| "gui.show".into());
    true
}
unsafe extern "C" fn gui_hide(_: *const clap_plugin) -> bool {
    log(|| "gui.hide".into());
    true
}
static GUI: clap_plugin_gui = clap_plugin_gui {
    is_api_supported: Some(supported),
    get_preferred_api: None,
    create: Some(gui_create),
    destroy: Some(gui_destroy),
    set_scale: None,
    get_size: Some(gui_size),
    can_resize: Some(gui_can_resize),
    get_resize_hints: None,
    adjust_size: Some(gui_adjust),
    set_size: Some(gui_set_size),
    set_parent: Some(gui_set_parent),
    set_transient: Some(gui_set_transient),
    suggest_title: None,
    show: Some(gui_show),
    hide: Some(gui_hide),
};

unsafe extern "C" fn extension(plugin: *const clap_plugin, id: *const c_char) -> *const c_void {
    let id = unsafe { CStr::from_ptr(id) };
    // A plugin-initiated resize, requested while the host queries the GUI.
    if id == c"test.request-resize" {
        let host = unsafe { fake(plugin) }.host;
        unsafe { host_gui_request_resize(host, 800, 600) };
        unsafe { host_request_callback(host) };
        return ptr::null();
    }
    if id == CLAP_EXT_RENDER && RENDER.get().is_some() {
        ptr::from_ref(&RENDER_EXT).cast()
    } else if id == CLAP_EXT_NOTE_PORTS && DIALECTS.get() != 0 {
        ptr::from_ref(&NOTE_PORTS).cast()
    } else if id == CLAP_EXT_PARAMS {
        ptr::from_ref(&PARAMS).cast()
    } else if id == CLAP_EXT_AUDIO_PORTS {
        ptr::from_ref(&AUDIO_PORTS).cast()
    } else if id == CLAP_EXT_LATENCY {
        ptr::from_ref(&LATENCY).cast()
    } else if id == CLAP_EXT_STATE {
        ptr::from_ref(&STATE).cast()
    } else if id == CLAP_EXT_GUI {
        ptr::from_ref(&GUI).cast()
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn count(_: *const clap_plugin_factory) -> u32 {
    1
}
unsafe extern "C" fn descriptor(
    _: *const clap_plugin_factory,
    _: u32,
) -> *const clap_plugin_descriptor {
    &DESCRIPTOR
}
unsafe extern "C" fn create(
    _: *const clap_plugin_factory,
    host: *const clap_host,
    _: *const c_char,
) -> *const clap_plugin {
    let mut state = Box::new(Fake {
        plugin: clap_plugin {
            desc: &DESCRIPTOR,
            plugin_data: ptr::null_mut(),
            init: Some(init),
            destroy: Some(destroy),
            activate: Some(activate),
            deactivate: Some(deactivate),
            start_processing: Some(start_processing),
            stop_processing: Some(stop_processing),
            reset: Some(reset),
            process: Some(process),
            get_extension: Some(extension),
            on_main_thread: Some(on_main_thread),
        },
        host,
        values: [1.0, 0.0, 0.0],
    });
    let data: *mut Fake = &mut *state;
    state.plugin.plugin_data = data.cast();
    let state = Box::into_raw(state);
    unsafe { &raw const (*state).plugin }
}
static FACTORY: clap_plugin_factory = clap_plugin_factory {
    get_plugin_count: Some(count),
    get_plugin_descriptor: Some(descriptor),
    create_plugin: Some(create),
};

unsafe extern "C" fn entry_init(_: *const c_char) -> bool {
    true
}
unsafe extern "C" fn entry_factory(id: *const c_char) -> *const c_void {
    if unsafe { CStr::from_ptr(id) } == CLAP_PLUGIN_FACTORY_ID {
        ptr::from_ref(&FACTORY).cast()
    } else {
        ptr::null()
    }
}
static ENTRY: clap_plugin_entry = clap_plugin_entry {
    clap_version: CLAP_VERSION,
    init: Some(entry_init),
    deinit: None,
    get_factory: Some(entry_factory),
};

fn module() -> &'static ClapModule {
    let module =
        unsafe { ClapModule::from_entry(&ENTRY, Path::new("/test/gain.clap"), None) }.unwrap();
    Box::leak(Box::new(module))
}

#[test]
fn scan_reads_descriptor_and_params() {
    let found = scan_module(module(), "/test/gain.clap");
    assert_eq!(found.len(), 1);
    let plugin = &found[0];
    assert_eq!(plugin.bundle_id, "test.gain");
    assert_eq!(plugin.format(), Some(crate::PluginFormat::Clap));
    let spec = &plugin.spec;
    assert_eq!(spec.type_id, "clap:test.gain");
    assert_eq!(spec.category, DeviceCategory::ExternalPlugin);
    assert_eq!((spec.audio_in_channels, spec.audio_out_channels), (2, 2));
    let params: Vec<_> = spec
        .params
        .iter()
        .map(|p| (p.index.0, p.id.as_str(), p.label.as_str(), p.scale))
        .collect();
    assert_eq!(
        params,
        [
            (0, "100", "gain", ParamScale::Linear { min: 0.0, max: 4.0 }),
            (1, "7", "mode", ParamScale::Stepped { steps: 3 }),
            (2, "42", "bypass", ParamScale::Boolean),
        ]
    );
    assert_eq!(take_log(), ["init main=true", "destroy"]);
}

#[test]
fn lifecycle_audio_state_and_teardown() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(3), 5)
        .unwrap();
    assert_eq!(kernel.latency_frames(), 64);
    host.push_param(
        handle,
        ParamEvent {
            param: ParamIdx(0),
            value: 2.0,
            sample_offset: 0,
        },
    )
    .unwrap();
    assert_eq!(take_log(), ["init main=true", "activate 48000 1 256"]);

    let events = [
        GestureEvent {
            sample_offset: 4,
            kind: GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.5,
                velocity: 0.8,
            },
        },
        GestureEvent {
            sample_offset: 300,
            kind: GestureKind::NoteOff {
                voice_slot: 0,
                tone_id: DefId(1),
                release_velocity: 0.0,
            },
        },
    ];
    let input = vec![0.25_f32; 384];
    let (mut left, mut right) = (vec![0.0; 384], vec![0.0; 384]);
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(15_360),
        start_frame: 0,
        frames: 384,
    };
    let mut render = |kernel: &mut HostedPluginKernel, events: &[GestureEvent]| {
        let mut outputs = [&mut left[..], &mut right[..]];
        let mut audio = AudioBlock {
            inputs: &[&input, &input],
            sidechain: &[],
            outputs: &mut outputs,
            frames: 384,
        };
        let _ = kernel.process(transport, events, &mut audio);
        (left[0], right[383])
    };
    assert_eq!(render(&mut kernel, &events), (0.5, 0.5));
    // Note ids restart with the kernel; the second chunk begins at frame 256.
    assert_eq!(
        take_log(),
        [
            "start audio=true",
            "0 param 100 2",
            "4 on 61 id=0",
            "4 tune -0.5",
            "44 off 61 id=0",
        ]
    );

    // With plugin logging off, the whole FFI path stays off the heap.
    QUIET.set(true);
    assert_eq!(
        heap_ops_during(|| {
            render(&mut kernel, &events);
        }),
        0
    );
    QUIET.set(false);

    let mut feedback = Vec::new();
    host.drain_output_params(handle, |e| {
        feedback.push((e.param.0, e.value, e.sample_offset))
    })
    .unwrap();
    assert_eq!(&feedback[..2], [(1, 2.0, 1), (1, 2.0, 257)]);

    let state = host.save_state(handle).unwrap();
    assert_eq!(state.len(), 24);
    host.load_state(handle, &state).unwrap();
    assert_eq!(host.save_state(handle).unwrap(), state);
    assert_eq!(
        host.load_state(handle, b"short"),
        Err(HostError::StateFailed)
    );

    kernel.reset(48_000);
    drop(kernel);
    assert_eq!(take_log(), ["reset", "stop"]);
    host.unload(handle).unwrap();
    assert_eq!(take_log(), ["deactivate", "destroy"]);
}

#[test]
fn editor_contract_embeds_resizes_and_destroys() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    take_log();

    assert_eq!(
        host.open_editor(handle, ParentWindowHandle::X11Window(0)),
        Err(HostError::Editor(EditorError::NullParent))
    );
    let rect = host
        .open_editor(handle, ParentWindowHandle::X11Window(77))
        .unwrap();
    assert_eq!((rect.width, rect.height), (640, 480));
    assert_eq!(
        host.open_editor(handle, ParentWindowHandle::X11Window(77)),
        Err(HostError::EditorAlreadyOpen)
    );
    let wide = EditorRect {
        width: 2000,
        height: 500,
    };
    assert_eq!(host.resize_editor(handle, wide).unwrap().width, 1000);
    assert_eq!(
        take_log(),
        [
            "gui.create \"x11\" floating=false",
            "gui.set_parent 77",
            "gui.show",
            "gui.set_size 1000 500",
        ]
    );

    plugin_call!(instance, get_extension, c"test.request-resize".as_ptr());
    let resized = host.idle().unwrap();
    assert_eq!(
        resized,
        [(
            handle,
            EditorRect {
                width: 800,
                height: 600
            }
        )]
    );
    assert_eq!(take_log(), ["on_main_thread"]);
    host.close_editor(handle).unwrap();
    assert_eq!(take_log(), ["gui.hide", "gui.destroy"]);

    // No display handle, no embed and no transient-parent request.
    host.open_editor(handle, ParentWindowHandle::Standalone)
        .unwrap();
    assert_eq!(take_log(), ["gui.create \"\" floating=true", "gui.show"]);
    // SAFETY: the fake plugin owns this host until unloading below.
    unsafe { host_gui_closed(&instance.shared.host, true) };
    host.idle().unwrap();
    assert!(!host.editor_open(handle).unwrap());
    host.set_floating_editor(handle, false).unwrap();
    assert_eq!(take_log(), ["gui.destroy"]);

    host.open_editor(handle, ParentWindowHandle::WaylandSurface(9))
        .unwrap();
    assert_eq!(
        take_log(),
        [
            "gui.create \"wayland\" floating=true",
            "gui.set_transient 9",
            "gui.show",
        ]
    );
    drop(instance);
    // Unloading closes the editor before destroying the plugin.
    host.unload(handle).unwrap();
    assert_eq!(take_log(), ["gui.hide", "gui.destroy", "destroy"]);
}

#[test]
fn off_thread_final_release_never_destroys() {
    let mut controller = ClapController::from_module(module(), "test.gain").unwrap();
    let activation = controller.activate(ActivationConfig::default()).unwrap();
    drop(controller);
    take_log();
    let remote = std::thread::spawn(move || {
        drop(activation);
        take_log()
    })
    .join()
    .unwrap();
    assert!(remote.is_empty(), "{remote:?}");
}

fn attach_fake(host: &mut MainThreadHost) -> crate::PluginHandle {
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    host.attach(Box::new(controller)).unwrap()
}

/// Processes one block of constant 0.25 input and returns the first sample.
fn block(kernel: &mut HostedPluginKernel, events: &[GestureEvent], frames: usize) -> f32 {
    let input = vec![0.25_f32; frames];
    let (mut left, mut right) = (vec![0.0; frames], vec![0.0; frames]);
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[&input, &input],
        sidechain: &[],
        outputs: &mut outputs,
        frames,
    };
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(i64::try_from(frames).unwrap() * 40),
        start_frame: 0,
        frames: frames as u32,
    };
    let _ = kernel.process(transport, events, &mut audio);
    left[0]
}

fn at(sample_offset: u32, kind: GestureKind) -> GestureEvent {
    GestureEvent {
        sample_offset,
        kind,
    }
}

#[test]
fn render_mode_is_set_before_activation() {
    assert_eq!(select_render_mode(false, false), RenderMode::Realtime);
    assert_eq!(select_render_mode(false, true), RenderMode::Realtime);
    assert_eq!(select_render_mode(true, false), RenderMode::Offline);
    assert_eq!(select_render_mode(true, true), RenderMode::RealtimeRequired);

    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    take_log();
    let cycle = |host: &mut MainThreadHost, offline| {
        let config = ActivationConfig {
            offline,
            ..Default::default()
        };
        let kernel = host.activate(handle, config, NodeId(1), 1).unwrap();
        let offline = kernel.is_offline();
        drop(kernel);
        host.deactivate(handle).unwrap();
        let mode = host.render_mode(handle).unwrap();
        let mut log = take_log();
        log.retain(|l| l != "deactivate");
        (offline, mode, log)
    };
    let activate = "activate 48000 1 256".to_owned();

    // Without the extension nothing is set.
    let (_, mode, log) = cycle(&mut host, true);
    assert_eq!((mode, log), (None, vec![activate.clone()]));

    RENDER.set(Some(false));
    let (offline, mode, log) = cycle(&mut host, true);
    assert!(offline);
    assert_eq!(mode, Some(RenderMode::Offline));
    assert_eq!(log, ["render 1".to_owned(), activate.clone()]);
    let (offline, mode, log) = cycle(&mut host, false);
    assert!(!offline);
    assert_eq!(mode, Some(RenderMode::Realtime));
    assert_eq!(log, ["render 0".to_owned(), activate.clone()]);

    RENDER.set(Some(true));
    let (_, mode, log) = cycle(&mut host, true);
    assert_eq!(mode, Some(RenderMode::RealtimeRequired));
    assert_eq!(log, ["render 0".to_owned(), activate.clone()]);
    RENDER.set(None);
}

#[test]
fn a_device_can_force_offline_rendering() {
    RENDER.set(Some(false));
    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    let options = PluginDeviceOptions {
        offline_render: true,
        ..Default::default()
    };
    host.configure(handle, &options).unwrap();
    take_log();
    let live = ActivationConfig {
        offline: false,
        ..Default::default()
    };
    let kernel = host.activate(handle, live, NodeId(1), 1).unwrap();
    assert!(kernel.is_offline());
    assert_eq!(take_log()[0], "render 1");
    assert_eq!(
        host.configure(handle, &options),
        Err(PluginError::Host(HostError::AlreadyActive))
    );
    drop(kernel);
    host.deactivate(handle).unwrap();
    take_log();
    let realtime = host.activate_in_mode(handle, live, NodeId(1), 1).unwrap();
    assert!(!realtime.is_offline());
    assert_eq!(take_log()[0], "render 0");
    drop(realtime);
    RENDER.set(None);
}

#[test]
fn state_files_and_numeric_parameters_apply_in_order() {
    let dir = tempfile::tempdir().unwrap();
    // The fake's state is three little-endian doubles; gain is 0.5.
    let state: Vec<u8> = [0.5_f64, 1.0, 1.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let path = dir.path().join("half.state");
    std::fs::write(&path, &state).unwrap();

    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    assert_eq!(host.resolve_param(handle, "p42"), Ok(ParamIdx(2)));
    assert_eq!(host.resolve_param(handle, "Mode"), Ok(ParamIdx(1)));
    host.load_state_file(handle, &path).unwrap();
    assert_eq!(host.save_state(handle).unwrap(), state);

    // A DAWproject member is a file container. The extension still receives
    // and saves exactly the plugin's original three doubles.
    let preset = dir.path().join("half.clap-preset");
    std::fs::write(
        &preset,
        [b"clap\0\0\0\x09test.gain".as_slice(), &state].concat(),
    )
    .unwrap();
    host.load_state_file(handle, &preset).unwrap();
    assert_eq!(host.save_state(handle).unwrap(), state);
    for invalid in [
        &b"clap\0\0\0\x09wrong.dev"[..],
        b"clap\0\0\0\x01\xff",
        b"clap\0\0\0\x20short",
    ] {
        std::fs::write(&preset, [invalid, &state].concat()).unwrap();
        assert_eq!(
            host.load_state_file(handle, &preset),
            Err(PluginError::Host(HostError::StateFailed))
        );
    }

    // A JSON envelope of the default state: 1.0, 0.0, 0.0.
    let wrapped = br#"{"state_base64":"AAAAAAAA8D8AAAAAAAAAAAAAAAAAAAAA"}"#;
    host.load_state(handle, wrapped).unwrap();
    assert_eq!(host.save_state(handle).unwrap()[..8], 1.0_f64.to_le_bytes());
    assert_eq!(
        host.load_state(handle, b"CcnK preset"),
        Err(HostError::LegacyPresetState)
    );

    let options = PluginDeviceOptions {
        state_path: Some(path.clone()),
        params: vec![("p100".into(), 0.1), ("mode".into(), 1.6)],
        param_values: vec![(ParamIdx(0), 3.0)],
        native_params: vec![(100, 2.000_000_000_1), (42, 7.0)],
        ..Default::default()
    };
    host.configure(handle, &options).unwrap();
    assert_eq!(host.save_state(handle).unwrap(), state);
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(1), 1)
        .unwrap();
    take_log();
    let sent = [
        "start audio=true",
        "0 param 100 0.1",
        "0 param 7 2",
        "0 param 100 3",
        "0 param 100 2.0000000001",
        "0 param 42 1",
    ];
    block(&mut kernel, &[], 16);
    assert_eq!(take_log(), sent);
    // Reapplied after a reset.
    kernel.reset(48_000);
    take_log();
    block(&mut kernel, &[], 16);
    assert_eq!(take_log(), sent[1..]);
    drop(kernel);
    host.deactivate(handle).unwrap();

    let mut failure = |options| host.configure(handle, &options).unwrap_err();
    assert_eq!(
        failure(PluginDeviceOptions {
            native_params: vec![(5, 0.0)],
            ..Default::default()
        }),
        PluginError::UnknownParam { key: "p5".into() }
    );
    assert_eq!(
        failure(PluginDeviceOptions {
            params: vec![("gain".into(), f64::NAN)],
            ..Default::default()
        }),
        PluginError::InvalidParamValue { key: "gain".into() }
    );
    assert_eq!(
        failure(PluginDeviceOptions {
            param_values: vec![(ParamIdx(9), 0.0)],
            ..Default::default()
        }),
        PluginError::UnknownParam { key: "#9".into() }
    );
    assert!(matches!(
        failure(PluginDeviceOptions {
            state_path: Some(dir.path().join("absent.state")),
            ..Default::default()
        }),
        PluginError::StateRead { .. }
    ));
}

#[test]
fn ramps_start_from_the_loaded_state() {
    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    let state: Vec<u8> = [2.0_f64, 0.0, 0.0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    host.load_state(handle, &state).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(1), 1)
        .unwrap();
    take_log();
    let ramp = at(
        0,
        GestureKind::ParamLinearRamp {
            param: ParamIdx(0),
            target: 4.0,
            duration_frames: 128,
        },
    );
    block(&mut kernel, &[ramp], 129);
    assert_eq!(
        take_log(),
        ["start audio=true", "64 param 100 3", "128 param 100 4"]
    );
}

#[test]
fn summaries_report_ids_modules_and_ranges() {
    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    let summaries = host.param_summaries(handle).unwrap();
    assert_eq!(summaries.len(), 3);
    assert_eq!(
        summaries[0],
        PluginParamSummary {
            id: 100,
            name: "gain".into(),
            module: "amp/main".into(),
            min: 0.0,
            max: 4.0,
            default: 1.0,
            is_stepped: false,
        }
    );
    assert!(summaries[1].is_stepped && summaries[1].module.is_empty());
}

fn performance() -> [GestureEvent; 6] {
    [
        at(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.0,
                velocity: 1.0,
            },
        ),
        at(1, GestureKind::ControlChange { cc: 64, value: 1.0 }),
        at(
            2,
            GestureKind::ControlChange {
                cc: 11,
                value: 127.0,
            },
        ),
        at(3, GestureKind::PitchBend { semitones: 1.0 }),
        at(4, GestureKind::Keyswitch { key: 24 }),
        at(5, GestureKind::PitchBend { semitones: -2.0 }),
    ]
}

fn perform(dialects: u32) -> Vec<String> {
    DIALECTS.set(dialects);
    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(1), 1)
        .unwrap();
    take_log();
    block(&mut kernel, &performance(), 128);
    DIALECTS.set(0);
    take_log().split_off(1)
}

#[test]
fn midi_capable_ports_take_controllers_and_bend_as_midi() {
    assert_eq!(
        perform(CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI),
        [
            "0 on 60 id=0",
            "1 midi b0 64 127",
            "2 midi b0 11 127",
            "3 midi e0 0 96",
            "4 on 24 id=1",
            "5 midi e0 0 0",
            "68 off 24 id=1",
        ]
    );
    assert_eq!(
        perform(CLAP_NOTE_DIALECT_MIDI),
        [
            "0 midi 90 60 127",
            "1 midi b0 64 127",
            "2 midi b0 11 127",
            "3 midi e0 0 96",
            "4 midi 90 24 100",
            "5 midi e0 0 0",
            "68 midi 80 24 0",
        ]
    );
}

#[test]
fn clap_only_ports_use_note_expressions() {
    assert_eq!(
        perform(CLAP_NOTE_DIALECT_CLAP),
        [
            "0 on 60 id=0",
            // Sustain has no expression; expression (CC 11) does.
            "2 expression 4 note=-1 key=-1 1.000",
            "3 tune 1",
            "4 on 24 id=1",
            "5 tune -2",
            "68 off 24 id=1",
        ]
    );
}

/// A tuning curve is note expression every 64 frames, after the note-on of its
/// first frame and before the note-off of its last. A port without CLAP notes
/// has no input for it and says so.
#[test]
fn a_tuning_curve_is_note_expression_at_the_control_rate() {
    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    DIALECTS.set(CLAP_NOTE_DIALECT_MIDI);
    assert_eq!(
        host.unheard_lanes(handle).unwrap(),
        [0, 1, 2, 3, 4, 5, 6, 7]
    );
    DIALECTS.set(CLAP_NOTE_DIALECT_CLAP);
    assert!(host.unheard_lanes(handle).unwrap().is_empty());
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(1), 1)
        .unwrap();
    let start = performance()[0];
    let param = ParamIdx(3);
    let events = [
        start,
        at(
            0,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param,
                value: -1.0,
            },
        ),
        at(
            0,
            GestureKind::VoiceExpressionRamp {
                voice_slot: 0,
                param,
                target: 1.0,
                duration_frames: 256,
            },
        ),
    ];
    let off = GestureKind::NoteOff {
        voice_slot: 0,
        tone_id: DefId(1),
        release_velocity: 0.0,
    };
    take_log();
    block(&mut kernel, &events, 128);
    block(&mut kernel, &[], 128);
    block(&mut kernel, &[at(0, off)], 128);
    DIALECTS.set(0);
    assert_eq!(
        take_log().split_off(1),
        [
            "0 on 60 id=0",
            "0 tune -1",
            "64 tune -0.5",
            "0 tune 0",
            "64 tune 0.5",
            "0 tune 1",
            "0 off 60 id=0",
        ]
    );
}

#[test]
fn midi_forwarding_stays_off_the_heap() {
    DIALECTS.set(CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI);
    let mut host = MainThreadHost::new();
    let handle = attach_fake(&mut host);
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(1), 1)
        .unwrap();
    let input = [0.0_f32; 128];
    let (mut left, mut right) = ([0.0; 128], [0.0; 128]);
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[&input, &input],
        sidechain: &[],
        outputs: &mut outputs,
        frames: 128,
    };
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(5_120),
        start_frame: 0,
        frames: 128,
    };
    let events = performance();
    QUIET.set(true);
    let ops = heap_ops_during(|| {
        let _ = kernel.process(transport, &events, &mut audio);
        kernel.reset(48_000);
        let _ = kernel.process(transport, &events, &mut audio);
    });
    QUIET.set(false);
    DIALECTS.set(0);
    assert_eq!(ops, 0);
}

#[test]
fn sleeping_effect_wakes_on_signal_transport_and_host_request() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(1), 0)
        .unwrap();
    take_log();
    STATUS.set(clap_sys::process::CLAP_PROCESS_CONTINUE_IF_NOT_QUIET);
    let mut render = |frame, sample| {
        let input = [sample; 64];
        let mut left = [1.; 64];
        let mut right = [1.; 64];
        let _ = kernel.process(
            TransportSlice {
                start_frame: frame,
                start_tick: ScoreTick((frame * 40) as i64),
                end_tick: ScoreTick(((frame + 64) * 40) as i64),
                frames: 64,
            },
            &[],
            &mut AudioBlock {
                inputs: &[&input, &input],
                sidechain: &[],
                outputs: &mut [&mut left, &mut right],
                frames: 64,
            },
        );
        left[0]
    };
    assert_eq!(render(0, 0.), 0.);
    assert_eq!(take_log(), ["start audio=true", "stop"]);
    assert_eq!(render(64, 0.), 0.);
    assert!(take_log().is_empty());
    let clap_host = &instance.shared.host;
    unsafe { clap_host.request_process.unwrap()(clap_host) };
    render(128, 0.);
    assert_eq!(take_log(), ["start audio=true", "stop"]);
    render(256, 0.);
    assert_eq!(take_log(), ["start audio=true", "stop"]);
    render(320, 1.);
    assert_eq!(take_log(), ["start audio=true"]);
    STATUS.set(clap_sys::process::CLAP_PROCESS_CONTINUE);
    drop(kernel);
    drop(instance);
    host.unload(handle).unwrap();
    take_log();
}

#[allow(non_snake_case)]
mod P_plugins_restart;

#[allow(non_snake_case)]
mod W_clap_restart;

/// The processor's own buffer takes everything a block can hold, and counts
/// what is beyond it.
#[test]
fn the_fullest_block_reaches_the_plugin() {
    DIALECTS.set(CLAP_NOTE_DIALECT_CLAP);
    let mut controller = ClapController::from_module(module(), "test.gain").unwrap();
    let mut activation = controller.activate(ActivationConfig::default()).unwrap();
    take_log();
    let lost = crate::host::tests::fullest_block(&mut *activation.processor, 0);
    let notes = take_log().iter().filter(|l| l.contains(" on ")).count();
    assert_eq!((notes, lost), (event_capacity(256), 0));
    let lost = crate::host::tests::fullest_block(&mut *activation.processor, 10);
    assert_eq!(lost, 20);
    DIALECTS.set(0);
}
