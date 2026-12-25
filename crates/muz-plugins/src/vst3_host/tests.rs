//! Drives the real VST3 COM paths against an in-process plugin, with a fake
//! view so no display connection is ever opened.

use super::*;
use crate::host::MainThreadHost;
use crate::test_alloc::heap_ops_during;
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{DefId, GestureEvent, GestureKind, NodeId, ScoreTick, TransportSlice};
use std::cell::{Cell, RefCell};
use vst3::{ComRef, uid};

thread_local! {
    static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static QUIET: Cell<bool> = const { Cell::new(false) };
    /// Whether the controller maps the pitch wheel.
    static MAP_BEND: Cell<bool> = const { Cell::new(true) };
    /// What `getLatencySamples` reports.
    static LATENCY_SAMPLES: Cell<u32> = const { Cell::new(32) };
}

fn log(line: impl FnOnce() -> String) {
    if !QUIET.get() {
        LOG.with_borrow_mut(|l| l.push(line()));
    }
}

fn take_log() -> Vec<String> {
    LOG.with_borrow_mut(std::mem::take)
}

const CID: TUID = uid(0x0102_0304, 0x0506_0708, 0x090A_0B0C, 0x0D0E_0F10);
const CID_HEX: &str = "0102030405060708090A0B0C0D0E0F10";

fn copy_c(text: &str, out: &mut [c_char]) {
    for (slot, byte) in out.iter_mut().zip(text.bytes()) {
        *slot = byte as c_char;
    }
}

/// Single-component effect: output = input * gain.
struct Plugin {
    gain: Cell<f64>,
    handler: Cell<*mut IComponentHandler>,
}

impl Class for Plugin {
    type Interfaces = (IComponent, IAudioProcessor, IEditController, IMidiMapping);
}

impl IMidiMappingTrait for Plugin {
    unsafe fn getMidiControllerAssignment(
        &self,
        bus: int32,
        channel: int16,
        number: CtrlNumber,
        id: *mut ParamID,
    ) -> tresult {
        // CC 1 drives a listed parameter; the wheel drives an unlisted one.
        let target = match (bus, channel, number) {
            (0, 0, 1) => 22,
            (0, 0, 129) if MAP_BEND.get() => 99,
            _ => return kResultFalse,
        };
        unsafe { *id = target };
        kResultOk
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        log(|| "drop".into());
    }
}

impl IPluginBaseTrait for Plugin {
    unsafe fn initialize(&self, context: *mut FUnknown) -> tresult {
        let name = unsafe { ComRef::from_raw(context) }
            .and_then(|c| c.cast::<IHostApplication>())
            .map(|host| {
                let mut name: String128 = [0; 128];
                unsafe { host.getName(&mut name) };
                wide_string(&name)
            });
        log(|| format!("initialize host={}", name.unwrap_or_default()));
        kResultOk
    }

    unsafe fn terminate(&self) -> tresult {
        log(|| "terminate".into());
        kResultOk
    }
}

impl IComponentTrait for Plugin {
    unsafe fn getControllerClassId(&self, _: *mut TUID) -> tresult {
        kNotImplemented
    }
    unsafe fn setIoMode(&self, _: IoMode) -> tresult {
        kResultOk
    }
    unsafe fn getBusCount(&self, media: MediaType, _: BusDirection) -> int32 {
        i32::from(media == MediaTypes_::kAudio as MediaType)
    }
    unsafe fn getBusInfo(
        &self,
        _: MediaType,
        _: BusDirection,
        _: int32,
        bus: *mut BusInfo,
    ) -> tresult {
        unsafe { (*bus).channelCount = 2 };
        kResultOk
    }
    unsafe fn getRoutingInfo(&self, _: *mut RoutingInfo, _: *mut RoutingInfo) -> tresult {
        kNotImplemented
    }
    unsafe fn activateBus(&self, _: MediaType, _: BusDirection, _: int32, _: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setActive(&self, state: TBool) -> tresult {
        log(|| format!("setActive {state}"));
        kResultOk
    }
    unsafe fn setState(&self, state: *mut IBStream) -> tresult {
        let stream = unsafe { ComRef::from_raw(state) }.unwrap();
        let mut bytes = [0_u8; 8];
        let mut read = 0;
        unsafe { stream.read(bytes.as_mut_ptr().cast(), 8, &mut read) };
        if read != 8 {
            return kResultFalse;
        }
        self.gain.set(f64::from_le_bytes(bytes));
        kResultOk
    }
    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        let stream = unsafe { ComRef::from_raw(state) }.unwrap();
        let mut bytes = self.gain.get().to_le_bytes();
        unsafe { stream.write(bytes.as_mut_ptr().cast(), 8, ptr::null_mut()) };
        kResultOk
    }
}

impl IAudioProcessorTrait for Plugin {
    unsafe fn setBusArrangements(
        &self,
        inputs: *mut SpeakerArrangement,
        _: int32,
        outputs: *mut SpeakerArrangement,
        _: int32,
    ) -> tresult {
        let (i, o) = unsafe { (*inputs, *outputs) };
        log(|| format!("arrangements {i} {o}"));
        kResultOk
    }
    unsafe fn getBusArrangement(
        &self,
        _: BusDirection,
        _: int32,
        arrangement: *mut SpeakerArrangement,
    ) -> tresult {
        unsafe { *arrangement = SpeakerArr::kStereo };
        kResultOk
    }
    unsafe fn canProcessSampleSize(&self, _: int32) -> tresult {
        kResultOk
    }
    unsafe fn getLatencySamples(&self) -> uint32 {
        LATENCY_SAMPLES.get()
    }
    unsafe fn setupProcessing(&self, setup: *mut ProcessSetup) -> tresult {
        let setup = unsafe { &*setup };
        log(|| format!("setup {} {}", setup.sampleRate, setup.maxSamplesPerBlock));
        kResultOk
    }
    unsafe fn setProcessing(&self, state: TBool) -> tresult {
        log(|| format!("setProcessing {state}"));
        kNotImplemented
    }
    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        let data = unsafe { &mut *data };
        if let Some(changes) = unsafe { ComRef::from_raw(data.inputParameterChanges) } {
            for i in 0..unsafe { changes.getParameterCount() } {
                let queue = unsafe { ComRef::from_raw(changes.getParameterData(i)) }.unwrap();
                let id = unsafe { queue.getParameterId() };
                for p in 0..unsafe { queue.getPointCount() } {
                    let (mut offset, mut value) = (0, 0.0);
                    unsafe { queue.getPoint(p, &mut offset, &mut value) };
                    if id == 11 {
                        self.gain.set(value);
                    }
                    log(|| format!("{offset} param {id} {value}"));
                }
            }
        }
        if let Some(events) = unsafe { ComRef::from_raw(data.inputEvents) } {
            for i in 0..unsafe { events.getEventCount() } {
                let mut event: Event = unsafe { std::mem::zeroed() };
                unsafe { events.getEvent(i, &mut event) };
                let at = event.sampleOffset;
                let kind = u32::from(event.r#type);
                unsafe {
                    if kind == Event_::EventTypes_::kNoteOnEvent {
                        let n = event.__field0.noteOn;
                        log(|| format!("{at} on {} {}", n.pitch, n.tuning));
                    } else if kind == Event_::EventTypes_::kNoteOffEvent {
                        let n = event.__field0.noteOff;
                        log(|| format!("{at} off {}", n.pitch));
                    } else {
                        let n = event.__field0.noteExpressionValue;
                        log(|| format!("{at} tune {}", n.value));
                    }
                }
            }
        }
        let context = unsafe { &*data.processContext };
        assert!(context.tempo > 0.0);
        let input = unsafe { (*data.inputs).__field0.channelBuffers32 };
        let output = unsafe { (*data.outputs).__field0.channelBuffers32 };
        for c in 0..2 {
            for i in 0..data.numSamples as usize {
                unsafe {
                    *(*output.add(c)).add(i) = *(*input.add(c)).add(i) * self.gain.get() as f32;
                }
            }
        }
        // Report a stepped meter back through the host's output changes.
        if let Some(out) = unsafe { ComRef::from_raw(data.outputParameterChanges) } {
            let id = 22;
            let mut index = 0;
            let queue = unsafe { out.addParameterData(&id, &mut index) };
            if let Some(queue) = unsafe { ComRef::from_raw(queue) } {
                unsafe { queue.addPoint(3, 0.5, &mut index) };
            }
        }
        kResultOk
    }
    unsafe fn getTailSamples(&self) -> uint32 {
        0
    }
}

impl IEditControllerTrait for Plugin {
    unsafe fn setComponentState(&self, _: *mut IBStream) -> tresult {
        log(|| "setComponentState".into());
        kResultOk
    }
    unsafe fn setState(&self, state: *mut IBStream) -> tresult {
        let stream = unsafe { ComRef::from_raw(state) }.unwrap();
        let mut byte = 0_u8;
        unsafe { stream.read(ptr::from_mut(&mut byte).cast(), 1, ptr::null_mut()) };
        log(|| format!("controller.setState {byte}"));
        kResultOk
    }
    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        let stream = unsafe { ComRef::from_raw(state) }.unwrap();
        let mut byte = 9_u8;
        unsafe { stream.write(ptr::from_mut(&mut byte).cast(), 1, ptr::null_mut()) };
        kResultOk
    }
    unsafe fn getParameterCount(&self) -> int32 {
        2
    }
    unsafe fn getParameterInfo(&self, index: int32, info: *mut ParameterInfo) -> tresult {
        let info = unsafe { &mut *info };
        (info.id, info.stepCount) = [(11, 0), (22, 4)][index as usize];
        info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate;
        info.defaultNormalizedValue = if index == 0 { 1.0 } else { 0.0 };
        for (slot, unit) in info.title.iter_mut().zip("Gain".encode_utf16()) {
            *slot = unit;
        }
        kResultOk
    }
    unsafe fn getParamStringByValue(
        &self,
        _: ParamID,
        _: ParamValue,
        _: *mut String128,
    ) -> tresult {
        kNotImplemented
    }
    unsafe fn getParamValueByString(
        &self,
        _: ParamID,
        _: *mut TChar,
        _: *mut ParamValue,
    ) -> tresult {
        kNotImplemented
    }
    unsafe fn normalizedParamToPlain(&self, _: ParamID, v: ParamValue) -> ParamValue {
        v
    }
    unsafe fn plainParamToNormalized(&self, _: ParamID, v: ParamValue) -> ParamValue {
        v
    }
    unsafe fn getParamNormalized(&self, _: ParamID) -> ParamValue {
        0.0
    }
    unsafe fn setParamNormalized(&self, id: ParamID, value: ParamValue) -> tresult {
        log(|| format!("controller.set {id} {value}"));
        kResultOk
    }
    unsafe fn setComponentHandler(&self, handler: *mut IComponentHandler) -> tresult {
        self.handler.set(handler);
        kResultOk
    }
    unsafe fn createView(&self, _: FIDString) -> *mut IPlugView {
        // Simulate a knob turn as soon as the UI exists.
        if let Some(handler) = unsafe { ComRef::from_raw(self.handler.get()) } {
            unsafe { handler.performEdit(22, 0.75) };
        }
        ComWrapper::new(View {
            frame: Cell::new(ptr::null_mut()),
        })
        .to_com_ptr::<IPlugView>()
        .map_or(ptr::null_mut(), ComPtr::into_raw)
    }
}

struct View {
    frame: Cell<*mut IPlugFrame>,
}

impl Class for View {
    type Interfaces = (IPlugView,);
}

impl IPlugViewTrait for View {
    unsafe fn isPlatformTypeSupported(&self, kind: FIDString) -> tresult {
        let kind = unsafe { std::ffi::CStr::from_ptr(kind) };
        if kind == c"X11EmbedWindowID" {
            kResultOk
        } else {
            kResultFalse
        }
    }
    unsafe fn attached(&self, parent: *mut c_void, _: FIDString) -> tresult {
        log(|| format!("view.attached {}", parent as usize));
        // Plugins commonly ask for their size from inside `attached`.
        if let Some(frame) = unsafe { ComRef::from_raw(self.frame.get()) } {
            let mut rect = view_rect(EditorRect {
                width: 500,
                height: 300,
            });
            unsafe { frame.resizeView(ptr::null_mut(), &mut rect) };
        }
        kResultOk
    }
    unsafe fn removed(&self) -> tresult {
        log(|| "view.removed".into());
        kResultOk
    }
    unsafe fn onWheel(&self, _: f32) -> tresult {
        kResultFalse
    }
    unsafe fn onKeyDown(&self, _: char16, _: int16, _: int16) -> tresult {
        kResultFalse
    }
    unsafe fn onKeyUp(&self, _: char16, _: int16, _: int16) -> tresult {
        kResultFalse
    }
    unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
        unsafe {
            *size = view_rect(EditorRect {
                width: 400,
                height: 200,
            })
        };
        kResultOk
    }
    unsafe fn onSize(&self, size: *mut ViewRect) -> tresult {
        let rect = editor_rect(unsafe { &*size });
        log(|| format!("view.onSize {} {}", rect.width, rect.height));
        kResultOk
    }
    unsafe fn onFocus(&self, _: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setFrame(&self, frame: *mut IPlugFrame) -> tresult {
        self.frame.set(frame);
        log(|| format!("view.setFrame {}", !frame.is_null()));
        kResultOk
    }
    unsafe fn canResize(&self) -> tresult {
        kResultFalse
    }
    unsafe fn checkSizeConstraint(&self, _: *mut ViewRect) -> tresult {
        kResultOk
    }
}

struct Factory;

impl Class for Factory {
    type Interfaces = (IPluginFactory,);
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, _: *mut PFactoryInfo) -> tresult {
        kNotImplemented
    }
    unsafe fn countClasses(&self) -> int32 {
        1
    }
    unsafe fn getClassInfo(&self, _: int32, info: *mut PClassInfo) -> tresult {
        let info = unsafe { &mut *info };
        info.cid = CID;
        copy_c(AUDIO_CLASS, &mut info.category);
        copy_c("Gain", &mut info.name);
        kResultOk
    }
    unsafe fn createInstance(
        &self,
        cid: FIDString,
        iid: FIDString,
        obj: *mut *mut c_void,
    ) -> tresult {
        if unsafe { *cid.cast::<TUID>() } != CID {
            return kNoInterface;
        }
        assert_eq!(unsafe { *iid.cast::<[u8; 16]>() }, IComponent::IID);
        let object = ComWrapper::new(Plugin {
            gain: Cell::new(1.0),
            handler: Cell::new(ptr::null_mut()),
        });
        unsafe {
            *obj = object.to_com_ptr::<IComponent>().unwrap().into_raw().cast();
        }
        kResultOk
    }
}

fn module() -> Vst3Module {
    let factory = ComWrapper::new(Factory)
        .to_com_ptr::<IPluginFactory>()
        .unwrap();
    Vst3Module::from_factory(factory, None)
}

#[test]
fn factory_scan_reads_classes_and_params() {
    let module = module();
    let classes = module.classes();
    let found = scan_classes(Some(&module), &classes, "/test/Gain.vst3");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].bundle_id, CID_HEX);
    assert_eq!(found[0].format(), Some(crate::PluginFormat::Vst3));
    let spec = &found[0].spec;
    assert_eq!(spec.type_id, format!("vst3:{CID_HEX}"));
    assert_eq!((spec.audio_in_channels, spec.audio_out_channels), (2, 2));
    let params: Vec<_> = spec
        .params
        .iter()
        .map(|p| (p.id.as_str(), p.label.as_str(), p.scale, p.default_value))
        .collect();
    assert_eq!(
        params,
        [
            ("11", "Gain", ParamScale::Linear { min: 0.0, max: 1.0 }, 1.0),
            ("22", "Gain", ParamScale::Stepped { steps: 5 }, 0.0),
        ]
    );
    assert_eq!(
        take_log(),
        [
            "initialize host=mz",
            "setComponentState",
            "terminate",
            "drop"
        ]
    );
}

#[test]
fn bundle_moduleinfo_is_scanned_without_a_binary() {
    let dir = tempfile::tempdir().unwrap();
    let resources = dir.path().join("Synth.vst3/Contents/Resources");
    std::fs::create_dir_all(&resources).unwrap();
    let info = format!(
        r#"{{
  // written by a module info tool
  "Name": "Synth, \"quoted\" ,]",
  "Classes": [
    {{ "CID": "{CID_HEX}", "Category": "Audio Module Class", "Name": "Synth",
       "Sub Categories": [ "Instrument", "Synth", ], }},
    {{ "CID": "00000000000000000000000000000001",
       "Category": "Component Controller Class", /* ignored */ }},
    {{ "CID": "bad", "Category": "Audio Module Class" }},
  ],
}}"#
    );
    std::fs::write(resources.join("moduleinfo.json"), info).unwrap();
    let found = crate::scan_plugin_paths(&[dir.path().to_path_buf()]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].bundle_id, CID_HEX);
    let spec = &found[0].spec;
    assert_eq!(spec.category, DeviceCategory::ExternalPlugin);
    assert_eq!((spec.audio_in_channels, spec.audio_out_channels), (0, 2));
    assert!(spec.params.is_empty() && !spec.supports_exact_checkpoint);
}

#[test]
fn relaxed_json_keeps_strings_intact() {
    assert_eq!(
        relax_json("{\"a\": \"//,}\", /* x, */ \"b\": [1, // y\n ],}"),
        "{\"a\": \"//,}\",   \"b\": [1 \n ]}"
    );
}

#[test]
fn lifecycle_audio_state_and_teardown() {
    let module = module();
    let mut host = MainThreadHost::new();
    let controller = Vst3Controller::from_module(&module, CID_HEX).unwrap();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(3), 5)
        .unwrap();
    assert_eq!(kernel.latency_frames(), 32);
    host.push_param(
        handle,
        ParamEvent {
            param: ParamIdx(0),
            value: 0.5,
            sample_offset: 0,
        },
    )
    .unwrap();
    assert_eq!(
        take_log(),
        [
            "initialize host=mz",
            "setComponentState",
            "arrangements 3 3",
            "setup 48000 256",
            "setActive 1",
            "controller.set 11 0.5",
        ]
    );

    let events = [
        GestureEvent {
            sample_offset: 5,
            kind: GestureKind::ParamSet {
                param: ParamIdx(1),
                value: 2.0,
            },
        },
        GestureEvent {
            sample_offset: 8,
            kind: GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.25,
                velocity: 0.8,
            },
        },
        GestureEvent {
            sample_offset: 9,
            kind: GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(2),
                tone_id: DefId(2),
                predecessor_tone_id: DefId(1),
                target_pitch_midi: 72.25,
                glide_frames: 0,
                velocity: 0.8,
            },
        },
        GestureEvent {
            sample_offset: 20,
            kind: GestureKind::NoteOff {
                voice_slot: 0,
                tone_id: DefId(2),
                release_velocity: 0.0,
            },
        },
    ];
    let input = vec![0.5_f32; 128];
    let (mut left, mut right) = (vec![0.0; 128], vec![0.0; 128]);
    let transport = TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(5_120),
        start_frame: 0,
        frames: 128,
    };
    let mut render = |kernel: &mut crate::HostedPluginKernel| {
        let mut outputs = [&mut left[..], &mut right[..]];
        let mut audio = AudioBlock {
            inputs: &[&input, &input],
            sidechain: &[],
            outputs: &mut outputs,
            frames: 128,
        };
        let _ = kernel.process(transport, &events, &mut audio);
        (left[0], right[127])
    };
    assert_eq!(render(&mut kernel), (0.25, 0.25));
    assert_eq!(
        take_log(),
        [
            "setProcessing 1",
            "0 param 11 0.5",
            "5 param 22 0.5",
            "8 on 60 25",
            "9 tune 0.55",
            "20 off 60",
        ]
    );

    QUIET.set(true);
    assert_eq!(
        heap_ops_during(|| {
            render(&mut kernel);
        }),
        0
    );
    QUIET.set(false);

    let mut feedback = Vec::new();
    host.drain_output_params(handle, |e| {
        feedback.push((e.param.0, e.value, e.sample_offset))
    })
    .unwrap();
    assert_eq!(feedback, [(1, 2.0, 3), (1, 2.0, 3)]);
    take_log();

    let state = host.save_state(handle).unwrap();
    assert_eq!(&state[..8], b"MZV3\x08\0\0\0");
    assert_eq!(state.len(), 17);
    host.load_state(handle, &state).unwrap();
    assert_eq!(take_log(), ["setComponentState", "controller.setState 9"]);
    assert_eq!(
        host.load_state(handle, b"junk"),
        Err(HostError::StateFailed)
    );

    kernel.reset(48_000);
    assert_eq!(take_log(), ["setProcessing 0"]);
    drop(kernel);
    host.unload(handle).unwrap();
    assert_eq!(take_log(), ["setActive 0", "terminate", "drop"]);
}

#[test]
fn editor_contract_and_ui_edits() {
    let module = module();
    let mut host = MainThreadHost::new();
    let controller = Vst3Controller::from_module(&module, CID_HEX).unwrap();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(3), 5)
        .unwrap();
    take_log();

    assert_eq!(
        host.open_editor(handle, ParentWindowHandle::WaylandSurface(4)),
        Err(HostError::Editor(EditorError::UnsupportedWindowApi))
    );
    let rect = host
        .open_editor(handle, ParentWindowHandle::X11Window(55))
        .unwrap();
    assert_eq!((rect.width, rect.height), (400, 200));
    assert_eq!(take_log(), ["view.setFrame true", "view.attached 55"]);
    let resized = host.idle().unwrap();
    assert_eq!(resized[0].1.width, 500);
    assert_eq!(take_log(), ["view.onSize 500 300"]);
    assert_eq!(
        host.resize_editor(
            handle,
            EditorRect {
                width: 10,
                height: 10
            }
        ),
        Err(HostError::Editor(EditorError::NotResizable))
    );

    // The UI edit reaches both observers and the processor.
    let mut edits = Vec::new();
    host.drain_output_params(handle, |e| edits.push((e.param.0, e.value)))
        .unwrap();
    assert!(edits.contains(&(1, 3.0)), "{edits:?}");
    let (mut left, mut right) = (vec![0.0; 16], vec![0.0; 16]);
    take_log();
    let _ = kernel.process(
        TransportSlice {
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(640),
            start_frame: 0,
            frames: 16,
        },
        &[],
        &mut AudioBlock {
            inputs: &[],
            sidechain: &[],
            outputs: &mut [&mut left, &mut right],
            frames: 16,
        },
    );
    assert!(take_log().contains(&"0 param 22 0.75".to_owned()));
    drop(kernel);
    assert_eq!(take_log(), ["setProcessing 0"]);

    host.close_editor(handle).unwrap();
    assert_eq!(take_log(), ["view.removed", "view.setFrame false"]);
    host.unload(handle).unwrap();
}

fn midi_block(map_bend: bool) -> Vec<String> {
    let gesture = |sample_offset, kind| GestureEvent {
        sample_offset,
        kind,
    };
    let events = [
        gesture(0, note_on()),
        gesture(1, GestureKind::ControlChange { cc: 1, value: 1.0 }),
        gesture(2, GestureKind::ControlChange { cc: 64, value: 1.0 }),
        gesture(3, GestureKind::PitchBend { semitones: 2.0 }),
        gesture(4, GestureKind::Keyswitch { key: 24 }),
    ];
    play(map_bend, &events)
}

fn note_on() -> GestureKind {
    GestureKind::NoteOn {
        voice_slot: 0,
        voicing_id: DefId(1),
        tone_id: DefId(1),
        pitch_midi: 60.0,
        velocity: 1.0,
    }
}

/// The calls a 128-frame block of `events` makes, which a second such block
/// makes without touching the heap.
fn play(map_bend: bool, events: &[GestureEvent]) -> Vec<String> {
    MAP_BEND.set(map_bend);
    let module = module();
    let mut host = MainThreadHost::new();
    let controller = Vst3Controller::from_module(&module, CID_HEX).unwrap();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(3), 5)
        .unwrap();
    take_log();
    let (mut left, mut right) = (vec![0.0; 128], vec![0.0; 128]);
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[],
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
    let _ = kernel.process(transport, events, &mut audio);
    let log = take_log();
    QUIET.set(true);
    assert_eq!(
        heap_ops_during(|| {
            let _ = kernel.process(transport, events, &mut audio);
        }),
        0
    );
    QUIET.set(false);
    MAP_BEND.set(true);
    log
}

/// A tuning curve is note expression every 64 frames, after its note-on and
/// before its note-off.
#[test]
fn a_tuning_curve_is_note_expression_at_the_control_rate() {
    let at = |sample_offset, kind| GestureEvent {
        sample_offset,
        kind,
    };
    let events = [
        at(0, note_on()),
        at(
            0,
            GestureKind::VoiceExpressionRamp {
                voice_slot: 0,
                param: muz_types::ParamIdx(3),
                target: 60.0,
                duration_frames: 120,
            },
        ),
        at(
            120,
            GestureKind::NoteOff {
                voice_slot: 0,
                tone_id: DefId(1),
                release_velocity: 0.0,
            },
        ),
    ];
    assert_eq!(
        play(true, &events)[1..],
        [
            "0 on 60 0".to_owned(),
            format!("64 tune {}", 0.5 + 32.0 / 240.0),
            "120 tune 0.75".to_owned(),
            "120 off 60".to_owned(),
        ]
    );
}

#[test]
fn midi_reaches_mapped_parameters_and_keyswitches_become_notes() {
    assert_eq!(
        midi_block(true),
        [
            "setProcessing 1",
            "1 param 22 1",
            "3 param 99 1",
            "0 on 60 0",
            "4 on 24 0",
            "68 off 24",
        ]
    );
    // Without a wheel mapping the bend becomes tuning expression.
    assert_eq!(
        midi_block(false),
        [
            "setProcessing 1",
            "1 param 22 1",
            "0 on 60 0",
            // 0.5 + 2 / 240.
            "3 tune 0.5083333333333333",
            "4 on 24 0",
            "68 off 24",
        ]
    );
}

#[test]
fn state_files_in_every_encoding_and_parameter_summaries() {
    let module = module();
    let mut host = MainThreadHost::new();
    let controller = Vst3Controller::from_module(&module, CID_HEX).unwrap();
    let handle = host.attach(Box::new(controller)).unwrap();

    let summaries = host.param_summaries(handle).unwrap();
    let shape: Vec<_> = summaries
        .iter()
        .map(|p| (p.id, p.name.as_str(), p.default, p.is_stepped))
        .collect();
    assert_eq!(shape, [(11, "Gain", 1.0, false), (22, "Gain", 0.0, true)]);
    assert_eq!(host.resolve_param(handle, "p22"), Ok(ParamIdx(1)));

    let gain = 0.25_f64.to_le_bytes();
    // A `.vstpreset` with component and controller chunks.
    let mut preset = b"VST3\x01\0\0\0".to_vec();
    preset.extend_from_slice(CID_HEX.as_bytes());
    preset.extend_from_slice(&57_u64.to_le_bytes());
    preset.extend_from_slice(&gain);
    preset.push(7);
    preset.extend_from_slice(b"List\x02\0\0\0");
    for (id, offset, len) in [(b"Comp", 48_u64, 8_u64), (b"Cont", 56, 1)] {
        preset.extend_from_slice(id);
        preset.extend_from_slice(&offset.to_le_bytes());
        preset.extend_from_slice(&len.to_le_bytes());
    }
    let dir = tempfile::tempdir().unwrap();
    let load = |host: &mut MainThreadHost, bytes: &[u8]| {
        let path = dir.path().join("plugin.state");
        std::fs::write(&path, bytes).unwrap();
        take_log();
        host.load_state_file(handle, &path).unwrap();
        take_log()
    };
    assert_eq!(
        load(&mut host, &preset),
        ["setComponentState", "controller.setState 7"]
    );
    assert_eq!(host.save_state(handle).unwrap()[8..16], gain);
    // Raw component bytes, as earlier installations saved them.
    assert_eq!(
        load(&mut host, &0.75_f64.to_le_bytes()),
        ["setComponentState"]
    );
    assert_eq!(
        host.save_state(handle).unwrap()[8..16],
        0.75_f64.to_le_bytes()
    );
    // 0.25 in a JSON envelope.
    assert_eq!(
        load(&mut host, br#"{"state_base64":"AAAAAAAA0D8="}"#),
        ["setComponentState"]
    );
    assert_eq!(host.save_state(handle).unwrap()[8..16], gain);
    assert_eq!(
        host.load_state(handle, b"CcnK preset"),
        Err(HostError::LegacyPresetState)
    );
}

#[allow(non_snake_case)]
mod P_plugins_restart;

/// The event list takes everything a block can hold, and what is beyond it is
/// counted.
#[test]
fn the_fullest_block_reaches_the_plugin() {
    let module = module();
    let mut controller = Vst3Controller::from_module(&module, CID_HEX).unwrap();
    let mut activation = controller.activate(ActivationConfig::default()).unwrap();
    take_log();
    let lost = crate::host::tests::fullest_block(&mut *activation.processor, 0);
    let notes = take_log().iter().filter(|l| l.contains(" on ")).count();
    assert_eq!((notes, lost), (event_capacity(256), 0));
    let lost = crate::host::tests::fullest_block(&mut *activation.processor, 10);
    assert_eq!(lost, 10);
}

/// A parameter can change on every frame of a block.
#[test]
fn every_change_of_a_parameter_in_a_block_arrives() {
    let events: Vec<_> = (0..128)
        .map(|i| GestureEvent {
            sample_offset: i,
            kind: GestureKind::ParamSet {
                param: muz_types::ParamIdx(0),
                value: i as f32 / 128.0,
            },
        })
        .collect();
    let log = play(true, &events);
    let expected: Vec<_> = (0..128)
        .map(|i| format!("{i} param 11 {}", f64::from(i) / 128.0))
        .collect();
    assert_eq!(log[1..], expected);
}

#[test]
fn a_change_without_a_queue_is_reported() {
    let changes = ParameterChanges::new(MAX_QUEUES + 1, 1);
    assert!((0..MAX_QUEUES).all(|i| changes.host_add(i, i as u32, 0, 0.5)));
    assert!(!changes.host_add(MAX_QUEUES, 1 << 20, 0, 0.5));
}

#[test]
fn pressure_is_reported_as_unheard() {
    let module = module();
    let mut host = MainThreadHost::new();
    let controller = Vst3Controller::from_module(&module, CID_HEX).unwrap();
    let handle = host.attach(Box::new(controller)).unwrap();
    assert_eq!(host.unheard_lanes(handle).unwrap(), [7]);
}
