//! CLAP C ABI over [`Muz2ClapInstance`].
//!
//! Threading: `Main` is touched only by main-thread callbacks. The device is
//! shared through `busy`; the audio thread only ever *tries* to take it, so it
//! never blocks. On the rare collision with a state swap it emits one silent
//! block and keeps that block's events, resets and parameter flushes in
//! `Deferred`, which only the thread running the audio callbacks touches, to
//! apply them at the start of its next block. Parameter values are mirrored in
//! atomics for lock-free main-thread reads; latency and tail likewise.
//!
//! `state.save` writes the `DeviceState` chunk alone: snapshotting a live
//! kernel from the main thread would race the audio thread and revive voices on
//! project reload. `state.load` also accepts a trailing DSP snapshot.

use crate::{
    HostTransport, Muz2ClapInstance, Muz2Event, Muz2EventKind, Muz2Expression, Muz2PluginKind,
    NoteAddress, midi,
};
use clap_sys::{
    audio_buffer::clap_audio_buffer,
    entry::clap_plugin_entry,
    events::*,
    ext::{audio_ports::*, latency::*, note_ports::*, params::*, state::*, tail::*},
    factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory},
    fixedpoint::CLAP_BEATTIME_FACTOR,
    host::clap_host,
    id::{CLAP_INVALID_ID, clap_id},
    plugin::{clap_plugin, clap_plugin_descriptor},
    plugin_features::*,
    process::*,
    stream::{clap_istream, clap_ostream},
    version::{CLAP_VERSION, clap_version_is_compatible},
};
use muz_interchange::DeviceState;
use muz_types::{ParamIdx, ParamScale};
use std::{
    cell::UnsafeCell,
    ffi::{CStr, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

const DEFAULT_RATE: u32 = 48_000;
/// Parameter slots mirrored for the main thread; native devices use at most 12.
const MIRRORED_PARAMS: usize = 128;
const MAX_STATE_BYTES: usize = 16 << 20;
/// Events kept across blocks in which the device was busy.
const DEFERRED_EVENTS: usize = 4096;

/// Panics must not unwind into (or abort) the host.
fn guard<R>(fallback: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

// ----------------------------------------------------------------------------
// Descriptors, entry point and factory
// ----------------------------------------------------------------------------

struct Features([*const c_char; 4]);
// SAFETY: immutable pointers to `'static` C strings.
unsafe impl Sync for Features {}

static INSTRUMENT_FEATURES: Features = Features([
    CLAP_PLUGIN_FEATURE_INSTRUMENT.as_ptr(),
    CLAP_PLUGIN_FEATURE_SYNTHESIZER.as_ptr(),
    CLAP_PLUGIN_FEATURE_STEREO.as_ptr(),
    ptr::null(),
]);
static FX_FEATURES: Features = Features([
    CLAP_PLUGIN_FEATURE_AUDIO_EFFECT.as_ptr(),
    CLAP_PLUGIN_FEATURE_STEREO.as_ptr(),
    ptr::null(),
    ptr::null(),
]);

const fn descriptor(
    id: &'static CStr,
    name: &'static CStr,
    features: &'static Features,
) -> clap_plugin_descriptor {
    clap_plugin_descriptor {
        clap_version: CLAP_VERSION,
        id: id.as_ptr(),
        name: name.as_ptr(),
        vendor: c"mz".as_ptr(),
        url: c"".as_ptr(),
        manual_url: c"".as_ptr(),
        support_url: c"".as_ptr(),
        version: concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast(),
        description: c"".as_ptr(),
        features: features.0.as_ptr(),
    }
}

static INSTRUMENT_DESCRIPTOR: clap_plugin_descriptor = descriptor(
    c"com.plausiblyreliable.muz2.instrument",
    c"Muz2",
    &INSTRUMENT_FEATURES,
);
static FX_DESCRIPTOR: clap_plugin_descriptor =
    descriptor(c"com.plausiblyreliable.muz2.fx", c"Muz2 FX", &FX_FEATURES);

static FACTORY: clap_plugin_factory = clap_plugin_factory {
    get_plugin_count: Some(factory_count),
    get_plugin_descriptor: Some(factory_descriptor),
    create_plugin: Some(factory_create),
};

#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
pub static clap_entry: clap_plugin_entry = clap_plugin_entry {
    clap_version: CLAP_VERSION,
    init: Some(entry_init),
    deinit: Some(entry_deinit),
    get_factory: Some(entry_get_factory),
};

unsafe extern "C" fn entry_init(_path: *const c_char) -> bool {
    true
}

unsafe extern "C" fn entry_deinit() {}

unsafe extern "C" fn entry_get_factory(factory_id: *const c_char) -> *const c_void {
    // SAFETY: the host passes null or a NUL-terminated identifier.
    if !factory_id.is_null() && unsafe { CStr::from_ptr(factory_id) } == CLAP_PLUGIN_FACTORY_ID {
        ptr::from_ref(&FACTORY).cast()
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn factory_count(_factory: *const clap_plugin_factory) -> u32 {
    2
}

unsafe extern "C" fn factory_descriptor(
    _factory: *const clap_plugin_factory,
    index: u32,
) -> *const clap_plugin_descriptor {
    match index {
        0 => &INSTRUMENT_DESCRIPTOR,
        1 => &FX_DESCRIPTOR,
        _ => ptr::null(),
    }
}

unsafe extern "C" fn factory_create(
    _factory: *const clap_plugin_factory,
    host: *const clap_host,
    plugin_id: *const c_char,
) -> *const clap_plugin {
    guard(ptr::null(), || {
        // SAFETY: non-null arguments are valid per the factory contract.
        if host.is_null()
            || plugin_id.is_null()
            || !clap_version_is_compatible(unsafe { (*host).clap_version })
        {
            return ptr::null();
        }
        // SAFETY: checked non-null above.
        let id = unsafe { CStr::from_ptr(plugin_id) };
        let (kind, desc) = match id.to_str() {
            Ok(s) if s == Muz2PluginKind::Instrument.plugin_id() => {
                (Muz2PluginKind::Instrument, &INSTRUMENT_DESCRIPTOR)
            }
            Ok(s) if s == Muz2PluginKind::Fx.plugin_id() => (Muz2PluginKind::Fx, &FX_DESCRIPTOR),
            _ => return ptr::null(),
        };
        let Ok(instance) = Muz2ClapInstance::new(kind, DEFAULT_RATE) else {
            return ptr::null();
        };
        let main = Main {
            document: instance.state(),
            params: param_table(&instance),
            sample_rate: DEFAULT_RATE,
            active: false,
            pending: None,
            snapshot: None,
        };
        let shared = Shared {
            kind,
            host,
            values: std::array::from_fn(|_| AtomicU32::new(0)),
            latency: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            tail_changed: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            deferred: UnsafeCell::new(Deferred {
                events: Vec::with_capacity(DEFERRED_EVENTS),
                reset: false,
            }),
            dropped_events: AtomicU64::new(0),
            audio: UnsafeCell::new(Audio {
                instance,
                sidechain_latched: false,
            }),
            main: UnsafeCell::new(main),
        };
        let holder = Box::into_raw(Box::new(Holder {
            plugin: clap_plugin {
                desc,
                plugin_data: ptr::null_mut(),
                init: Some(plugin_init),
                destroy: Some(plugin_destroy),
                activate: Some(plugin_activate),
                deactivate: Some(plugin_deactivate),
                start_processing: Some(plugin_start),
                stop_processing: Some(plugin_stop),
                reset: Some(plugin_reset),
                process: Some(plugin_process),
                get_extension: Some(plugin_extension),
                on_main_thread: Some(plugin_on_main_thread),
            },
            shared,
        }));
        // SAFETY: `holder` is a fresh, uniquely owned allocation.
        unsafe {
            (*holder).plugin.plugin_data = (&raw mut (*holder).shared).cast();
            (*holder).shared.publish();
            &raw const (*holder).plugin
        }
    })
}

// ----------------------------------------------------------------------------
// Instance data
// ----------------------------------------------------------------------------

/// `plugin` stays first so the host's pointer also addresses the allocation.
#[repr(C)]
struct Holder {
    plugin: clap_plugin,
    shared: Shared,
}

#[derive(Clone, Copy, PartialEq)]
struct ParamInfo {
    index: u16,
    min: f64,
    max: f64,
    default: f64,
    stepped: bool,
    automatable: bool,
    name: [c_char; 64],
}

struct Main {
    /// State as last installed; live values come from the atomic mirror.
    document: DeviceState,
    params: Vec<ParamInfo>,
    sample_rate: u32,
    active: bool,
    /// A successful load that must wait for the host to deactivate.
    pending: Option<Box<PreparedState>>,
    /// Snapshot loaded while inactive, applied once the sample rate is known.
    snapshot: Option<Vec<u8>>,
}

/// Prepared on the main thread, without changing the running device.
struct PreparedState {
    instance: Muz2ClapInstance,
    params: Vec<ParamInfo>,
    tail: u32,
    snapshot: Option<Vec<u8>>,
}

impl PreparedState {
    fn install(self, shared: &Shared, main: &mut Main) -> clap_param_rescan_flags {
        let changed = self.params != main.params;
        debug_assert!(!changed || !main.active);
        main.document = self.instance.state();
        main.params = self.params;
        main.snapshot = self.snapshot;
        shared.install(self.instance);
        shared.set_tail(self.tail);
        if changed {
            CLAP_PARAM_RESCAN_ALL
        } else {
            CLAP_PARAM_RESCAN_VALUES | CLAP_PARAM_RESCAN_TEXT
        }
    }
}

struct Audio {
    instance: Muz2ClapInstance,
    /// Hosts feed silence to unpatched ports, so an external sidechain takes
    /// over only once it has carried signal.
    sidechain_latched: bool,
}

/// Work that arrived while the device was busy, applied before the next block.
struct Deferred {
    /// Host events in arrival order; replayed at offset 0.
    events: Vec<Muz2Event>,
    reset: bool,
}

struct Shared {
    kind: Muz2PluginKind,
    host: *const clap_host,
    values: [AtomicU32; MIRRORED_PARAMS],
    /// Latency of the installed device as last reported to the host.
    latency: AtomicU32,
    /// Measured tail of the installed device.
    tail: AtomicU32,
    /// The tail changed and the host has not been told (an audio-thread call).
    tail_changed: AtomicBool,
    busy: AtomicBool,
    /// Touched only by the thread running `process`, `reset` and active
    /// `params.flush`, which CLAP serializes, or by the main thread while
    /// deactivated.
    deferred: UnsafeCell<Deferred>,
    /// Events lost because `deferred` was full.
    dropped_events: AtomicU64,
    audio: UnsafeCell<Audio>,
    main: UnsafeCell<Main>,
}

struct Release<'a>(&'a AtomicBool);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Shared {
    /// Audio-thread access: a single attempt, never waiting.
    fn try_audio<R>(&self, f: impl FnOnce(&mut Audio) -> R) -> Option<R> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        let _release = Release(&self.busy);
        // SAFETY: `busy` grants exclusive access until `_release` drops.
        Some(f(unsafe { &mut *self.audio.get() }))
    }

    /// Main-thread access: yields until the audio thread finishes its block.
    fn lock_audio<R>(&self, f: impl FnOnce(&mut Audio) -> R) -> R {
        while self
            .busy
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::thread::yield_now();
        }
        let _release = Release(&self.busy);
        // SAFETY: `busy` grants exclusive access until `_release` drops.
        f(unsafe { &mut *self.audio.get() })
    }

    fn store(&self, index: u16, value: f32) {
        if let Some(slot) = self.values.get(usize::from(index)) {
            slot.store(value.to_bits(), Ordering::Relaxed);
        }
    }

    /// Mirrors every parameter of the installed device.
    fn publish(&self) {
        self.lock_audio(|audio| self.publish_from(&audio.instance));
    }

    fn publish_from(&self, instance: &Muz2ClapInstance) {
        for p in &instance.spec().params {
            if let Some(value) = instance.param(p.index) {
                self.store(p.index.0, value);
            }
        }
    }

    fn value(&self, index: u16) -> Option<f32> {
        self.values
            .get(usize::from(index))
            .map(|slot| f32::from_bits(slot.load(Ordering::Relaxed)))
    }

    /// The last accepted document with any live parameter changes folded in.
    fn current_state(&self, main: &Main) -> DeviceState {
        // A host can save immediately after a successful load. The live
        // parameter mirror still belongs to the previous layout in this gap.
        if let Some(next) = &main.pending {
            return next.instance.state();
        }
        let mut state = main.document.clone();
        for info in &main.params {
            let Some(value) = self.value(info.index) else {
                continue;
            };
            match state.params.iter_mut().find(|p| p.0 == info.index) {
                Some(entry) => entry.2 = value,
                // Absent entries are added only once they leave their default.
                None if value.to_bits() != (info.default as f32).to_bits() => {
                    let name = info
                        .name
                        .iter()
                        .take_while(|&&c| c != 0)
                        .map(|&c| c as u8)
                        .collect::<Vec<_>>();
                    state.params.push((
                        info.index,
                        String::from_utf8_lossy(&name).into_owned(),
                        value,
                    ));
                }
                None => {}
            }
        }
        state.params.sort_by_key(|p| p.0);
        state
    }

    /// Swaps in a prepared device; the old one is freed outside the lock.
    fn install(&self, instance: Muz2ClapInstance) {
        let old = self.lock_audio(|audio| {
            self.publish_from(&instance);
            audio.sidechain_latched = false;
            std::mem::replace(&mut audio.instance, instance)
        });
        drop(old);
    }

    /// Keeps an event the busy device could not take.
    ///
    /// # Safety
    /// Only from the thread that owns `deferred` (see its field).
    unsafe fn defer(&self, event: Muz2Event) {
        // SAFETY: per the function contract.
        let deferred = unsafe { &mut *self.deferred.get() };
        if deferred.events.len() < DEFERRED_EVENTS {
            deferred.events.push(event);
        } else {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Applies deferred work to the device before the current block's events.
    ///
    /// # Safety
    /// Only from the thread that owns `deferred` (see its field).
    unsafe fn replay_deferred(&self, audio: &mut Audio, frames: u32) {
        // SAFETY: per the function contract.
        let deferred = unsafe { &mut *self.deferred.get() };
        if std::mem::take(&mut deferred.reset) {
            audio.instance.reset();
            audio.sidechain_latched = false;
        }
        for event in deferred.events.drain(..) {
            let event = Muz2Event { offset: 0, ..event };
            if frames == 0 {
                if let Muz2EventKind::ParamValue { param, value } = event.kind {
                    audio.instance.queue_param(param, value);
                }
            } else {
                audio.instance.push_event(event, frames);
            }
            if let Muz2EventKind::ParamValue { param, .. } = event.kind
                && let Some(value) = audio.instance.param(param)
            {
                self.store(param.0, value);
            }
        }
    }

    fn set_tail(&self, tail: u32) {
        if self.tail.swap(tail, Ordering::AcqRel) != tail {
            self.tail_changed.store(true, Ordering::Release);
        }
    }

    /// A host extension vtable, if the host offers it.
    ///
    /// # Safety
    /// `T` must be the vtable type of extension `id`.
    unsafe fn host_extension<T>(&self, id: &CStr) -> Option<&T> {
        // SAFETY: the host outlives the plugin; per the function contract.
        unsafe {
            let get_extension = (*self.host).get_extension?;
            get_extension(self.host, id.as_ptr()).cast::<T>().as_ref()
        }
    }

    fn rescan(&self, flags: clap_param_rescan_flags) {
        // SAFETY: the host outlives the plugin and its vtable entries are valid.
        unsafe {
            let Some(get_extension) = (*self.host).get_extension else {
                return;
            };
            let params =
                get_extension(self.host, CLAP_EXT_PARAMS.as_ptr()).cast::<clap_host_params>();
            if let Some(rescan) = params.as_ref().and_then(|p| p.rescan) {
                rescan(self.host, flags);
            }
        }
    }
}

fn param_table(instance: &Muz2ClapInstance) -> Vec<ParamInfo> {
    let mut table: Vec<ParamInfo> = instance
        .spec()
        .params
        .iter()
        .filter(|p| usize::from(p.index.0) < MIRRORED_PARAMS)
        .map(|p| {
            let stepped = matches!(p.scale, ParamScale::Stepped { .. } | ParamScale::Boolean);
            let value = instance.param(p.index).unwrap_or(p.default_value);
            let (min, max) = muz_interchange::clap_parameter_range(p, value);
            let mut name = [0; 64];
            copy_name(&mut name, &p.label);
            ParamInfo {
                index: p.index.0,
                min,
                max,
                default: f64::from(p.default_value),
                stepped,
                automatable: p.automatable,
                name,
            }
        })
        .collect();
    table.sort_by_key(|p| p.index);
    table
}

/// Truncating, always NUL-terminated copy into a fixed C string buffer.
fn copy_name(dst: &mut [c_char], text: &str) {
    dst.fill(0);
    let room = dst.len().saturating_sub(1);
    for (slot, byte) in dst.iter_mut().take(room).zip(text.bytes()) {
        *slot = byte as c_char;
    }
}

/// # Safety
/// `plugin` must be null or a live pointer returned by `factory_create`.
unsafe fn shared<'a>(plugin: *const clap_plugin) -> Option<&'a Shared> {
    // SAFETY: per the function contract, `plugin_data` addresses `Shared`.
    unsafe { plugin.as_ref()?.plugin_data.cast::<Shared>().as_ref() }
}

// ----------------------------------------------------------------------------
// Plugin lifecycle
// ----------------------------------------------------------------------------

unsafe extern "C" fn plugin_init(plugin: *const clap_plugin) -> bool {
    // SAFETY: host-provided plugin pointer.
    unsafe { shared(plugin) }.is_some()
}

unsafe extern "C" fn plugin_destroy(plugin: *const clap_plugin) {
    guard((), || {
        if !plugin.is_null() {
            // SAFETY: `plugin` heads the `Holder` allocated by `factory_create`,
            // and the host calls `destroy` exactly once.
            drop(unsafe { Box::from_raw(plugin.cast_mut().cast::<Holder>()) });
        }
    });
}

unsafe extern "C" fn plugin_activate(
    plugin: *const clap_plugin,
    sample_rate: f64,
    _min_frames: u32,
    _max_frames: u32,
) -> bool {
    guard(false, || {
        // SAFETY: host-provided plugin pointer.
        let Some(shared) = (unsafe { shared(plugin) }) else {
            return false;
        };
        if !(1.0..=f64::from(u32::MAX)).contains(&sample_rate) {
            return false;
        }
        let rate = sample_rate.round() as u32;
        // SAFETY: main-thread callback.
        let main = unsafe { &mut *shared.main.get() };
        let state = shared.current_state(main);
        let Ok(mut instance) = Muz2ClapInstance::from_state(shared.kind, state.clone(), rate)
        else {
            return false;
        };
        // Measured before a snapshot is restored: measuring resets the device.
        shared.set_tail(instance.measure_tail_frames());
        let latency = instance.latency_frames();
        if let Some(snapshot) = main.snapshot.take() {
            // A snapshot from another rate cannot resume; the state still stands.
            let _ = instance.restore_snapshot(&snapshot);
        }
        shared.install(instance);
        // SAFETY: the audio callbacks do not run while deactivated.
        unsafe {
            let deferred = &mut *shared.deferred.get();
            deferred.events.clear();
            deferred.reset = false;
        }
        main.document = state;
        main.sample_rate = rate;
        main.active = true;
        // Latency may change only during activation, and the host is told.
        if shared.latency.swap(latency, Ordering::AcqRel) != latency {
            // SAFETY: the extension id matches the vtable type.
            if let Some(changed) =
                unsafe { shared.host_extension::<clap_host_latency>(CLAP_EXT_LATENCY) }
                    .and_then(|ext| ext.changed)
            {
                // SAFETY: called during activation, as the extension requires.
                unsafe { changed(shared.host) };
            }
        }
        true
    })
}

unsafe extern "C" fn plugin_deactivate(plugin: *const clap_plugin) {
    guard((), || {
        // SAFETY: host-provided plugin pointer.
        let Some(shared) = (unsafe { shared(plugin) }) else {
            return;
        };
        let flags = {
            // SAFETY: main-thread callback; the borrow ends before the host call.
            let main = unsafe { &mut *shared.main.get() };
            main.active = false;
            let Some(next) = main.pending.take() else {
                return;
            };
            // SAFETY: deactivated. A flush before reactivation must not
            // replay queued events addressed to the previous layout.
            let deferred = unsafe { &mut *shared.deferred.get() };
            deferred.events.clear();
            deferred.reset = false;
            next.install(shared, main)
        };
        shared.rescan(flags);
    });
}

unsafe extern "C" fn plugin_start(_plugin: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn plugin_stop(_plugin: *const clap_plugin) {}

unsafe extern "C" fn plugin_reset(plugin: *const clap_plugin) {
    guard((), || {
        // SAFETY: host-provided plugin pointer.
        if let Some(shared) = unsafe { shared(plugin) } {
            let done = shared.try_audio(|audio| {
                audio.instance.reset();
                audio.sidechain_latched = false;
            });
            if done.is_none() {
                // SAFETY: audio-thread callback, the owner of `deferred`.
                let deferred = unsafe { &mut *shared.deferred.get() };
                // Events queued before the reset die with it.
                deferred.events.clear();
                deferred.reset = true;
            }
        }
    });
}

unsafe extern "C" fn plugin_on_main_thread(_plugin: *const clap_plugin) {}

// ----------------------------------------------------------------------------
// Processing
// ----------------------------------------------------------------------------

/// # Safety
/// `header` must point to a live CLAP event of at least `header.size` bytes.
pub(crate) unsafe fn translate(header: *const clap_event_header) -> Option<Muz2Event> {
    // SAFETY: per the function contract.
    let head = unsafe { *header };
    if head.space_id != CLAP_CORE_EVENT_SPACE_ID {
        return None;
    }
    let fits = |size: usize| head.size as usize >= size;
    let kind = match head.type_ {
        CLAP_EVENT_NOTE_ON | CLAP_EVENT_NOTE_OFF | CLAP_EVENT_NOTE_CHOKE
            if fits(size_of::<clap_event_note>()) =>
        {
            // SAFETY: the type tag and size identify a note event.
            let e = unsafe { header.cast::<clap_event_note>().read_unaligned() };
            let note = NoteAddress {
                note_id: e.note_id,
                port: e.port_index,
                channel: e.channel,
                key: e.key,
            };
            match head.type_ {
                CLAP_EVENT_NOTE_ON => Muz2EventKind::NoteOn {
                    note,
                    velocity: e.velocity,
                },
                CLAP_EVENT_NOTE_OFF => Muz2EventKind::NoteOff {
                    note,
                    velocity: e.velocity,
                },
                _ => Muz2EventKind::NoteChoke { note },
            }
        }
        CLAP_EVENT_NOTE_EXPRESSION if fits(size_of::<clap_event_note_expression>()) => {
            // SAFETY: the type tag and size identify a note expression.
            let e = unsafe { header.cast::<clap_event_note_expression>().read_unaligned() };
            let expression = match e.expression_id {
                CLAP_NOTE_EXPRESSION_VOLUME => Muz2Expression::Volume,
                CLAP_NOTE_EXPRESSION_PAN => Muz2Expression::Pan,
                CLAP_NOTE_EXPRESSION_TUNING => Muz2Expression::Tuning,
                CLAP_NOTE_EXPRESSION_VIBRATO => Muz2Expression::Vibrato,
                CLAP_NOTE_EXPRESSION_EXPRESSION => Muz2Expression::Expression,
                CLAP_NOTE_EXPRESSION_BRIGHTNESS => Muz2Expression::Brightness,
                CLAP_NOTE_EXPRESSION_PRESSURE => Muz2Expression::Pressure,
                _ => return None,
            };
            Muz2EventKind::NoteExpression {
                note: NoteAddress {
                    note_id: e.note_id,
                    port: e.port_index,
                    channel: e.channel,
                    key: e.key,
                },
                expression,
                value: e.value,
            }
        }
        CLAP_EVENT_PARAM_VALUE if fits(size_of::<clap_event_param_value>()) => {
            // SAFETY: the type tag and size identify a parameter value.
            let e = unsafe { header.cast::<clap_event_param_value>().read_unaligned() };
            // Parameters are device-wide; per-note targets are not declared.
            if e.note_id != -1 || e.key != -1 {
                return None;
            }
            Muz2EventKind::ParamValue {
                param: ParamIdx(u16::try_from(e.param_id).ok()?),
                value: e.value,
            }
        }
        CLAP_EVENT_MIDI if fits(size_of::<clap_event_midi>()) => {
            // SAFETY: the type tag and size identify a MIDI 1.0 message.
            let e = unsafe { header.cast::<clap_event_midi>().read_unaligned() };
            midi::midi1(e.port_index, e.data)?
        }
        CLAP_EVENT_MIDI2 if fits(size_of::<clap_event_midi2>()) => {
            // SAFETY: the type tag and size identify a MIDI 2.0 packet.
            let e = unsafe { header.cast::<clap_event_midi2>().read_unaligned() };
            midi::midi2(e.port_index, e.data)?
        }
        _ => return None,
    };
    Some(Muz2Event {
        offset: head.time,
        kind,
    })
}

/// # Safety
/// `list` must be null or a valid CLAP input event list.
unsafe fn for_each_event(list: *const clap_input_events, mut f: impl FnMut(Muz2Event)) {
    // SAFETY: per the function contract.
    unsafe {
        let Some(events) = list.as_ref() else { return };
        let (Some(size), Some(get)) = (events.size, events.get) else {
            return;
        };
        for index in 0..size(list) {
            let header = get(list, index);
            if !header.is_null()
                && let Some(event) = translate(header)
            {
                f(event);
            }
        }
    }
}

/// Raw channel pointers of one 32-bit port; mono ports repeat their channel.
///
/// # Safety
/// `buffer` must describe valid CLAP channel arrays.
unsafe fn stereo(buffer: &clap_audio_buffer) -> Option<[*mut f32; 2]> {
    if buffer.data32.is_null() || buffer.channel_count == 0 {
        return None;
    }
    // SAFETY: `data32` holds `channel_count` channel pointers.
    let (left, right) = unsafe {
        let left = *buffer.data32;
        let right = if buffer.channel_count > 1 {
            *buffer.data32.add(1)
        } else {
            left
        };
        (left, right)
    };
    (!left.is_null() && !right.is_null()).then_some([left, right])
}

unsafe extern "C" fn plugin_process(
    plugin: *const clap_plugin,
    process: *const clap_process,
) -> clap_process_status {
    guard(CLAP_PROCESS_ERROR, || {
        // SAFETY: host-provided pointers, valid for the duration of the call.
        let (Some(shared), Some(process)) = (unsafe { (shared(plugin), process.as_ref()) }) else {
            return CLAP_PROCESS_ERROR;
        };
        let frames = process.frames_count as usize;
        if process.audio_outputs_count == 0 || process.audio_outputs.is_null() {
            return CLAP_PROCESS_ERROR;
        }
        // SAFETY: at least one output port exists.
        let out_port = unsafe { &mut *process.audio_outputs };
        // SAFETY: the port was provided by the host.
        let Some(output) = (unsafe { stereo(out_port) }) else {
            return CLAP_PROCESS_ERROR;
        };
        let port = |index: u32| {
            if index >= process.audio_inputs_count || process.audio_inputs.is_null() {
                return None;
            }
            // SAFETY: `index` is within the host's input port array.
            unsafe { stereo(&*process.audio_inputs.add(index as usize)) }
        };
        let is_fx = shared.kind == Muz2PluginKind::Fx;
        let main_in = is_fx.then(|| port(0)).flatten();
        let side_in = is_fx.then(|| port(1)).flatten();

        // Channels beyond the declared pair stay silent.
        for channel in 2..out_port.channel_count as usize {
            // SAFETY: `channel` is within the port, with `frames` samples.
            unsafe {
                let data = *out_port.data32.add(channel);
                if !data.is_null() {
                    ptr::write_bytes(data, 0, frames);
                }
            }
        }
        out_port.constant_mask = 0;

        let rendered = shared.try_audio(|audio| {
            // SAFETY: the transport pointer is null or valid for this call.
            let transport = unsafe { process.transport.as_ref() }.and_then(|t| {
                let needed = CLAP_TRANSPORT_HAS_TEMPO | CLAP_TRANSPORT_HAS_BEATS_TIMELINE;
                (t.flags & needed == needed).then(|| HostTransport {
                    beats: t.song_pos_beats as f64 / CLAP_BEATTIME_FACTOR as f64,
                    bpm: t.tempo,
                })
            });
            audio.instance.set_transport(transport);
            // SAFETY: `process` owns `deferred`; `in_events` is the host's
            // event list for this block.
            unsafe {
                shared.replay_deferred(audio, process.frames_count);
                for_each_event(process.in_events, |event| {
                    audio.instance.push_event(event, process.frames_count);
                    if let Muz2EventKind::ParamValue { param, .. } = event.kind
                        && let Some(value) = audio.instance.param(param)
                    {
                        shared.store(param.0, value);
                    }
                });
            }
            if !audio.sidechain_latched
                && let Some(channels) = side_in
            {
                audio.sidechain_latched = channels.iter().any(|&data| {
                    // SAFETY: each input channel holds `frames` samples.
                    (0..frames).any(|i| unsafe { *data.add(i) } != 0.0)
                });
            }
            let side_in = side_in.filter(|_| audio.sidechain_latched);
            audio.instance.render_with(
                frames,
                |start, n, main, side| {
                    // SAFETY: host channels hold `frames` samples, `start + n`
                    // is within them, and the scratch arrays are distinct.
                    unsafe {
                        if let Some(source) = main_in {
                            for (from, to) in source.iter().zip(main) {
                                ptr::copy_nonoverlapping(from.add(start), to.as_mut_ptr(), n);
                            }
                        }
                        if let Some(source) = side_in {
                            for (from, to) in source.iter().zip(side) {
                                ptr::copy_nonoverlapping(from.add(start), to.as_mut_ptr(), n);
                            }
                        }
                    }
                    side_in.is_some()
                },
                |start, n, rendered| {
                    // A mono output receives the left channel only.
                    let channels = if output[0] == output[1] { 1 } else { 2 };
                    for (from, &to) in rendered.iter().zip(&output).take(channels) {
                        // SAFETY: in-place hosts alias inputs, but this chunk's
                        // inputs were already copied to scratch.
                        unsafe { ptr::copy_nonoverlapping(from.as_ptr(), to.add(start), n) };
                    }
                },
            );
        });
        if rendered.is_none() {
            for data in output {
                // SAFETY: each output channel holds `frames` samples.
                unsafe { ptr::write_bytes(data, 0, frames) };
            }
            // SAFETY: `process` owns `deferred`; `in_events` is the host's
            // event list for this block.
            unsafe { for_each_event(process.in_events, |event| shared.defer(event)) };
        }
        if shared.tail_changed.swap(false, Ordering::AcqRel) {
            // SAFETY: the extension id matches the vtable type.
            if let Some(changed) = unsafe { shared.host_extension::<clap_host_tail>(CLAP_EXT_TAIL) }
                .and_then(|ext| ext.changed)
            {
                // SAFETY: an audio-thread call, as the extension requires.
                unsafe { changed(shared.host) };
            }
        }
        CLAP_PROCESS_CONTINUE
    })
}

// ----------------------------------------------------------------------------
// Extensions
// ----------------------------------------------------------------------------

static AUDIO_PORTS: clap_plugin_audio_ports = clap_plugin_audio_ports {
    count: Some(audio_port_count),
    get: Some(audio_port_get),
};
static NOTE_PORTS: clap_plugin_note_ports = clap_plugin_note_ports {
    count: Some(note_port_count),
    get: Some(note_port_get),
};
static PARAMS: clap_plugin_params = clap_plugin_params {
    count: Some(params_count),
    get_info: Some(params_info),
    get_value: Some(params_value),
    value_to_text: Some(params_value_to_text),
    text_to_value: Some(params_text_to_value),
    flush: Some(params_flush),
};
static STATE: clap_plugin_state = clap_plugin_state {
    save: Some(state_save),
    load: Some(state_load),
};
static LATENCY: clap_plugin_latency = clap_plugin_latency {
    get: Some(latency_get),
};
static TAIL: clap_plugin_tail = clap_plugin_tail {
    get: Some(tail_get),
};

unsafe extern "C" fn latency_get(plugin: *const clap_plugin) -> u32 {
    // SAFETY: host-provided plugin pointer.
    unsafe { shared(plugin) }.map_or(0, |s| s.latency.load(Ordering::Acquire))
}

unsafe extern "C" fn tail_get(plugin: *const clap_plugin) -> u32 {
    // SAFETY: host-provided plugin pointer.
    unsafe { shared(plugin) }.map_or(0, |s| s.tail.load(Ordering::Acquire))
}

unsafe extern "C" fn plugin_extension(
    plugin: *const clap_plugin,
    id: *const c_char,
) -> *const c_void {
    // SAFETY: host-provided pointers.
    let Some(shared) = (unsafe { shared(plugin) }) else {
        return ptr::null();
    };
    if id.is_null() {
        return ptr::null();
    }
    // SAFETY: checked non-null; extension ids are NUL-terminated.
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_AUDIO_PORTS {
        ptr::from_ref(&AUDIO_PORTS).cast()
    } else if id == CLAP_EXT_NOTE_PORTS && shared.kind == Muz2PluginKind::Instrument {
        ptr::from_ref(&NOTE_PORTS).cast()
    } else if id == CLAP_EXT_PARAMS {
        ptr::from_ref(&PARAMS).cast()
    } else if id == CLAP_EXT_STATE {
        ptr::from_ref(&STATE).cast()
    } else if id == CLAP_EXT_LATENCY {
        ptr::from_ref(&LATENCY).cast()
    } else if id == CLAP_EXT_TAIL {
        ptr::from_ref(&TAIL).cast()
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn audio_port_count(plugin: *const clap_plugin, is_input: bool) -> u32 {
    // SAFETY: host-provided plugin pointer.
    match unsafe { shared(plugin) }.map(|s| s.kind) {
        Some(Muz2PluginKind::Instrument) => u32::from(!is_input),
        Some(Muz2PluginKind::Fx) => {
            if is_input {
                2
            } else {
                1
            }
        }
        None => 0,
    }
}

unsafe extern "C" fn audio_port_get(
    plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_audio_port_info,
) -> bool {
    // SAFETY: forwarded host arguments; `info` is writable when non-null.
    unsafe {
        if info.is_null() || index >= audio_port_count(plugin, is_input) {
            return false;
        }
        let name = match (is_input, index) {
            (false, _) => "out",
            (true, 0) => "in",
            (true, _) => "sidechain",
        };
        let mut port = clap_audio_port_info {
            id: index,
            name: [0; 256],
            flags: if index == 0 {
                CLAP_AUDIO_PORT_IS_MAIN
            } else {
                0
            },
            channel_count: 2,
            port_type: CLAP_PORT_STEREO.as_ptr(),
            in_place_pair: CLAP_INVALID_ID,
        };
        copy_name(&mut port.name, name);
        info.write(port);
    }
    true
}

unsafe extern "C" fn note_port_count(plugin: *const clap_plugin, is_input: bool) -> u32 {
    // SAFETY: host-provided plugin pointer.
    let instrument =
        unsafe { shared(plugin) }.is_some_and(|s| s.kind == Muz2PluginKind::Instrument);
    u32::from(instrument && is_input)
}

unsafe extern "C" fn note_port_get(
    plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_note_port_info,
) -> bool {
    // SAFETY: forwarded host arguments; `info` is writable when non-null.
    unsafe {
        if info.is_null() || index >= note_port_count(plugin, is_input) {
            return false;
        }
        let mut port = clap_note_port_info {
            id: 0,
            // Controllers, pitch wheel and aftertouch arrive as MIDI.
            supported_dialects: CLAP_NOTE_DIALECT_CLAP
                | CLAP_NOTE_DIALECT_MIDI
                | CLAP_NOTE_DIALECT_MIDI2,
            preferred_dialect: CLAP_NOTE_DIALECT_CLAP,
            name: [0; 256],
        };
        copy_name(&mut port.name, "notes");
        info.write(port);
    }
    true
}

unsafe extern "C" fn params_count(plugin: *const clap_plugin) -> u32 {
    // SAFETY: main-thread callback on a live plugin.
    unsafe {
        shared(plugin).map_or(0, |s| {
            let main: &Main = &*s.main.get();
            main.params.len() as u32
        })
    }
}

/// # Safety
/// Main-thread only, on a live plugin.
unsafe fn find_param<'a>(
    plugin: *const clap_plugin,
    id: clap_id,
) -> Option<(&'a Shared, ParamInfo)> {
    // SAFETY: per the function contract.
    unsafe {
        let shared = shared(plugin)?;
        let params = &(*shared.main.get()).params;
        let info = params.iter().find(|p| u32::from(p.index) == id)?;
        Some((shared, *info))
    }
}

unsafe extern "C" fn params_info(
    plugin: *const clap_plugin,
    index: u32,
    out: *mut clap_param_info,
) -> bool {
    guard(false, || {
        // SAFETY: main-thread callback; `out` is writable when non-null.
        unsafe {
            let Some(shared) = shared(plugin) else {
                return false;
            };
            let params = &(*shared.main.get()).params;
            let Some(p) = params.get(index as usize) else {
                return false;
            };
            if out.is_null() {
                return false;
            }
            let mut flags = 0;
            if p.automatable {
                flags |= CLAP_PARAM_IS_AUTOMATABLE;
            }
            if p.stepped {
                flags |= CLAP_PARAM_IS_STEPPED;
            }
            let mut info = clap_param_info {
                id: u32::from(p.index),
                flags,
                cookie: ptr::null_mut(),
                name: [0; 256],
                module: [0; 1024],
                min_value: p.min,
                max_value: p.max,
                default_value: p.default,
            };
            info.name[..p.name.len()].copy_from_slice(&p.name);
            out.write(info);
            true
        }
    })
}

unsafe extern "C" fn params_value(plugin: *const clap_plugin, id: clap_id, out: *mut f64) -> bool {
    guard(false, || {
        // SAFETY: main-thread callback; `out` is writable when non-null.
        unsafe {
            let Some((shared, info)) = find_param(plugin, id) else {
                return false;
            };
            let Some(value) = shared.value(info.index) else {
                return false;
            };
            if out.is_null() {
                return false;
            }
            out.write(f64::from(value));
            true
        }
    })
}

unsafe extern "C" fn params_value_to_text(
    plugin: *const clap_plugin,
    id: clap_id,
    value: f64,
    out: *mut c_char,
    capacity: u32,
) -> bool {
    guard(false, || {
        // SAFETY: main-thread callback; `out` holds `capacity` bytes.
        unsafe {
            if find_param(plugin, id).is_none() || out.is_null() || capacity == 0 {
                return false;
            }
            let buffer = std::slice::from_raw_parts_mut(out, capacity as usize);
            copy_name(buffer, &(value as f32).to_string());
            true
        }
    })
}

unsafe extern "C" fn params_text_to_value(
    plugin: *const clap_plugin,
    id: clap_id,
    text: *const c_char,
    out: *mut f64,
) -> bool {
    guard(false, || {
        // SAFETY: main-thread callback with a NUL-terminated `text`.
        unsafe {
            if find_param(plugin, id).is_none() || text.is_null() || out.is_null() {
                return false;
            }
            let parsed = CStr::from_ptr(text)
                .to_str()
                .ok()
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite());
            match parsed {
                Some(value) => {
                    out.write(value);
                    true
                }
                None => false,
            }
        }
    })
}

unsafe extern "C" fn params_flush(
    plugin: *const clap_plugin,
    input: *const clap_input_events,
    _output: *const clap_output_events,
) {
    guard((), || {
        // SAFETY: host-provided pointers, valid for this call.
        unsafe {
            let Some(shared) = shared(plugin) else { return };
            let done = shared.try_audio(|audio| {
                shared.replay_deferred(audio, 0);
                for_each_event(input, |event| {
                    if let Muz2EventKind::ParamValue { param, value } = event.kind {
                        audio.instance.queue_param(param, value);
                        if let Some(value) = audio.instance.param(param) {
                            shared.store(param.0, value);
                        }
                    }
                });
            });
            if done.is_none() {
                for_each_event(input, |event| {
                    if matches!(event.kind, Muz2EventKind::ParamValue { .. }) {
                        shared.defer(event);
                    }
                });
            }
        }
    });
}

unsafe extern "C" fn state_save(plugin: *const clap_plugin, stream: *const clap_ostream) -> bool {
    guard(false, || {
        // SAFETY: main-thread callback with a host-owned stream.
        unsafe {
            let (Some(shared), Some(write)) =
                (shared(plugin), stream.as_ref().and_then(|s| s.write))
            else {
                return false;
            };
            let Ok(bytes) = shared.current_state(&*shared.main.get()).to_chunk() else {
                return false;
            };
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let written = write(stream, rest.as_ptr().cast(), rest.len() as u64);
                if written <= 0 || written as u64 > rest.len() as u64 {
                    return false;
                }
                rest = &rest[written as usize..];
            }
            true
        }
    })
}

/// # Safety
/// `stream` must be a valid CLAP input stream.
unsafe fn read_all(stream: *const clap_istream) -> Option<Vec<u8>> {
    // SAFETY: per the function contract; `buffer` is writable for its length.
    unsafe {
        let read = stream.as_ref()?.read?;
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let n = read(stream, buffer.as_mut_ptr().cast(), buffer.len() as u64);
            if n == 0 {
                return Some(bytes);
            }
            let n = usize::try_from(n).ok().filter(|&n| n <= buffer.len())?;
            bytes.extend_from_slice(&buffer[..n]);
            if bytes.len() > MAX_STATE_BYTES {
                return None;
            }
        }
    }
}

unsafe extern "C" fn state_load(plugin: *const clap_plugin, stream: *const clap_istream) -> bool {
    guard(false, || {
        // SAFETY: main-thread callback with a host-owned stream.
        let (Some(shared), Some(bytes)) = (unsafe { (shared(plugin), read_all(stream)) }) else {
            return false;
        };
        let Ok((state, snapshot)) = Muz2ClapInstance::split_state(&bytes) else {
            return false;
        };
        let flags = {
            // SAFETY: main-thread callback; the borrow ends before host calls.
            let main = unsafe { &mut *shared.main.get() };
            let Ok(mut instance) =
                Muz2ClapInstance::from_state(shared.kind, state, main.sample_rate)
            else {
                return false;
            };
            // Tail measurement resets the candidate. Validate any active
            // snapshot afterwards, before replacing even a pending load.
            let tail = instance.measure_tail_frames();
            if main.active
                && let Some(section) = snapshot
                && let Err(error) = instance.restore_snapshot(section)
                && !matches!(
                    error,
                    crate::Muz2Error::Snapshot(muz_rt::SnapshotError::SampleRateMismatch { .. })
                )
            {
                return false;
            }
            let params = param_table(&instance);
            let defer = main.active
                && (params != main.params
                    || instance.latency_frames() != shared.latency.load(Ordering::Acquire));
            let next = PreparedState {
                instance,
                params,
                tail,
                // Activation rebuilds the kernel at the host's chosen rate.
                snapshot: snapshot
                    .filter(|_| defer || !main.active)
                    .map(<[u8]>::to_vec),
            };
            if defer {
                // CLAP ext/params.h requires the old layout and processor
                // to stay in service until deactivation. Coalesce rapid loads.
                // SAFETY: the host outlives the plugin.
                if unsafe { (*shared.host).request_restart }.is_none() {
                    return false;
                }
                if main.pending.replace(Box::new(next)).is_some() {
                    return true;
                }
                None
            } else {
                main.pending = None;
                Some(next.install(shared, main))
            }
        };
        if let Some(flags) = flags {
            shared.rescan(flags);
        } else {
            // SAFETY: the host outlives the plugin.
            unsafe {
                if let Some(restart) = (*shared.host).request_restart {
                    restart(shared.host);
                }
            }
        }
        true
    })
}

#[cfg(test)]
#[allow(non_snake_case)]
mod P_plugins_clap;
