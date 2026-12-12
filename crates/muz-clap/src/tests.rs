use super::*;
use clap_sys::{
    audio_buffer::clap_audio_buffer,
    events::*,
    ext::{audio_ports::*, note_ports::*, params::*, state::*},
    factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory},
    host::clap_host,
    plugin::clap_plugin,
    process::*,
    stream::{clap_istream, clap_ostream},
    version::CLAP_VERSION,
};
use muz_interchange::{
    DeviceState, MUZ2_FX_PLUGIN_ID, MUZ2_INSTRUMENT_PLUGIN_ID, NATIVE_DEVICE_TYPE_IDS,
};
use muz_kernels::{builtin_device_specs, instantiate_kernel};
use muz_rt::AudioBlock;
use muz_types::*;
use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
};

const RATE: u32 = 48_000;
const FRAMES: usize = 72_000;

fn device(type_id: &str, values: &[(u16, f32)]) -> DeviceInstanceSpec {
    let spec = builtin_device_specs()
        .into_iter()
        .find(|s| s.type_id == type_id)
        .unwrap();
    DeviceInstanceSpec {
        node_id: NodeId(3),
        path: type_id.into(),
        spec,
        param_values: values.iter().map(|&(i, v)| (ParamIdx(i), v)).collect(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

fn synth() -> DeviceInstanceSpec {
    device(
        "synth.studio",
        &[(0, -14.), (1, 2600.), (2, 1.4), (7, 0.22), (8, 1.7)],
    )
}

/// Instrument followed by its inserts. The high-pass carries parameter ids that
/// differ from the kernel registry's, as another schema catalog might.
fn chain() -> Vec<DeviceInstanceSpec> {
    let mut highpass = device("fx.hp", &[(0, 140.), (1, 0.9)]);
    highpass.spec.params[0].id = "cutoff".into();
    vec![
        synth(),
        highpass,
        device("fx.amp_crunch", &[(0, 2.4), (1, 3800.), (2, -4.)]),
        device("fx.comp", &[(0, -24.), (1, 3.5), (4, 3.)]),
        device("fx.gain", &[(0, -2.5)]),
    ]
}

const COMP: usize = 3;

/// `(on, off, key, velocity, engine voice slot)`: slots follow the engine's
/// default allocation, which takes an unused slot before a released one so
/// releases ring out.
const PHRASE: [(usize, usize, i16, f32, u16); 6] = [
    (0, 12_000, 60, 0.8, 0),
    (0, 12_000, 64, 0.7, 1),
    (0, 18_000, 67, 0.6, 2),
    (12_000, 30_000, 62, 0.9, 3),
    (18_000, 44_001, 71, 0.5, 4),
    (30_000, 60_000, 65, 0.75, 5),
];
/// `(frame, phrase note, semitone offset)`.
const BEND: (usize, usize, f64) = (20_123, 4, 0.37);
/// `(frame, device in chain, parameter, value)`.
const AUTOMATION: [(usize, usize, u16, f32); 3] = [
    (25_001, 0, 1, 900.),
    (33_333, COMP, 0, -31.),
    (50_000, 4, 0, -6.),
];

fn address(index: usize) -> NoteAddress {
    NoteAddress {
        note_id: index as i32,
        port: 0,
        channel: 0,
        key: PHRASE[index].2,
    }
}

/// Events for one device, at absolute frames, in order.
fn host_events(device: usize) -> Vec<(usize, Muz2EventKind)> {
    let mut events = Vec::new();
    if device == 0 {
        // Releases precede attacks on a shared frame.
        for (i, &(_, off, ..)) in PHRASE.iter().enumerate() {
            events.push((
                off,
                0,
                Muz2EventKind::NoteOff {
                    note: address(i),
                    velocity: 0.,
                },
            ));
        }
        for (i, &(on, _, _, velocity, _)) in PHRASE.iter().enumerate() {
            events.push((
                on,
                1,
                Muz2EventKind::NoteOn {
                    note: address(i),
                    velocity: f64::from(velocity),
                },
            ));
        }
        events.push((
            BEND.0,
            1,
            Muz2EventKind::NoteExpression {
                note: address(BEND.1),
                expression: Muz2Expression::Tuning,
                value: BEND.2,
            },
        ));
    }
    for &(at, target, param, value) in &AUTOMATION {
        if target == device {
            events.push((
                at,
                1,
                Muz2EventKind::ParamValue {
                    param: ParamIdx(param),
                    value: f64::from(value),
                },
            ));
        }
    }
    events.sort_by_key(|e| (e.0, e.1));
    events.into_iter().map(|(at, _, kind)| (at, kind)).collect()
}

/// The same performance written directly as engine gestures.
fn gestures(device: usize) -> Vec<GestureEvent> {
    let tone = |i: usize| DefId(100 + i as u64);
    host_events(device)
        .into_iter()
        .map(|(at, kind)| {
            let kind = match kind {
                Muz2EventKind::NoteOn { note, .. } => {
                    let i = note.note_id as usize;
                    GestureKind::NoteOn {
                        voice_slot: PHRASE[i].4,
                        voicing_id: tone(i),
                        tone_id: tone(i),
                        pitch_midi: f64::from(PHRASE[i].2),
                        velocity: PHRASE[i].3,
                    }
                }
                Muz2EventKind::NoteOff { note, .. } => {
                    let i = note.note_id as usize;
                    GestureKind::NoteOff {
                        voice_slot: PHRASE[i].4,
                        tone_id: tone(i),
                        release_velocity: 0.,
                    }
                }
                Muz2EventKind::NoteExpression { .. } => GestureKind::NoteGlide {
                    voice_slot: PHRASE[BEND.1].4,
                    voicing_id: tone(BEND.1),
                    tone_id: tone(BEND.1),
                    predecessor_tone_id: tone(BEND.1),
                    target_pitch_midi: f64::from(PHRASE[BEND.1].2) + BEND.2,
                    glide_frames: 0,
                    velocity: PHRASE[BEND.1].3,
                },
                // A host's parameter change glides as a live move does.
                Muz2EventKind::ParamValue { param, value } => live_param_gesture(
                    chain()[device]
                        .spec
                        .params
                        .iter()
                        .find(|p| p.index == param)
                        .map(|p| p.scale),
                    param,
                    value as f32,
                    RATE,
                ),
                _ => unreachable!("not in the phrase"),
            };
            GestureEvent {
                sample_offset: at as u32,
                kind,
            }
        })
        .collect()
}

type Stereo = [Vec<f32>; 2];

fn sidechain_signal() -> Stereo {
    let pulse = |i: usize| if i % 12_000 < 2_400 { 0.7 } else { 0.001 };
    let channel: Vec<f32> = (0..FRAMES).map(pulse).collect();
    [channel.clone(), channel]
}

/// Reference render: `muz-kernels` only, each device in one whole-length call.
fn render_direct(sidechain: Option<&Stereo>) -> Stereo {
    let mut signal: Stereo = [vec![0.; FRAMES], vec![0.; FRAMES]];
    for (index, instance) in chain().iter().enumerate() {
        let mut kernel = instantiate_kernel(instance, RATE).unwrap();
        kernel.reset(RATE);
        let mut out: Stereo = [vec![0.; FRAMES], vec![0.; FRAMES]];
        let side: Vec<&[f32]> = match sidechain {
            Some(s) if index == COMP => vec![&s[0], &s[1]],
            _ => Vec::new(),
        };
        let [left, right] = &mut out;
        let _ = kernel.process(
            TransportSlice {
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                start_frame: 0,
                frames: FRAMES as u32,
            },
            &gestures(index),
            &mut AudioBlock {
                inputs: &[&signal[0], &signal[1]],
                sidechain: &side,
                outputs: &mut [left, right],
                frames: FRAMES,
            },
        );
        signal = out;
    }
    signal
}

/// Deliberately awkward host block sizes.
fn blocks() -> impl Iterator<Item = (usize, usize)> {
    let mut start = 0;
    [64, 1, 333, 512, 4096, 255, 257, 1000]
        .into_iter()
        .cycle()
        .map_while(move |n| {
            let block = (start < FRAMES).then(|| (start, n.min(FRAMES - start)));
            start += n;
            block
        })
}

fn block_events(all: &[(usize, Muz2EventKind)], start: usize, n: usize) -> Vec<Muz2Event> {
    all.iter()
        .filter(|(at, _)| (start..start + n).contains(at))
        .map(|&(at, kind)| Muz2Event {
            offset: (at - start) as u32,
            kind,
        })
        .collect()
}

/// A plugin instance loaded purely from the interchange chunk.
fn hosted(instance: &DeviceInstanceSpec) -> Muz2ClapInstance {
    let kind = if instance.spec.category == DeviceCategory::Instrument {
        Muz2PluginKind::Instrument
    } else {
        Muz2PluginKind::Fx
    };
    let chunk = DeviceState::from_instance(instance).to_chunk().unwrap();
    let mut plugin = Muz2ClapInstance::new(kind, RATE).unwrap();
    plugin.load_state(&chunk).unwrap();
    assert_eq!(plugin.save_state().unwrap(), chunk);
    plugin
}

fn assert_null(rendered: &Stereo, reference: &Stereo) {
    let peak = |s: &Stereo| s.iter().flatten().fold(0_f32, |m, v| m.max(v.abs()));
    assert!(peak(reference) > 0.05, "reference is too quiet to null");
    let residual = rendered
        .iter()
        .flatten()
        .zip(reference.iter().flatten())
        .fold(0_f64, |m, (a, b)| m.max(f64::from((a - b).abs())));
    let dbfs = 20. * residual.log10();
    assert!(dbfs < -120., "residual {dbfs} dBFS");
    assert!(
        rendered
            .iter()
            .flatten()
            .map(|v| v.to_bits())
            .eq(reference.iter().flatten().map(|v| v.to_bits())),
        "render is not bit-exact"
    );
}

#[test]
fn plugin_identity_and_native_catalog_match_interchange() {
    assert_eq!(MUZ2_CLAP_INSTRUMENT_ID, MUZ2_INSTRUMENT_PLUGIN_ID);
    assert_eq!(MUZ2_CLAP_FX_ID, MUZ2_FX_PLUGIN_ID);
    // Structural: the interchange list is derived from the catalogue, so this
    // holds by construction whatever devices are added.
    assert!(
        NATIVE_DEVICE_TYPE_IDS
            .iter()
            .copied()
            .eq(muz_types::builtin_device_type_ids())
    );
    // Every catalogue device loads into Muz2.clap; devices that read an asset
    // load once given one and report a typed error without.
    struct Fixtures(std::path::PathBuf);
    impl Fixtures {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for Fixtures {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let fixtures = Fixtures(std::env::temp_dir().join(format!(
        "muz-clap-catalogue-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    std::fs::create_dir_all(fixtures.path()).unwrap();
    let tone: Vec<f32> = (0..4800).map(|n| (n as f32 * 0.05).sin() * 0.5).collect();
    let wav = fixtures.path().join("tone_c4.wav");
    muz_kernels::write_wav_stereo(&wav, RATE, &tone, &tone).unwrap();
    let sfz = fixtures.path().join("tone.sfz");
    std::fs::write(&sfz, "<region> sample=tone_c4.wav pitch_keycenter=60\n").unwrap();
    for spec in builtin_device_specs() {
        let kind = if Muz2PluginKind::Fx.accepts(spec.category) {
            Muz2PluginKind::Fx
        } else {
            Muz2PluginKind::Instrument
        };
        let mut instance = device(&spec.type_id, &[]);
        match Muz2ClapInstance::from_state(kind, DeviceState::from_instance(&instance), RATE) {
            Ok(_) => continue,
            Err(Muz2Error::Kernel(muz_kernels::KernelError::MissingAsset { type_id, .. })) => {
                let fixture = match type_id.as_str() {
                    "sampler.sfz" => sfz.as_path(),
                    "sampler.dir" => fixtures.path(),
                    "fx.convolution" => wav.as_path(),
                    other => panic!("no asset fixture for `{other}`"),
                };
                instance.asset_path = Some(fixture.to_str().unwrap().to_owned());
            }
            Err(e) => panic!("{}: {e}", spec.type_id),
        }
        Muz2ClapInstance::from_state(kind, DeviceState::from_instance(&instance), RATE)
            .unwrap_or_else(|e| panic!("{}: {e}", spec.type_id));
    }
}

#[allow(non_snake_case)]
mod E_registry_tests {
    use super::*;

    #[test]
    fn unknown_device_state_is_a_typed_error_not_a_silent_plugin() {
        let mut state = DeviceState::from_instance(&device("fx.gain", &[]));
        state.type_id = "fx.nonexistent".into();
        state.params.clear();
        assert!(matches!(
            Muz2ClapInstance::from_state(Muz2PluginKind::Fx, state, RATE),
            Err(Muz2Error::Kernel(
                muz_kernels::KernelError::UnknownDevice { .. }
            ))
        ));
    }

    #[test]
    fn missing_sfz_asset_is_a_typed_error_not_a_studio_synth() {
        let mut instance = device("sampler.sfz", &[]);
        instance.asset_path = Some("/nonexistent/dir/missing.sfz".into());
        let result = Muz2ClapInstance::from_state(
            Muz2PluginKind::Instrument,
            DeviceState::from_instance(&instance),
            RATE,
        );
        match result {
            Err(Muz2Error::Kernel(e)) => assert!(e.is_missing_external_asset(), "{e:?}"),
            Err(e) => panic!("unexpected error {e:?}"),
            Ok(_) => panic!("a missing SFZ must not load as a plugin"),
        }
    }
}

#[test]
fn stem_null_parity_through_safe_wrapper() {
    for external in [false, true] {
        let key = sidechain_signal();
        let reference = render_direct(external.then_some(&key));
        let devices = chain();
        let mut plugins: Vec<_> = devices.iter().map(hosted).collect();
        let events: Vec<_> = (0..devices.len()).map(host_events).collect();
        let mut rendered: Stereo = [Vec::new(), Vec::new()];
        for (start, n) in blocks() {
            let mut signal: Stereo = [vec![0.; n], vec![0.; n]];
            for (index, plugin) in plugins.iter_mut().enumerate() {
                let mut out: Stereo = [vec![9.; n], vec![9.; n]];
                let [left, right] = &mut out;
                plugin.process(
                    &block_events(&events[index], start, n),
                    (index > 0).then_some([&signal[0][..], &signal[1][..]]),
                    (external && index == COMP)
                        .then(|| [&key[0][start..start + n], &key[1][start..start + n]]),
                    [left, right],
                );
                signal = out;
            }
            for (all, block) in rendered.iter_mut().zip(signal) {
                all.extend(block);
            }
        }
        assert_null(&rendered, &reference);
        assert_eq!(plugins[0].param(ParamIdx(1)), Some(900.));
        assert!(
            plugins[0]
                .state()
                .params
                .iter()
                .any(|p| p.0 == 1 && p.2 == 900.)
        );
    }
}

#[test]
fn snapshot_resumes_exactly_and_reset_keeps_parameters() {
    let render = |plugin: &mut Muz2ClapInstance, events: &[Muz2Event], n: usize| {
        let mut out: Stereo = [vec![0.; n], vec![0.; n]];
        let [left, right] = &mut out;
        plugin.process(events, None, None, [left, right]);
        out
    };
    let events = host_events(0);
    let split = 21_000;
    let mut continuous = hosted(&synth());
    render(&mut continuous, &block_events(&events, 0, split), split);
    let mut resumed = hosted(&synth());
    render(&mut resumed, &block_events(&events, 0, split), split);
    // A flushed change that no block has consumed yet must survive too.
    continuous.queue_param(ParamIdx(1), 1500.);
    resumed.queue_param(ParamIdx(1), 1500.);
    let saved = resumed.save_state_with_snapshot().unwrap();

    let mut restored = Muz2ClapInstance::new(Muz2PluginKind::Instrument, RATE).unwrap();
    restored.load_state(&saved).unwrap();
    let rest = FRAMES - split;
    let tail = block_events(&events, split, rest);
    assert_null(
        &render(&mut restored, &tail, rest),
        &render(&mut continuous, &tail, rest),
    );

    // Wrong rate and damaged sections leave the instance untouched.
    let mut other = Muz2ClapInstance::new(Muz2PluginKind::Instrument, 44_100).unwrap();
    let before = other.state();
    assert!(matches!(
        other.load_state(&saved),
        Err(Muz2Error::Snapshot(_))
    ));
    assert!(restored.load_state(&saved[..saved.len() - 1]).is_err());
    assert_eq!(other.state(), before);

    // After reset the device equals a fresh one holding the current values.
    restored.reset();
    let mut fresh =
        Muz2ClapInstance::from_state(Muz2PluginKind::Instrument, restored.state(), RATE).unwrap();
    let head = block_events(&events, 0, split);
    assert_null(
        &render(&mut restored, &head, split),
        &render(&mut fresh, &head, split),
    );

    assert!(matches!(
        Muz2ClapInstance::new(Muz2PluginKind::Fx, RATE)
            .unwrap()
            .load_state(&saved),
        Err(Muz2Error::WrongPluginKind { .. })
    ));
}

#[test]
fn flooding_notes_never_strands_a_voice() {
    let mut plugin = hosted(&synth());
    let events: Vec<_> = (0..6000)
        .map(|i| Muz2Event {
            offset: 0,
            kind: Muz2EventKind::NoteOn {
                note: NoteAddress {
                    note_id: i,
                    port: 0,
                    channel: 0,
                    key: 40 + (i % 40) as i16,
                },
                velocity: 1.,
            },
        })
        .chain([Muz2Event {
            offset: 100,
            kind: Muz2EventKind::NoteOff {
                note: NoteAddress {
                    note_id: -1,
                    port: -1,
                    channel: -1,
                    key: -1,
                },
                velocity: 0.,
            },
        }])
        .collect();
    let mut left = vec![0.; 48_000];
    let mut right = vec![0.; 48_000];
    plugin.process(&events, None, None, [&mut left, &mut right]);
    assert!(left[..100].iter().any(|v| v.abs() > 0.01));
    assert!(left[24_000..].iter().all(|&v| v == 0.));
}

// ----------------------------------------------------------------------------
// C ABI
// ----------------------------------------------------------------------------

pub(crate) enum RawEvent {
    Note(clap_event_note),
    Expression(clap_event_note_expression),
    Param(clap_event_param_value),
    Midi(clap_event_midi),
    Midi2(clap_event_midi2),
}

/// The CLAP event a host sends for `kind`: controllers, pitch wheel and
/// aftertouch as MIDI 1.0 (7- and 14-bit), the pitch-wheel range as a MIDI 2.0
/// registered controller.
pub(crate) fn raw_event(offset: u32, kind: Muz2EventKind) -> RawEvent {
    let header = |size: usize, type_| clap_event_header {
        size: size as u32,
        time: offset,
        space_id: CLAP_CORE_EVENT_SPACE_ID,
        type_,
        flags: 0,
    };
    let midi = |status: u8, a: u8, b: u8| {
        RawEvent::Midi(clap_event_midi {
            header: header(size_of::<clap_event_midi>(), CLAP_EVENT_MIDI),
            port_index: 0,
            data: [status, a, b],
        })
    };
    let note_event = |type_, note: NoteAddress, velocity| {
        RawEvent::Note(clap_event_note {
            header: header(size_of::<clap_event_note>(), type_),
            note_id: note.note_id,
            port_index: note.port,
            channel: note.channel,
            key: note.key,
            velocity,
        })
    };
    match kind {
        Muz2EventKind::NoteOn { note, velocity } => note_event(CLAP_EVENT_NOTE_ON, note, velocity),
        Muz2EventKind::NoteOff { note, velocity } => {
            note_event(CLAP_EVENT_NOTE_OFF, note, velocity)
        }
        Muz2EventKind::NoteChoke { note } => note_event(CLAP_EVENT_NOTE_CHOKE, note, 0.),
        Muz2EventKind::NoteExpression {
            note,
            value,
            expression,
        } => RawEvent::Expression(clap_event_note_expression {
            header: header(
                size_of::<clap_event_note_expression>(),
                CLAP_EVENT_NOTE_EXPRESSION,
            ),
            expression_id: match expression {
                Muz2Expression::Volume => CLAP_NOTE_EXPRESSION_VOLUME,
                Muz2Expression::Pan => CLAP_NOTE_EXPRESSION_PAN,
                Muz2Expression::Tuning => CLAP_NOTE_EXPRESSION_TUNING,
                Muz2Expression::Vibrato => CLAP_NOTE_EXPRESSION_VIBRATO,
                Muz2Expression::Expression => CLAP_NOTE_EXPRESSION_EXPRESSION,
                Muz2Expression::Brightness => CLAP_NOTE_EXPRESSION_BRIGHTNESS,
                Muz2Expression::Pressure => CLAP_NOTE_EXPRESSION_PRESSURE,
            },
            note_id: note.note_id,
            port_index: note.port,
            channel: note.channel,
            key: note.key,
            value,
        }),
        Muz2EventKind::ParamValue { param, value } => RawEvent::Param(clap_event_param_value {
            header: header(size_of::<clap_event_param_value>(), CLAP_EVENT_PARAM_VALUE),
            param_id: param.0.into(),
            cookie: ptr::null_mut(),
            note_id: -1,
            port_index: -1,
            channel: -1,
            key: -1,
            value,
        }),
        Muz2EventKind::ControlChange { cc, value } => midi(0xB0, cc, (value * 127.0).round() as u8),
        Muz2EventKind::PitchWheel { value } => {
            let wheel = (8192.0 + value * 8192.0).round().clamp(0.0, 16_383.0) as u16;
            midi(0xE0, (wheel & 0x7F) as u8, (wheel >> 7) as u8)
        }
        Muz2EventKind::PolyPressure { note, value } if note.key < 0 => {
            midi(0xD0, (value * 127.0).round() as u8, 0)
        }
        Muz2EventKind::PolyPressure { note, value } => {
            midi(0xA0, note.key as u8, (value * 127.0).round() as u8)
        }
        Muz2EventKind::BendRange { semitones, cents } => RawEvent::Midi2(clap_event_midi2 {
            header: header(size_of::<clap_event_midi2>(), CLAP_EVENT_MIDI2),
            port_index: 0,
            data: [
                0x4020_0000,
                u32::from(semitones) << 25 | u32::from(cents) << 18,
                0,
                0,
            ],
        }),
    }
}

unsafe extern "C" fn event_count(list: *const clap_input_events) -> u32 {
    // SAFETY: `ctx` is the `Vec<RawEvent>` set up by `event_list`.
    unsafe { (&*(*list).ctx.cast::<Vec<RawEvent>>()).len() as u32 }
}

unsafe extern "C" fn event_get(
    list: *const clap_input_events,
    index: u32,
) -> *const clap_event_header {
    // SAFETY: as above; the host contract keeps `index` in range.
    let events = unsafe { &*(*list).ctx.cast::<Vec<RawEvent>>() };
    match &events[index as usize] {
        RawEvent::Note(e) => &e.header,
        RawEvent::Expression(e) => &e.header,
        RawEvent::Param(e) => &e.header,
        RawEvent::Midi(e) => &e.header,
        RawEvent::Midi2(e) => &e.header,
    }
}

pub(crate) fn event_list(events: &mut Vec<RawEvent>) -> clap_input_events {
    clap_input_events {
        ctx: ptr::from_mut(events).cast(),
        size: Some(event_count),
        get: Some(event_get),
    }
}

struct Input {
    bytes: Vec<u8>,
    position: usize,
}

/// Short reads and writes exercise the stream loops.
unsafe extern "C" fn read_some(stream: *const clap_istream, buffer: *mut c_void, size: u64) -> i64 {
    // SAFETY: `ctx` is an `Input`; `buffer` holds `size` bytes.
    unsafe {
        let input = &mut *(*stream).ctx.cast::<Input>();
        let n = (input.bytes.len() - input.position)
            .min(size as usize)
            .min(7);
        ptr::copy_nonoverlapping(
            input.bytes[input.position..].as_ptr(),
            buffer.cast::<u8>(),
            n,
        );
        input.position += n;
        n as i64
    }
}

unsafe extern "C" fn write_some(
    stream: *const clap_ostream,
    buffer: *const c_void,
    size: u64,
) -> i64 {
    // SAFETY: `ctx` is a `Vec<u8>`; `buffer` holds `size` bytes.
    unsafe {
        let n = (size as usize).min(5);
        (*(*stream).ctx.cast::<Vec<u8>>())
            .extend_from_slice(std::slice::from_raw_parts(buffer.cast::<u8>(), n));
        n as i64
    }
}

unsafe extern "C" fn no_extension(_: *const clap_host, _: *const c_char) -> *const c_void {
    ptr::null()
}

unsafe extern "C" fn ignore(_: *const clap_host) {}

static HOST_NAME: &CStr = c"test";

fn host() -> clap_host {
    clap_host {
        clap_version: CLAP_VERSION,
        host_data: ptr::null_mut(),
        name: HOST_NAME.as_ptr(),
        vendor: HOST_NAME.as_ptr(),
        url: HOST_NAME.as_ptr(),
        version: HOST_NAME.as_ptr(),
        get_extension: Some(no_extension),
        request_restart: Some(ignore),
        request_process: Some(ignore),
        request_callback: Some(ignore),
    }
}

/// # Safety
/// `plugin` must be live and implement `id` with the vtable type `T`.
unsafe fn extension<T>(plugin: *const clap_plugin, id: &CStr) -> Option<&'static T> {
    // SAFETY: per the function contract; the plugin's vtables are static.
    unsafe {
        (*plugin).get_extension.unwrap()(plugin, id.as_ptr())
            .cast::<T>()
            .as_ref()
    }
}

#[test]
fn c_abi_chain_nulls_against_kernels() {
    drive_host(blocks(), &mut Vec::new());
}

#[test]
#[ignore = "host deadline measurement, run alone without concurrent builds"]
fn host_deadlines() {
    for frames in [64usize, 127, 256, 512] {
        let mut samples = Vec::new();
        while samples.len() < 2_000 {
            drive_host(
                (0..FRAMES)
                    .step_by(frames)
                    .map(|at| (at, frames.min(FRAMES - at))),
                &mut samples,
            );
        }
        let missed = samples
            .iter()
            .filter(|(n, ns)| *ns * u128::from(RATE) > *n as u128 * 1_000_000_000)
            .count();
        samples.sort_unstable_by_key(|s| s.1);
        let count = samples.len();
        let at = |q: usize| samples[(count * q).div_ceil(1000) - 1].1 as f64 / 1e6;
        println!(
            "CLAP frames={frames} samples={count} p50_ms={:.6} p999_ms={:.6} max_ms={:.6} over_budget={missed}",
            at(500),
            at(999),
            at(1000)
        );
    }
}

fn drive_host(grid: impl Iterator<Item = (usize, usize)>, samples: &mut Vec<(usize, u128)>) {
    let host = host();
    let key = sidechain_signal();
    let reference = render_direct(None);
    // SAFETY: drives the exported ABI as a conforming host would, with every
    // pointer outliving the calls that use it.
    unsafe {
        let entry = &clap_entry;
        assert!(entry.init.unwrap()(c"".as_ptr()));
        let factory = entry.get_factory.unwrap()(CLAP_PLUGIN_FACTORY_ID.as_ptr())
            .cast::<clap_plugin_factory>();
        assert!(entry.get_factory.unwrap()(c"unknown".as_ptr()).is_null());
        assert_eq!((*factory).get_plugin_count.unwrap()(factory), 2);
        for (index, id) in [MUZ2_CLAP_INSTRUMENT_ID, MUZ2_CLAP_FX_ID]
            .into_iter()
            .enumerate()
        {
            let desc = (*factory).get_plugin_descriptor.unwrap()(factory, index as u32);
            assert_eq!(CStr::from_ptr((*desc).id).to_str(), Ok(id));
        }
        assert!((*factory).create_plugin.unwrap()(factory, &host, c"unknown".as_ptr()).is_null());

        let mut plugins = Vec::new();
        for (index, instance) in chain().iter().enumerate() {
            let instrument = index == 0;
            let id = if instrument {
                c"com.plausiblyreliable.muz2.instrument"
            } else {
                c"com.plausiblyreliable.muz2.fx"
            };
            let plugin = (*factory).create_plugin.unwrap()(factory, &host, id.as_ptr());
            assert!((*plugin).init.unwrap()(plugin));

            let ports: &clap_plugin_audio_ports = extension(plugin, CLAP_EXT_AUDIO_PORTS).unwrap();
            let count = ports.count.unwrap();
            assert_eq!(count(plugin, true), if instrument { 0 } else { 2 });
            assert_eq!(count(plugin, false), 1);
            let mut info = std::mem::zeroed::<clap_audio_port_info>();
            assert!(ports.get.unwrap()(plugin, 0, false, &mut info));
            assert_eq!(info.channel_count, 2);
            assert!(!ports.get.unwrap()(plugin, 1, false, &mut info));
            let notes = extension::<clap_plugin_note_ports>(plugin, CLAP_EXT_NOTE_PORTS);
            assert_eq!(notes.is_some(), instrument);
            if let Some(notes) = notes {
                assert_eq!(notes.count.unwrap()(plugin, true), 1);
                assert_eq!(notes.count.unwrap()(plugin, false), 0);
            }

            let state: &clap_plugin_state = extension(plugin, CLAP_EXT_STATE).unwrap();
            let chunk = DeviceState::from_instance(instance).to_chunk().unwrap();
            let mut input = Input {
                bytes: chunk.clone(),
                position: 0,
            };
            let stream = clap_istream {
                ctx: ptr::from_mut(&mut input).cast(),
                read: Some(read_some),
            };
            assert!(state.load.unwrap()(plugin, &stream));
            let mut saved = Vec::<u8>::new();
            let stream = clap_ostream {
                ctx: ptr::from_mut(&mut saved).cast(),
                write: Some(write_some),
            };
            assert!(state.save.unwrap()(plugin, &stream));
            assert_eq!(saved, chunk);

            let params: &clap_plugin_params = extension(plugin, CLAP_EXT_PARAMS).unwrap();
            assert_eq!(
                params.count.unwrap()(plugin) as usize,
                instance.spec.params.len()
            );
            let mut info = std::mem::zeroed::<clap_param_info>();
            assert!(params.get_info.unwrap()(plugin, 0, &mut info));
            let mut value = 0.;
            assert!(params.get_value.unwrap()(plugin, info.id, &mut value));
            assert_eq!(value, f64::from(instance.param_values[0].1));
            assert!((info.min_value..=info.max_value).contains(&value));
            let mut text = [0 as c_char; 32];
            assert!(params.value_to_text.unwrap()(
                plugin,
                info.id,
                value,
                text.as_mut_ptr(),
                32
            ));
            let mut parsed = 0.;
            assert!(params.text_to_value.unwrap()(
                plugin,
                info.id,
                text.as_ptr(),
                &mut parsed
            ));
            assert_eq!(parsed as f32, value as f32);
            assert!(!params.get_value.unwrap()(plugin, 999, &mut value));

            assert!((*plugin).activate.unwrap()(
                plugin,
                f64::from(RATE),
                1,
                4096
            ));
            assert!((*plugin).start_processing.unwrap()(plugin));
            plugins.push(plugin);
        }

        let events: Vec<_> = (0..plugins.len()).map(host_events).collect();
        let mut rendered: Stereo = [Vec::new(), Vec::new()];
        for (start, n) in grid {
            let mut nanos = 0;
            // One buffer pair for the whole chain: every effect runs in place.
            let mut signal: Stereo = [vec![9.; n], vec![9.; n]];
            // An unpatched sidechain port: the host supplies silence.
            let mut silent: Stereo = [vec![0.; n], vec![0.; n]];
            let mut channels = signal.each_mut().map(|c| c.as_mut_ptr());
            let mut side = silent.each_mut().map(|c| c.as_mut_ptr());
            let buffer = |data: &mut [*mut f32; 2]| clap_audio_buffer {
                data32: data.as_mut_ptr(),
                data64: ptr::null_mut(),
                channel_count: 2,
                latency: 0,
                constant_mask: 0,
            };
            for (index, &plugin) in plugins.iter().enumerate() {
                let mut raw: Vec<_> = block_events(&events[index], start, n)
                    .into_iter()
                    .map(|e| raw_event(e.offset, e.kind))
                    .collect();
                let list = event_list(&mut raw);
                let inputs = [buffer(&mut channels), buffer(&mut side)];
                let mut output = buffer(&mut channels);
                let process = clap_process {
                    steady_time: start as i64,
                    frames_count: n as u32,
                    transport: ptr::null(),
                    audio_inputs: inputs.as_ptr(),
                    audio_outputs: &mut output,
                    audio_inputs_count: if index == 0 { 0 } else { 2 },
                    audio_outputs_count: 1,
                    in_events: &list,
                    out_events: ptr::null(),
                };
                // Only the five actual host callbacks count toward this block.
                let now = std::time::Instant::now();
                let status = (*plugin).process.unwrap()(plugin, &process);
                nanos += now.elapsed().as_nanos();
                assert_eq!(status, CLAP_PROCESS_CONTINUE);
            }
            samples.push((n, nanos));
            for (all, block) in rendered.iter_mut().zip(signal) {
                all.extend(block);
            }
        }
        assert_null(&rendered, &reference);

        // Automation is visible to the host and persisted.
        let synth_plugin = plugins[0];
        let params: &clap_plugin_params = extension(synth_plugin, CLAP_EXT_PARAMS).unwrap();
        let mut value = 0.;
        assert!(params.get_value.unwrap()(synth_plugin, 1, &mut value));
        assert_eq!(value, 900.);
        let mut flush = vec![raw_event(
            0,
            Muz2EventKind::ParamValue {
                param: ParamIdx(1),
                value: 1234.,
            },
        )];
        params.flush.unwrap()(synth_plugin, &event_list(&mut flush), ptr::null());
        let state: &clap_plugin_state = extension(synth_plugin, CLAP_EXT_STATE).unwrap();
        let mut saved = Vec::<u8>::new();
        let stream = clap_ostream {
            ctx: ptr::from_mut(&mut saved).cast(),
            write: Some(write_some),
        };
        assert!(state.save.unwrap()(synth_plugin, &stream));
        let saved = DeviceState::from_chunk(&saved).unwrap();
        assert!(saved.params.iter().any(|p| p.0 == 1 && p.2 == 1234.));

        // A keyed compressor ducks once its sidechain port carries signal.
        let comp = plugins[COMP];
        (*comp).reset.unwrap()(comp);
        let n = 2_000;
        let run = |side_data: Option<&Stereo>| {
            (*comp).reset.unwrap()(comp);
            let mut input: Stereo = [vec![0.05; n], vec![0.05; n]];
            let mut out: Stereo = [vec![0.; n], vec![0.; n]];
            let mut side: Stereo = side_data.map_or_else(
                || [vec![0.; n], vec![0.; n]],
                |s| [s[0][..n].to_vec(), s[1][..n].to_vec()],
            );
            let mut in_ptrs = input.each_mut().map(|c| c.as_mut_ptr());
            let mut side_ptrs = side.each_mut().map(|c| c.as_mut_ptr());
            let mut out_ptrs = out.each_mut().map(|c| c.as_mut_ptr());
            let buffer = |data: &mut [*mut f32; 2]| clap_audio_buffer {
                data32: data.as_mut_ptr(),
                data64: ptr::null_mut(),
                channel_count: 2,
                latency: 0,
                constant_mask: 0,
            };
            let inputs = [buffer(&mut in_ptrs), buffer(&mut side_ptrs)];
            let mut output = buffer(&mut out_ptrs);
            let process = clap_process {
                steady_time: 0,
                frames_count: n as u32,
                transport: ptr::null(),
                audio_inputs: inputs.as_ptr(),
                audio_outputs: &mut output,
                audio_inputs_count: 2,
                audio_outputs_count: 1,
                in_events: ptr::null(),
                out_events: ptr::null(),
            };
            assert_eq!(
                (*comp).process.unwrap()(comp, &process),
                CLAP_PROCESS_CONTINUE
            );
            out[0][n - 1]
        };
        let unkeyed = run(None);
        let keyed = run(Some(&key));
        assert!(keyed < unkeyed * 0.5, "keyed {keyed}, unkeyed {unkeyed}");

        for plugin in plugins {
            (*plugin).stop_processing.unwrap()(plugin);
            (*plugin).deactivate.unwrap()(plugin);
            (*plugin).destroy.unwrap()(plugin);
        }
        entry.deinit.unwrap()();
    }
}

#[allow(non_snake_case)]
mod W_clap_events;
#[allow(non_snake_case)]
mod W_clap_roundtrip;
#[allow(non_snake_case)]
mod X_interchange_chain;
#[allow(non_snake_case)]
mod X_interchange_clap;
