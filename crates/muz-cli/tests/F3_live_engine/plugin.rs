//! Synthetic CLAP stereo insert built as a cdylib by the CLI integration
//! test. File I/O and deliberate stalls are confined to this test module.
use clap_sys::{
    entry::clap_plugin_entry,
    ext::{
        gui::{CLAP_EXT_GUI, clap_host_gui, clap_plugin_gui},
        state::{CLAP_EXT_STATE, clap_plugin_state},
    },
    factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory},
    host::clap_host,
    plugin::{clap_plugin, clap_plugin_descriptor},
    process::{CLAP_PROCESS_CONTINUE, clap_process},
    stream::{clap_istream, clap_ostream},
    version::CLAP_VERSION,
};
use std::ffi::{CStr, OsStr, c_char, c_void};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};

// The host owns one allocation from create to destroy. The leading field
// lets a CLAP pointer identify its allocation without global instance state.
#[repr(C)]
struct Instance {
    api: clap_plugin,
    host: *const clap_host,
    value: AtomicU8,
    first_block: AtomicBool,
    open: AtomicBool,
}

static ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

fn log(event: &str) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(ROOT.get().unwrap().join("probe.log"))
        .unwrap();
    let record = format!("{} {event}\n", std::process::id());
    file.write_all(record.as_bytes()).unwrap();
}

fn take(modes: &[&str]) -> Option<String> {
    let path = ROOT.get()?.join("probe.mode");
    let mode = fs::read_to_string(&path).ok()?;
    if !modes.contains(&mode.as_str()) {
        return None;
    }
    fs::remove_file(path).ok()?;
    Some(mode)
}

unsafe extern "C" fn process(p: *const clap_plugin, block: *const clap_process) -> i32 {
    // SAFETY: The host owns the instance and provides a live block with
    // stereo float ports. The copy also permits in-place processing.
    let instance = unsafe { &*p.cast::<Instance>() };
    if instance.first_block.swap(false, SeqCst) {
        log("process");
    }
    if let Some(mode) = take(&["die", "hang"]) {
        log(&mode);
        if mode == "die" {
            std::process::exit(86);
        }
        loop {
            std::thread::park();
        }
    }
    unsafe {
        let b = &*block;
        let input = &*b.audio_inputs;
        let output = &*b.audio_outputs;
        for channel in 0..2 {
            ptr::copy(
                *input.data32.add(channel),
                *output.data32.add(channel),
                b.frames_count as usize,
            );
        }
    }
    CLAP_PROCESS_CONTINUE
}

unsafe extern "C" fn save(p: *const clap_plugin, out: *const clap_ostream) -> bool {
    // SAFETY: The instance and the host's stream live throughout this call.
    let value = unsafe { (*p.cast::<Instance>()).value.load(SeqCst) };
    log(&format!("save {value}"));
    unsafe { (*out).write.unwrap()(out, ptr::from_ref(&value).cast(), 1) == 1 }
}

unsafe extern "C" fn load(p: *const clap_plugin, input: *const clap_istream) -> bool {
    let mut value = 0u8;
    // SAFETY: The stream receives exactly one writable byte.
    if unsafe { (*input).read.unwrap()(input, ptr::from_mut(&mut value).cast(), 1) } != 1 {
        return false;
    }
    unsafe { (*p.cast::<Instance>()).value.store(value, SeqCst) };
    log(&format!("load {value}"));
    true
}

unsafe extern "C" fn floating(_: *const clap_plugin, api: *const c_char, floating: bool) -> bool {
    floating && (api.is_null() || unsafe { CStr::from_ptr(api) }.is_empty())
}

unsafe extern "C" fn show(p: *const clap_plugin) -> bool {
    // An edit in a display-free floating view changes the serialized state.
    let instance = unsafe { &*p.cast::<Instance>() };
    instance.value.fetch_add(1, SeqCst);
    instance.open.store(true, SeqCst);
    log("open");
    unsafe { (*instance.host).request_callback.unwrap()(instance.host) };
    true
}

unsafe extern "C" fn close(p: *const clap_plugin) {
    unsafe { (*p.cast::<Instance>()).open.store(false, SeqCst) };
    log("close");
}

unsafe extern "C" fn on_main_thread(p: *const clap_plugin) {
    let instance = unsafe { &*p.cast::<Instance>() };
    if !instance.open.load(SeqCst) {
        return;
    }
    // SAFETY: This main-thread callback borrows the plugin's own live host.
    let host = unsafe { &*instance.host };
    if take(&["close"]).is_some() {
        log("native-close");
        unsafe {
            let gui =
                host.get_extension.unwrap()(host, CLAP_EXT_GUI.as_ptr()).cast::<clap_host_gui>();
            (*gui).closed.unwrap()(host, true);
        }
    } else {
        unsafe { host.request_callback.unwrap()(host) };
    }
}

static GUI: clap_plugin_gui = clap_plugin_gui {
    is_api_supported: Some(floating),
    get_preferred_api: None,
    create: Some(floating),
    destroy: Some(close),
    set_scale: None,
    get_size: None,
    can_resize: None,
    get_resize_hints: None,
    adjust_size: None,
    set_size: None,
    set_parent: None,
    set_transient: None,
    suggest_title: None,
    show: Some(show),
    hide: None,
};
static STATE: clap_plugin_state = clap_plugin_state {
    save: Some(save),
    load: Some(load),
};

unsafe extern "C" fn extension(_: *const clap_plugin, id: *const c_char) -> *const c_void {
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_STATE {
        ptr::from_ref(&STATE).cast()
    } else if id == CLAP_EXT_GUI {
        ptr::from_ref(&GUI).cast()
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn destroy(p: *const clap_plugin) {
    // SAFETY: This is the unique allocation returned by create.
    drop(unsafe { Box::from_raw(p.cast_mut().cast::<Instance>()) });
}
unsafe extern "C" fn init(_: *const clap_plugin) -> bool {
    log("init");
    true
}
unsafe extern "C" fn activate(_: *const clap_plugin, _: f64, _: u32, _: u32) -> bool {
    true
}
unsafe extern "C" fn start(_: *const clap_plugin) -> bool {
    true
}
unsafe extern "C" fn noop(_: *const clap_plugin) {}

unsafe extern "C" fn create(
    _: *const clap_plugin_factory,
    host: *const clap_host,
    _: *const c_char,
) -> *const clap_plugin {
    Box::into_raw(Box::new(Instance {
        api: clap_plugin {
            desc: &DESCRIPTION,
            plugin_data: ptr::null_mut(),
            init: Some(init),
            destroy: Some(destroy),
            activate: Some(activate),
            deactivate: Some(noop),
            start_processing: Some(start),
            stop_processing: Some(noop),
            reset: Some(noop),
            process: Some(process),
            get_extension: Some(extension),
            on_main_thread: Some(on_main_thread),
        },
        host,
        value: AtomicU8::new(0),
        first_block: AtomicBool::new(true),
        open: AtomicBool::new(false),
    }))
    .cast()
}

static DESCRIPTION: clap_plugin_descriptor = clap_plugin_descriptor {
    clap_version: CLAP_VERSION,
    id: c"test.live.probe".as_ptr(),
    name: c"Live probe".as_ptr(),
    vendor: c"test".as_ptr(),
    url: c"".as_ptr(),
    manual_url: c"".as_ptr(),
    support_url: c"".as_ptr(),
    version: c"1".as_ptr(),
    description: c"".as_ptr(),
    features: ptr::null(),
};
unsafe extern "C" fn count(_: *const clap_plugin_factory) -> u32 {
    1
}
unsafe extern "C" fn descriptor(
    _: *const clap_plugin_factory,
    _: u32,
) -> *const clap_plugin_descriptor {
    &DESCRIPTION
}
static FACTORY: clap_plugin_factory = clap_plugin_factory {
    get_plugin_count: Some(count),
    get_plugin_descriptor: Some(descriptor),
    create_plugin: Some(create),
};

unsafe extern "C" fn entry_init(path: *const c_char) -> bool {
    if std::env::var_os("MZ_PROBE_NOISY").is_some() {
        println!("probe diagnostic");
    }
    // SAFETY: CLAP supplies the canonical path of this module.
    let path = OsStr::from_bytes(unsafe { CStr::from_ptr(path) }.to_bytes());
    let Some(root) = Path::new(path).parent() else {
        return false;
    };
    ROOT.get_or_init(|| root.to_owned()) == root
}
unsafe extern "C" fn factory(id: *const c_char) -> *const c_void {
    if unsafe { CStr::from_ptr(id) } == CLAP_PLUGIN_FACTORY_ID {
        ptr::from_ref(&FACTORY).cast()
    } else {
        ptr::null()
    }
}

#[unsafe(no_mangle)]
pub static clap_entry: clap_plugin_entry = clap_plugin_entry {
    clap_version: CLAP_VERSION,
    init: Some(entry_init),
    deinit: None,
    get_factory: Some(factory),
};
