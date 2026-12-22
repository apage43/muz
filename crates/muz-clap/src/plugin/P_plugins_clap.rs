//! The exported plugin reports latency and tail, and a block that finds the
//! device busy keeps its events for the next block instead of dropping them.

use super::*;
use crate::MUZ2_TAIL_INFINITE;
use muz_interchange::{DEVICE_STATE_MAGIC, DEVICE_STATE_VERSION};
use muz_types::VoiceMode;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static HEAP_OPS: Cell<u64> = const { Cell::new(0) };
    static LATENCY_CHANGED: Cell<u32> = const { Cell::new(0) };
    static TAIL_CHANGED: Cell<u32> = const { Cell::new(0) };
    static RESTARTS: Cell<u32> = const { Cell::new(0) };
    static RESCANS: Cell<(u32, clap_param_rescan_flags)> = const { Cell::new((0, 0)) };
}

struct Counting;

fn bump() {
    let _ = HEAP_OPS.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: forwards to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        bump();
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn heap_ops_during(f: impl FnOnce()) -> u64 {
    let before = HEAP_OPS.with(Cell::get);
    f();
    HEAP_OPS.with(Cell::get) - before
}

const RATE: u32 = 48_000;
const BLOCK: usize = 256;

unsafe extern "C" fn latency_changed(_: *const clap_host) {
    LATENCY_CHANGED.set(LATENCY_CHANGED.get() + 1);
}
unsafe extern "C" fn tail_changed(_: *const clap_host) {
    TAIL_CHANGED.set(TAIL_CHANGED.get() + 1);
}
unsafe extern "C" fn restart(_: *const clap_host) {
    RESTARTS.set(RESTARTS.get() + 1);
}
unsafe extern "C" fn rescan(_: *const clap_host, flags: clap_param_rescan_flags) {
    RESCANS.set((RESCANS.get().0 + 1, flags));
}
unsafe extern "C" fn ignore(_: *const clap_host) {}
static HOST_PARAMS: clap_host_params = clap_host_params {
    rescan: Some(rescan),
    clear: None,
    request_flush: None,
};
static HOST_LATENCY: clap_host_latency = clap_host_latency {
    changed: Some(latency_changed),
};
static HOST_TAIL: clap_host_tail = clap_host_tail {
    changed: Some(tail_changed),
};
unsafe extern "C" fn host_extension(_: *const clap_host, id: *const c_char) -> *const c_void {
    // SAFETY: extension ids are NUL-terminated.
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_LATENCY {
        ptr::from_ref(&HOST_LATENCY).cast()
    } else if id == CLAP_EXT_TAIL {
        ptr::from_ref(&HOST_TAIL).cast()
    } else if id == CLAP_EXT_PARAMS {
        ptr::from_ref(&HOST_PARAMS).cast()
    } else {
        ptr::null()
    }
}

fn host() -> Box<clap_host> {
    Box::new(clap_host {
        clap_version: CLAP_VERSION,
        host_data: ptr::null_mut(),
        name: c"test".as_ptr(),
        vendor: c"test".as_ptr(),
        url: c"".as_ptr(),
        version: c"1".as_ptr(),
        get_extension: Some(host_extension),
        request_restart: Some(restart),
        request_process: Some(ignore),
        request_callback: Some(ignore),
    })
}

fn create(host: &clap_host, kind: Muz2PluginKind) -> *const clap_plugin {
    let id = match kind {
        Muz2PluginKind::Instrument => c"com.plausiblyreliable.muz2.instrument",
        Muz2PluginKind::Fx => c"com.plausiblyreliable.muz2.fx",
    };
    // SAFETY: a conforming factory call with a live host.
    unsafe {
        let plugin = factory_create(&FACTORY, host, id.as_ptr());
        assert!(!plugin.is_null());
        assert!((*plugin).init.unwrap()(plugin));
        plugin
    }
}

fn state(type_id: &str) -> Vec<u8> {
    DeviceState {
        magic: DEVICE_STATE_MAGIC,
        version: DEVICE_STATE_VERSION,
        type_id: type_id.into(),
        params: Vec::new(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        param_specs: Vec::new(),
    }
    .to_chunk()
    .unwrap()
}

unsafe extern "C" fn read_all_at_once(
    stream: *const clap_istream,
    buffer: *mut c_void,
    size: u64,
) -> i64 {
    // SAFETY: `ctx` is a `(Vec<u8>, usize)` cursor; `buffer` holds `size` bytes.
    unsafe {
        let (bytes, at) = &mut *(*stream).ctx.cast::<(Vec<u8>, usize)>();
        let n = (bytes.len() - *at).min(size as usize);
        ptr::copy_nonoverlapping(bytes[*at..].as_ptr(), buffer.cast::<u8>(), n);
        *at += n;
        n as i64
    }
}

fn try_load(plugin: *const clap_plugin, bytes: Vec<u8>) -> bool {
    let mut cursor = (bytes, 0_usize);
    let stream = clap_istream {
        ctx: ptr::from_mut(&mut cursor).cast(),
        read: Some(read_all_at_once),
    };
    // SAFETY: a main-thread call with a live stream.
    unsafe { state_load(plugin, &stream) }
}

fn load(plugin: *const clap_plugin, bytes: Vec<u8>) {
    assert!(try_load(plugin, bytes));
}

fn save(plugin: *const clap_plugin) -> Vec<u8> {
    unsafe extern "C" fn write(stream: *const clap_ostream, data: *const c_void, size: u64) -> i64 {
        // SAFETY: the stream points at the vector below for this entire call.
        unsafe {
            let bytes = &mut *(*stream).ctx.cast::<Vec<u8>>();
            bytes.extend_from_slice(std::slice::from_raw_parts(data.cast(), size as usize));
        }
        size as i64
    }
    let mut bytes = Vec::new();
    let stream = clap_ostream {
        ctx: ptr::from_mut(&mut bytes).cast(),
        write: Some(write),
    };
    // SAFETY: a main-thread call with a live plugin and stream.
    assert!(unsafe { state_save(plugin, &stream) });
    bytes
}

fn get(plugin: *const clap_plugin, id: &CStr) -> u32 {
    // SAFETY: the plugin is live; latency and tail share one vtable shape.
    unsafe {
        let ext = plugin_extension(plugin, id.as_ptr()).cast::<clap_plugin_latency>();
        assert!(!ext.is_null(), "{id:?} not offered");
        (*ext).get.unwrap()(plugin)
    }
}

fn activate(plugin: *const clap_plugin) {
    // SAFETY: a main-thread call on a live, inactive plugin.
    unsafe {
        assert!((*plugin).activate.unwrap()(
            plugin,
            f64::from(RATE),
            1,
            BLOCK as u32
        ));
        assert!((*plugin).start_processing.unwrap()(plugin));
    }
}

fn destroy(plugin: *const clap_plugin) {
    // SAFETY: a live plugin, destroyed once.
    unsafe {
        (*plugin).stop_processing.unwrap()(plugin);
        (*plugin).deactivate.unwrap()(plugin);
        (*plugin).destroy.unwrap()(plugin);
    }
}

fn note_on() -> clap_event_note {
    clap_event_note {
        header: clap_event_header {
            size: size_of::<clap_event_note>() as u32,
            time: 0,
            space_id: CLAP_CORE_EVENT_SPACE_ID,
            type_: CLAP_EVENT_NOTE_ON,
            flags: 0,
        },
        note_id: -1,
        port_index: 0,
        channel: 0,
        key: 60,
        velocity: 0.9,
    }
}

unsafe extern "C" fn one_count(list: *const clap_input_events) -> u32 {
    // SAFETY: `ctx` is null or a `clap_event_note`.
    u32::from(unsafe { !(*list).ctx.is_null() })
}
unsafe extern "C" fn one_get(list: *const clap_input_events, _: u32) -> *const clap_event_header {
    // SAFETY: `ctx` is a `clap_event_note`.
    unsafe { (*list).ctx.cast::<clap_event_header>() }
}

/// Runs one block, with `note` as its only event, and returns the output peak.
fn process(plugin: *const clap_plugin, note: Option<&clap_event_note>) -> f32 {
    let (mut left, mut right) = ([0.0_f32; BLOCK], [0.0_f32; BLOCK]);
    let mut channels = [left.as_mut_ptr(), right.as_mut_ptr()];
    let mut output = clap_audio_buffer {
        data32: channels.as_mut_ptr(),
        data64: ptr::null_mut(),
        channel_count: 2,
        latency: 0,
        constant_mask: 0,
    };
    let events = clap_input_events {
        ctx: note.map_or(ptr::null_mut(), |n| ptr::from_ref(n).cast_mut().cast()),
        size: Some(one_count),
        get: Some(one_get),
    };
    let block = clap_process {
        steady_time: 0,
        frames_count: BLOCK as u32,
        transport: ptr::null(),
        audio_inputs: ptr::null(),
        audio_outputs: &mut output,
        audio_inputs_count: 0,
        audio_outputs_count: 1,
        in_events: &events,
        out_events: ptr::null(),
    };
    // SAFETY: every pointer outlives the call.
    let status = unsafe { plugin_process(plugin, &block) };
    assert_eq!(status, CLAP_PROCESS_CONTINUE);
    left.iter()
        .chain(&right)
        .fold(0.0_f32, |m, s| m.max(s.abs()))
}

fn shared_of<'a>(plugin: *const clap_plugin) -> &'a Shared {
    // SAFETY: a live plugin created by this crate.
    unsafe { shared(plugin) }.unwrap()
}

#[test]
fn tails_are_measured_per_device() {
    let measure = |kind, type_id: &str| {
        let state = DeviceState::from_chunk(&state(type_id)).unwrap();
        let mut instance = Muz2ClapInstance::from_state(kind, state, RATE).unwrap();
        (instance.measure_tail_frames(), instance.latency_frames())
    };
    let (gain_tail, gain_latency) = measure(Muz2PluginKind::Fx, "fx.gain");
    assert_eq!((gain_tail, gain_latency), (0, 0));
    let (limiter_tail, limiter_latency) = measure(Muz2PluginKind::Fx, "fx.limiter");
    assert!(limiter_latency > 0);
    assert!(
        limiter_tail >= limiter_latency,
        "{limiter_tail} {limiter_latency}"
    );
    let (reverb_tail, _) = measure(Muz2PluginKind::Fx, "fx.reverb");
    assert!(reverb_tail > RATE / 4, "{reverb_tail}");
    let (synth_tail, _) = measure(Muz2PluginKind::Instrument, "synth.studio");
    assert!(
        synth_tail > 0 && synth_tail < MUZ2_TAIL_INFINITE,
        "{synth_tail}"
    );
}

#[test]
fn active_layout_load_waits_for_deactivation_and_saves_the_accepted_state() {
    let host = host();
    let plugin = create(&host, Muz2PluginKind::Fx);
    activate(plugin);
    RESTARTS.set(0);
    RESCANS.set((0, 0));

    // A value-only load takes effect immediately, including in the mirror.
    let mut gain = DeviceState::from_chunk(&state("fx.gain")).unwrap();
    gain.params.push((0, "gain_db".into(), -6.0));
    load(plugin, gain.to_chunk().unwrap());
    assert_eq!(RESTARTS.get(), 0);
    assert_eq!(
        RESCANS.get(),
        (1, CLAP_PARAM_RESCAN_VALUES | CLAP_PARAM_RESCAN_TEXT)
    );
    assert_eq!(shared_of(plugin).value(0), Some(-6.0));

    // The latest valid load wins. Its parameter zero must never be
    // overwritten by the still-running gain's value.
    RESCANS.set((0, 0));
    load(plugin, state("fx.hp"));
    let comp = state("fx.comp");
    load(plugin, comp.clone());
    assert!(!try_load(plugin, state("synth.studio")));
    assert_eq!(RESTARTS.get(), 1);
    assert_eq!(RESCANS.get(), (0, 0));
    assert_eq!(save(plugin), comp);
    assert_eq!(shared_of(plugin).value(0), Some(-6.0));
    process(plugin, None);
    shared_of(plugin).lock_audio(|audio| assert_eq!(audio.instance.spec().type_id, "fx.gain"));
    let declared = |id| muz_types::builtin_device_spec(id).unwrap().params.len() as u32;
    assert_ne!(declared("fx.gain"), declared("fx.comp"));
    // SAFETY: main-thread queries and lifecycle calls on a live plugin.
    unsafe {
        assert_eq!(params_count(plugin), declared("fx.gain"));
        (*plugin).stop_processing.unwrap()(plugin);
        (*plugin).deactivate.unwrap()(plugin);
        assert_eq!(params_count(plugin), declared("fx.comp"));
    }
    assert_eq!(RESCANS.get(), (1, CLAP_PARAM_RESCAN_ALL));
    assert_eq!(save(plugin), comp);
    activate(plugin);
    shared_of(plugin).lock_audio(|audio| assert_eq!(audio.instance.spec().type_id, "fx.comp"));
    assert_eq!(RESTARTS.get(), 1);
    destroy(plugin);
}

#[test]
fn deferred_load_restores_the_snapshot_on_activation_but_saves_only_the_chunk() {
    let host = host();
    let plugin = create(&host, Muz2PluginKind::Fx);
    load(plugin, state("fx.hp"));
    activate(plugin);
    let mut gain = Muz2ClapInstance::new(Muz2PluginKind::Fx, RATE).unwrap();
    gain.process(&[], None, None, [&mut [0.0; 17], &mut [0.0; 17]]);
    let continuation = gain.save_state_with_snapshot().unwrap();
    load(plugin, continuation.clone());
    assert!(!try_load(
        plugin,
        continuation[..continuation.len() - 1].to_vec()
    ));
    assert_eq!(save(plugin), gain.save_state().unwrap());
    // SAFETY: main-thread lifecycle calls on a live plugin.
    unsafe {
        (*plugin).stop_processing.unwrap()(plugin);
        (*plugin).deactivate.unwrap()(plugin);
    }
    activate(plugin);
    shared_of(plugin).lock_audio(|audio| {
        assert_eq!(
            audio.instance.save_state_with_snapshot().unwrap(),
            continuation
        );
    });
    destroy(plugin);
}

#[test]
fn latency_and_tail_are_reported_and_changes_announced() {
    let host = host();
    let plugin = create(&host, Muz2PluginKind::Fx);
    load(plugin, state("fx.limiter"));
    LATENCY_CHANGED.set(0);
    activate(plugin);
    let expected = {
        let state = DeviceState::from_chunk(&state("fx.limiter")).unwrap();
        Muz2ClapInstance::from_state(Muz2PluginKind::Fx, state, RATE)
            .unwrap()
            .latency_frames()
    };
    assert!(expected > 0);
    assert_eq!(get(plugin, CLAP_EXT_LATENCY), expected);
    assert!(get(plugin, CLAP_EXT_TAIL) >= expected);
    // The latency came into being during activation; the host is told.
    assert_eq!(LATENCY_CHANGED.get(), 1);

    // Loading a device with other latency while active asks for a restart;
    // the new latency is reported at the next activation.
    process(plugin, None); // Consume the limiter's initial tail notification.
    let old_tail = get(plugin, CLAP_EXT_TAIL);
    RESTARTS.set(0);
    TAIL_CHANGED.set(0);
    load(plugin, state("fx.reverb"));
    assert_eq!(RESTARTS.get(), 1);
    assert_eq!(get(plugin, CLAP_EXT_LATENCY), expected);
    // The limiter still processes this block with its original tail.
    process(plugin, None);
    assert_eq!(TAIL_CHANGED.get(), 0);
    assert_eq!(get(plugin, CLAP_EXT_TAIL), old_tail);
    // SAFETY: main-thread calls on a live plugin.
    unsafe {
        (*plugin).stop_processing.unwrap()(plugin);
        (*plugin).deactivate.unwrap()(plugin);
    }
    activate(plugin);
    process(plugin, None);
    assert_eq!(TAIL_CHANGED.get(), 1);
    assert!(get(plugin, CLAP_EXT_TAIL) > RATE / 4);
    assert_eq!(LATENCY_CHANGED.get(), 2);
    assert_eq!(
        get(plugin, CLAP_EXT_LATENCY),
        Muz2ClapInstance::from_state(
            Muz2PluginKind::Fx,
            DeviceState::from_chunk(&state("fx.reverb")).unwrap(),
            RATE
        )
        .unwrap()
        .latency_frames()
    );
    destroy(plugin);
}

#[test]
fn a_busy_block_keeps_its_events_for_the_next() {
    let host = host();
    let plugin = create(&host, Muz2PluginKind::Instrument);
    activate(plugin);
    let shared = shared_of(plugin);
    let note = note_on();

    // A state swap holds the device while the host sends a note-on.
    shared.busy.store(true, Ordering::Release);
    let mut silent = f32::NAN;
    let ops = heap_ops_during(|| silent = process(plugin, Some(&note)));
    assert_eq!(silent, 0.0, "a busy block is silent");
    shared.busy.store(false, Ordering::Release);

    // The note is played from the next block on, not lost.
    let mut sounding = 0.0;
    let ops = ops + heap_ops_during(|| sounding = process(plugin, None));
    assert!(sounding > 0.0, "the deferred note-on was dropped");
    assert_eq!(ops, 0, "deferral and replay stay off the heap");
    assert_eq!(shared.dropped_events.load(Ordering::Relaxed), 0);

    // A reset that finds the device busy is not lost either.
    shared.busy.store(true, Ordering::Release);
    // SAFETY: an audio-thread call on a live, active plugin.
    unsafe { (*plugin).reset.unwrap()(plugin) };
    shared.busy.store(false, Ordering::Release);
    let mut after_reset = f32::NAN;
    // The reset silences the held voice before this block renders.
    for _ in 0..4 {
        after_reset = process(plugin, None);
    }
    assert_eq!(after_reset, 0.0);
    destroy(plugin);
}

#[test]
fn a_note_off_in_a_busy_block_still_releases_the_voice() {
    let host = host();
    // Blocks after which a released voice must have died away.
    let limit = 20 * RATE as usize / BLOCK;
    let run = |busy_note_off: bool| {
        let plugin = create(&host, Muz2PluginKind::Instrument);
        activate(plugin);
        let shared = shared_of(plugin);
        assert!(process(plugin, Some(&note_on())) > 0.0);
        let mut off = note_on();
        off.header.type_ = CLAP_EVENT_NOTE_OFF;
        off.velocity = 0.0;
        if busy_note_off {
            shared.busy.store(true, Ordering::Release);
            assert_eq!(process(plugin, Some(&off)), 0.0);
            shared.busy.store(false, Ordering::Release);
        } else {
            process(plugin, None);
        }
        let silent_after = (0..limit).position(|_| process(plugin, None) == 0.0);
        destroy(plugin);
        silent_after
    };
    // The note-off that met a busy device is replayed, so the voice ends.
    assert!(run(true).is_some(), "the voice hangs after a busy note-off");
    // Without any note-off the voice is still held at that point.
    assert_eq!(run(false), None);
}
