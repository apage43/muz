use super::*;
use crate::test_alloc::heap_ops_during;
use muz_types::{DeviceCategory, ParamScale, ParamSpec, ScoreTick};
use std::sync::mpsc;

fn slot(native_id: u32, max: f64) -> ParamSlot {
    ParamSlot {
        native_id,
        cookie: 0,
        min: 0.0,
        max,
        mapping: ParamMapping::Plain,
        writable: true,
        per_voice: false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Seen {
    /// Frames from the start of the engine block.
    at: u32,
    /// The transport's frame for it.
    frame: u64,
    event: PluginEvent,
}

/// Most events a [`Recorder`] keeps.
const SEEN: usize = 1 << 16;

/// Records into storage allocated up front, and echoes each parameter back.
struct Recorder {
    seen: Vec<Seen>,
    report: mpsc::SyncSender<Vec<Seen>>,
    _attachment: Attachment,
}

impl PluginProcessor for Recorder {
    fn reset(&mut self) {
        self.seen.clear();
    }

    fn process(&mut self, block: PluginBlock<'_, '_>) {
        for timed in block.events {
            let at = block.offset as u32 + timed.offset;
            if self.seen.len() < self.seen.capacity() {
                self.seen.push(Seen {
                    at,
                    frame: block.transport.start_frame + u64::from(timed.offset),
                    event: timed.event,
                });
            }
            if let PluginEvent::Param { param, value, .. } = timed.event {
                let _ = block.feedback.push(ParamEvent {
                    param,
                    value: value as f32,
                    sample_offset: at,
                });
            }
        }
        for channel in block.audio.outputs.iter_mut() {
            channel[block.offset..block.offset + block.frames].fill(block.frames as f32);
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.report.send(std::mem::take(&mut self.seen));
    }
}

struct MockController {
    spec: DeviceSpec,
    slots: Arc<[ParamSlot]>,
    report: mpsc::SyncSender<Vec<Seen>>,
    attached: Arc<AtomicBool>,
    bend_by_expression: bool,
    state: Vec<u8>,
}

impl PluginController for MockController {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }
    fn param_slots(&self) -> Arc<[ParamSlot]> {
        self.slots.clone()
    }
    fn activate(&mut self, _: ActivationConfig) -> Result<Activation, HostError> {
        let (attachment, attached) = Attachment::new();
        self.attached = attached;
        Ok(Activation {
            processor: Box::new(Recorder {
                seen: Vec::with_capacity(SEEN),
                report: self.report.clone(),
                _attachment: attachment,
            }),
            latency_frames: 17,
            bend_by_expression: self.bend_by_expression,
        })
    }
    fn processor_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }
    fn deactivate(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    fn current_values(&mut self) -> Vec<(ParamIdx, f32)> {
        match self.state.as_slice() {
            [value] => vec![(ParamIdx(0), f32::from(*value))],
            _ => Vec::new(),
        }
    }
    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        Ok(self.state.clone())
    }
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), HostError> {
        self.state = bytes.to_vec();
        Ok(())
    }
    fn open_editor(&mut self, _: ParentWindowHandle) -> Result<PluginEditorSession, HostError> {
        Err(EditorError::NoGui.into())
    }
    fn idle(&mut self, ui_edit: &mut dyn FnMut(ParamEvent)) {
        ui_edit(ParamEvent {
            param: ParamIdx(1),
            value: 3.0,
            sample_offset: 0,
        });
    }
}

fn mock() -> (Box<MockController>, mpsc::Receiver<Vec<Seen>>) {
    let slots: Arc<[ParamSlot]> = Arc::from([
        slot(900, 100.0),
        slot(17, 10.0),
        ParamSlot {
            writable: false,
            ..slot(5, 1.0)
        },
    ]);
    let params = (0..3)
        .map(|i| ParamSpec {
            domain: Default::default(),
            index: ParamIdx(i),
            id: i.to_string(),
            label: String::new(),
            scale: ParamScale::Linear {
                min: 0.0,
                max: 100.0,
            },
            default_value: 0.0,
            automatable: true,
            per_voice: false,
        })
        .collect();
    let (report, received) = mpsc::sync_channel(4);
    let controller = Box::new(MockController {
        spec: DeviceSpec {
            type_id: "clap:mock".into(),
            category: DeviceCategory::ExternalPlugin,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params,
            supports_exact_checkpoint: false,
        },
        slots,
        report,
        attached: Arc::new(AtomicBool::new(false)),
        bend_by_expression: false,
        state: Vec::new(),
    });
    (controller, received)
}

fn transport(frames: u32) -> TransportSlice {
    TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(10_000),
        start_frame: 0,
        frames,
    }
}

fn run(kernel: &mut HostedPluginKernel, events: &[GestureEvent], left: &mut [f32]) {
    run_at(kernel, transport(left.len() as u32), events, left);
}

fn run_at(
    kernel: &mut HostedPluginKernel,
    at: TransportSlice,
    events: &[GestureEvent],
    left: &mut [f32],
) {
    let frames = left.len();
    let mut right = vec![0.0; frames];
    let mut outputs = [left, &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[],
        sidechain: &[],
        outputs: &mut outputs,
        frames,
    };
    let ops = heap_ops_during(|| {
        let _ = kernel.process(at, events, &mut audio);
    });
    assert_eq!(ops, 0, "audio path touched the heap");
}

fn config(max_block_frames: u32) -> ActivationConfig {
    ActivationConfig {
        max_block_frames,
        ..Default::default()
    }
}

fn gesture(sample_offset: u32, kind: GestureKind) -> GestureEvent {
    GestureEvent {
        sample_offset,
        kind,
    }
}

#[test]
fn guard_rejects_other_threads() {
    let host = MainThreadHost::new();
    let guard = host.guard();
    assert_eq!(guard.check(), Ok(()));
    let elsewhere = thread::spawn(move || guard.check()).join().unwrap();
    assert_eq!(elsewhere, Err(HostError::WrongThread));

    // A host whose owner is another thread refuses every call.
    let foreign = thread::spawn(MainThreadGuard::current).join().unwrap();
    let mut host = MainThreadHost::new();
    let handle = host.attach(mock().0).unwrap();
    host.guard = foreign;
    assert_eq!(host.save_state(handle), Err(HostError::WrongThread));
    assert!(matches!(
        host.activate(handle, config(64), NodeId(1), 1),
        Err(HostError::WrongThread)
    ));
    assert_eq!(host.attach(mock().0), Err(HostError::WrongThread));
}

#[test]
fn live_state_supersedes_setup_across_resets_and_reactivation() {
    for restore in [false, true] {
        let (controller, received) = mock();
        let mut host = MainThreadHost::new();
        let handle = host.attach(controller).unwrap();
        host.configure(
            handle,
            &PluginDeviceOptions {
                param_values: vec![(ParamIdx(0), 4.0)],
                ..Default::default()
            },
        )
        .unwrap();
        let mut kernel = host.activate(handle, config(64), NodeId(4), 99).unwrap();

        // A stopped VST3 controller can be ahead of its audio component.
        host.idle().unwrap();
        assert_eq!(
            host.capture_live_state(handle),
            Err(HostError::PendingParamEdits)
        );
        run(&mut kernel, &[], &mut [0.0; 64]);
        assert_eq!(kernel.translator.values[0], 4.0, "refusal kept setup");

        if restore {
            host.restore_live_state(handle, &[23]).unwrap();
        } else {
            // Simulate a plugin whose editor changed its own internal state.
            host.load_state(handle, &[23]).unwrap();
            assert_eq!(host.capture_live_state(handle).unwrap(), [23]);
        }

        for _ in 0..2 {
            kernel.reset(48_000);
            run(&mut kernel, &[], &mut [0.0; 64]);
            assert_eq!(kernel.translator.values[0], 23.0);
        }
        drop(kernel);
        assert!(received.recv().unwrap().is_empty(), "seek replayed setup");

        let mut restarted = host.reactivate(handle).unwrap();
        run(&mut restarted, &[], &mut [0.0; 64]);
        assert_eq!(restarted.translator.values[0], 23.0);
        drop(restarted);
        assert!(
            received.recv().unwrap().is_empty(),
            "restart replayed setup"
        );
    }
}

#[test]
fn param_queues_cross_threads_by_dense_index() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let push = |host: &mut MainThreadHost, param, value, sample_offset| {
        host.push_param(
            handle,
            ParamEvent {
                param: ParamIdx(param),
                value,
                sample_offset,
            },
        )
    };
    assert_eq!(push(&mut host, 0, 1.0, 0), Err(HostError::NotActive));
    let mut kernel = host.activate(handle, config(64), NodeId(4), 99).unwrap();
    assert_eq!(push(&mut host, 1, 42.0, 70), Ok(()));
    assert_eq!(push(&mut host, 0, 25.0, 3), Ok(()));
    assert_eq!(
        push(&mut host, 9, 1.0, 0),
        Err(HostError::UnknownParam(ParamIdx(9)))
    );
    assert_eq!(
        push(&mut host, 2, 1.0, 0),
        Err(HostError::ReadOnlyParam(ParamIdx(2)))
    );
    assert_eq!(host.deactivate(handle), Err(HostError::KernelAttached));
    assert_eq!(host.unload(handle), Err(HostError::KernelAttached));

    let audio_thread = thread::spawn(move || {
        let mut left = vec![0.0; 100];
        run(&mut kernel, &[], &mut left);
        left
    });
    let left = audio_thread.join().unwrap();
    // 100 frames split by the 64-frame activation limit.
    assert_eq!(
        (left[0], left[63], left[64], left[99]),
        (64., 64., 36., 36.)
    );

    let seen = received.recv().unwrap();
    let params: Vec<_> = seen
        .iter()
        .map(|s| match s.event {
            PluginEvent::Param {
                param,
                native_id,
                value,
                ..
            } => (s.at, param.0, native_id, value),
            _ => panic!("unexpected {s:?}"),
        })
        .collect();
    // Sorted by frame and clamped to the slot's range.
    assert_eq!(params, [(3, 0, 900, 25.0), (70, 1, 17, 10.0)]);

    let mut feedback = Vec::new();
    host.idle().unwrap();
    host.drain_output_params(handle, |e| feedback.push((e.param.0, e.value)))
        .unwrap();
    assert_eq!(feedback, [(1, 3.0), (0, 25.0), (1, 10.0)]);

    assert_eq!(push(&mut host, 0, 1.0, 0), Err(HostError::NotActive));
    assert_eq!(host.deactivate(handle), Ok(()));
    assert_eq!(host.unload(handle), Ok(()));
    assert_eq!(host.unload(handle), Err(HostError::UnknownHandle));
}

#[test]
fn kernel_is_opaque_to_checkpoints() {
    let (controller, _received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(256), NodeId(4), 99).unwrap();
    assert_eq!(kernel.node_id(), NodeId(4));
    assert_eq!(kernel.latency_frames(), 17);
    assert_eq!(
        kernel.horizon(),
        RenderHorizon::OpaqueCachedStem { input_digest: 99 }
    );
    kernel.set_input_digest(100);
    assert_eq!(
        kernel.horizon(),
        RenderHorizon::OpaqueCachedStem { input_digest: 100 }
    );
    assert_eq!(kernel.snapshot_byte_len(), 0);
    let mut buffer = [0; 8];
    assert_eq!(
        kernel.write_snapshot(48_000, &mut buffer),
        Err(SnapshotError::UnsupportedByKernel)
    );
    assert_eq!(
        kernel.read_snapshot(48_000, &buffer),
        Err(SnapshotError::UnsupportedByKernel)
    );

    kernel.reset(44_100);
    assert!(!kernel.sample_rate_matches());
    let mut left = vec![1.0; 32];
    run(&mut kernel, &[], &mut left);
    assert_eq!(left, vec![0.0; 32]);
}

#[test]
fn gestures_become_notes_ramps_and_glides() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(512), NodeId(1), 1).unwrap();
    kernel.set_initial_params(&[(ParamIdx(1), 4.0)]);
    let note_on = |tone, pitch_midi| GestureKind::NoteOn {
        voice_slot: 2,
        voicing_id: DefId(1),
        tone_id: DefId(tone),
        pitch_midi,
        velocity: 0.5,
    };
    let note_off = |tone| GestureKind::NoteOff {
        voice_slot: 2,
        tone_id: DefId(tone),
        release_velocity: 0.0,
    };
    let events = [
        gesture(10, note_on(1, 60.25)),
        // The velocity channel must not overwrite plugin parameter zero.
        gesture(
            10,
            GestureKind::VoiceExpression {
                voice_slot: 2,
                param: ParamIdx(0),
                value: 0.5,
            },
        ),
        gesture(
            20,
            GestureKind::ParamLinearRamp {
                param: ParamIdx(0),
                target: 80.0,
                duration_frames: 160,
            },
        ),
        gesture(
            100,
            GestureKind::NoteGlide {
                voice_slot: 2,
                voicing_id: DefId(2),
                tone_id: DefId(2),
                predecessor_tone_id: DefId(1),
                target_pitch_midi: 62.25,
                glide_frames: 100,
                velocity: 0.5,
            },
        ),
        // Stale release of the tone that glided away.
        gesture(150, note_off(1)),
        gesture(300, note_off(2)),
    ];
    // Split across two engine blocks so ramps carry over.
    let mut left = vec![0.0; 128];
    run(&mut kernel, &events[..4], &mut left);
    let later = [gesture(22, events[4].kind), gesture(172, events[5].kind)];
    let mut left = vec![0.0; 256];
    run(&mut kernel, &later, &mut left);
    assert_eq!(kernel.dropped_events(), 0);
    drop(kernel);

    let seen = received.recv().unwrap();
    let ramp: Vec<f64> = seen
        .iter()
        .filter_map(|s| match s.event {
            PluginEvent::Param {
                param: ParamIdx(0),
                value,
                ..
            } => Some(value),
            _ => None,
        })
        .collect();
    assert!(ramp.len() >= 3);
    assert!(ramp.windows(2).all(|w| w[0] < w[1]), "{ramp:?}");
    assert_eq!(ramp.last(), Some(&80.0));
    assert!(matches!(
        seen[0].event,
        PluginEvent::Param {
            param: ParamIdx(1),
            value: 4.0,
            ..
        }
    ));

    let notes: Vec<_> = seen
        .iter()
        .filter_map(|s| match s.event {
            PluginEvent::NoteOn {
                note,
                tuning_semitones,
                ..
            } => Some(("on", s.at, note.key, tuning_semitones)),
            PluginEvent::NoteOff { note, .. } => Some(("off", s.at, note.key, 0.0)),
            _ => None,
        })
        .collect();
    // The second block's offsets restart at zero: 128 + 172 = frame 300.
    assert_eq!(notes, [("on", 10, 60, 0.25), ("off", 172, 60, 0.0)]);
    let last_tuning = seen.iter().rev().find_map(|s| match s.event {
        PluginEvent::NoteTuning {
            semitones_from_key,
            semitones_from_onset,
            ..
        } => Some((semitones_from_key, semitones_from_onset)),
        _ => None,
    });
    assert_eq!(last_tuning, Some((2.25, 2.0)));
}

/// What a plugin receives from `events`, placed by their distance from the
/// start of the performance, when the engine asks for blocks of `sizes` in
/// turn; and how many events were dropped.
fn perform(
    events: &[GestureEvent],
    frames: u32,
    max_block_frames: u32,
    sizes: &[u32],
) -> (Vec<(u64, PluginEvent)>, u64) {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host
        .activate(handle, config(max_block_frames), NodeId(1), 1)
        .unwrap();
    let mut start = 0;
    for size in sizes.iter().cycle() {
        let n = (*size).min(frames - start);
        if n == 0 {
            break;
        }
        let block: Vec<_> = events
            .iter()
            .filter(|e| (start..start + n).contains(&e.sample_offset))
            .map(|e| gesture(e.sample_offset - start, e.kind))
            .collect();
        let at = TransportSlice {
            start_frame: start.into(),
            ..transport(n)
        };
        run_at(&mut kernel, at, &block, &mut vec![0.0; n as usize]);
        start += n;
    }
    let dropped = kernel.dropped_events();
    drop(kernel);
    let seen = received.recv().unwrap();
    assert!(seen.len() < SEEN);
    (seen.iter().map(|s| (s.frame, s.event)).collect(), dropped)
}

fn slot_on(voice_slot: u16, tone: u64, pitch_midi: f64) -> GestureKind {
    GestureKind::NoteOn {
        voice_slot,
        voicing_id: DefId(1),
        tone_id: DefId(tone),
        pitch_midi,
        velocity: 0.5,
    }
}

fn slot_off(voice_slot: u16, tone: u64) -> GestureKind {
    GestureKind::NoteOff {
        voice_slot,
        tone_id: DefId(tone),
        release_velocity: 0.0,
    }
}

fn slot_glide(voice_slot: u16, tone: u64, pitch: f64, glide_frames: u32) -> GestureKind {
    GestureKind::NoteGlide {
        voice_slot,
        voicing_id: DefId(1),
        tone_id: DefId(tone),
        predecessor_tone_id: DefId(tone - 1),
        target_pitch_midi: pitch,
        glide_frames,
        velocity: 0.5,
    }
}

fn curve(voice_slot: u16, lane: u16, target: f32, duration_frames: u32) -> GestureKind {
    GestureKind::VoiceExpressionRamp {
        voice_slot,
        param: ParamIdx(lane),
        target,
        duration_frames,
    }
}

/// `(frame, semitones from the onset)` of each tuning.
fn tunings(events: &[(u64, PluginEvent)]) -> Vec<(u64, f32)> {
    events
        .iter()
        .filter_map(|&(frame, event)| match event {
            PluginEvent::NoteTuning {
                semitones_from_onset,
                ..
            } => Some((frame, semitones_from_onset)),
            _ => None,
        })
        .collect()
}

/// A curve is a point every [`CONTROL_FRAMES`] to the end of the note, on the
/// frame it is for, and adds to the pitch of the note.
#[test]
fn a_long_tuning_curve_reaches_the_plugin_at_the_control_rate() {
    const FRAMES: u32 = 48_000 * 16;
    let events = [
        gesture(0, slot_on(3, 1, 60.5)),
        // Twelve semitones up over sixteen seconds, while the volume stays put.
        gesture(0, curve(3, 3, 12.0, FRAMES)),
        gesture(0, curve(3, 0, 1.0, FRAMES)),
        gesture(FRAMES, slot_off(3, 1)),
    ];
    let (seen, dropped) = perform(&events, FRAMES + 256, 256, &[256]);
    assert_eq!(dropped, 0);
    let tuning = tunings(&seen);
    assert_eq!(tuning.len(), (FRAMES / CONTROL_FRAMES) as usize);
    for (i, &(frame, value)) in tuning.iter().enumerate() {
        let at = (i as u32 + 1) * CONTROL_FRAMES;
        assert_eq!(frame, u64::from(at));
        let expected = 12.0 * f64::from(at) / f64::from(FRAMES);
        assert!((f64::from(value) - expected).abs() < 1e-5, "{at}: {value}");
    }
    // The volume curve goes nowhere, so it sends nothing. The last tuning
    // comes before the note-off on the same frame.
    assert_eq!(seen.len(), tuning.len() + 2);
    let end = u64::from(FRAMES);
    assert!(matches!(
        seen[seen.len() - 2..],
        [
            (a, PluginEvent::NoteTuning { semitones_from_key, .. }),
            (b, PluginEvent::NoteOff { .. }),
        ] if a == end && b == end && semitones_from_key == 11.5
    ));
}

#[test]
fn a_curve_adds_to_a_glide_and_ends_with_its_note() {
    let events = [
        gesture(0, slot_on(3, 1, 60.0)),
        gesture(0, curve(3, 3, 1.0, 128)),
        // The next tone glides with a curve of its own; both move at once.
        gesture(128, slot_glide(3, 2, 62.0, 128)),
        gesture(128, curve(3, 3, -1.0, 256)),
        gesture(320, slot_glide(3, 3, 64.0, 0)),
        gesture(400, slot_off(3, 3)),
    ];
    let (seen, _) = perform(&events, 1024, 256, &[256]);
    assert_eq!(
        tunings(&seen),
        [
            (64, 0.5),
            (128, 1.0),
            (128, 0.0),
            (192, 0.75),
            (256, 1.5),
            (320, 1.25),
            (320, 4.0),
        ]
    );
}

/// Glides, curves on several lanes and parameter ramps starting and ending off
/// the control grid are the same events at the same frames however the engine
/// and the plugin divide time.
#[test]
fn plugin_events_do_not_depend_on_the_block_size() {
    let ramp = |target, duration_frames| GestureKind::ParamLinearRamp {
        param: ParamIdx(0),
        target,
        duration_frames,
    };
    let events = [
        gesture(5, slot_on(0, 1, 60.0)),
        gesture(5, curve(0, 3, 7.3, 9_001)),
        gesture(5, curve(0, 1, -0.7, 3_333)),
        gesture(100, ramp(77.0, 5_000)),
        gesture(250, slot_on(1, 5, 64.3)),
        gesture(250, curve(1, 6, 0.9, 777)),
        gesture(1_024, slot_glide(1, 6, 66.0, 2_048)),
        gesture(1_024, curve(1, 3, -2.0, 1_000)),
        gesture(3_072, slot_off(1, 6)),
        gesture(9_006, slot_off(0, 1)),
        // After a rest the clock starts again with the next curve.
        gesture(10_007, slot_on(1, 8, 50.0)),
        gesture(10_007, curve(1, 3, 1.0, 640)),
        gesture(11_000, slot_off(1, 8)),
    ];
    let whole = perform(&events, 12_000, 12_000, &[12_000]);
    assert!(whole.0.len() > 300);
    for (max_block_frames, sizes) in [
        (256, &[256][..]),
        (256, &[12_000]),
        (64, &[64]),
        (512, &[1]),
        (128, &[37, 256, 1, 480, 64]),
    ] {
        let divided = perform(&events, 12_000, max_block_frames, sizes);
        assert!(divided == whole, "{max_block_frames} {sizes:?}");
    }
}

/// Every voice moving on every lane at once fits a block, whatever its size.
#[test]
fn every_voice_can_move_every_lane_at_once() {
    let voices = MAX_VOICES as u16;
    let mut events: Vec<_> = (0..voices)
        .map(|v| gesture(0, slot_on(v, u64::from(v) + 1, 60.0)))
        .collect();
    for lane in 0..LANES as u16 {
        // Every curve also ends off the grid, on a frame of its own.
        events.extend((0..voices).map(|v| gesture(0, curve(v, lane, 0.5, 257 + u32::from(v)))));
    }
    events.extend((0..voices).map(|v| gesture(600, slot_off(v, u64::from(v) + 1))));
    for block in [64, 256, 1024] {
        let (seen, dropped) = perform(&events, 1024, block, &[block]);
        assert_eq!(dropped, 0);
        let points = seen.len() - 2 * usize::from(voices);
        assert!(points > 256 * 8 * 5, "{points}");
        let last = seen.len() - usize::from(voices);
        assert!(
            seen[last..]
                .iter()
                .all(|(_, e)| matches!(e, PluginEvent::NoteOff { .. }))
        );
    }
}

#[test]
fn parameter_floods_never_drop_note_releases() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(512), NodeId(1), 1).unwrap();
    let mut events = vec![gesture(
        0,
        GestureKind::NoteOn {
            voice_slot: 0,
            voicing_id: DefId(1),
            tone_id: DefId(1),
            pitch_midi: 60.0,
            velocity: 1.0,
        },
    )];
    events.extend((0..event_capacity(512)).map(|_| {
        gesture(
            1,
            GestureKind::ParamSet {
                param: ParamIdx(0),
                value: 1.0,
            },
        )
    }));
    events.push(gesture(
        2,
        GestureKind::NoteOff {
            voice_slot: 0,
            tone_id: DefId(1),
            release_velocity: 0.0,
        },
    ));
    let mut left = vec![0.0; 16];
    run(&mut kernel, &events, &mut left);
    assert!(kernel.dropped_events() > 0);
    drop(kernel);
    // Drops happen only to parameters.
    assert!(matches!(
        received.recv().unwrap()[0].event,
        PluginEvent::NoteOn { .. }
    ));
}

#[test]
fn stepped_mappings_round_trip() {
    let stepped = ParamSlot {
        mapping: ParamMapping::NormalizedSteps(4),
        ..slot(1, 1.0)
    };
    assert_eq!(stepped.to_native(3.0), 0.75);
    assert_eq!(stepped.from_native(0.75), 3.0);
    assert_eq!(stepped.to_native(99.0), 1.0);
    let table = native_index(&[slot(30, 1.0), slot(10, 1.0)]);
    assert_eq!(lookup_native(&table, 10), Some(ParamIdx(1)));
    assert_eq!(lookup_native(&table, 20), None);
}

#[test]
fn scanning_skips_unloadable_candidates() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("junk.clap"), b"not a library").unwrap();
    std::fs::write(dir.path().join("junk.vst3"), b"not a library").unwrap();
    std::fs::create_dir(dir.path().join("nested")).unwrap();
    std::fs::create_dir(dir.path().join("nested/empty.vst3")).unwrap();
    std::os::unix::fs::symlink(dir.path(), dir.path().join("nested/loop")).unwrap();
    let roots = [dir.path().to_path_buf(), dir.path().join("missing")];
    assert!(scan_plugin_paths(&roots).is_empty());
    assert_eq!(PluginFormat::from_path(Path::new("/x/.clap")), None);
    assert_eq!(
        PluginFormat::from_path(Path::new("/x/a.VST3")),
        Some(PluginFormat::Vst3)
    );
}

/// MIDI-relevant events as `(frame, description)`.
fn midi_log(seen: &[Seen], block_starts: &[u32]) -> Vec<(u32, String)> {
    // Offsets restart in every block; `block_starts` marks where each begins.
    let mut block = 0;
    let mut previous = 0;
    seen.iter()
        .map(|s| {
            if s.at < previous {
                block += 1;
            }
            previous = s.at;
            let text = match s.event {
                PluginEvent::ControlChange { controller, value } => {
                    format!("cc {controller} {value}")
                }
                PluginEvent::PitchBend { value } => format!("bend {value}"),
                PluginEvent::NoteOn {
                    note,
                    tuning_semitones,
                    ..
                } => format!("on {} {tuning_semitones}", note.key),
                PluginEvent::NoteOff { note, .. } => format!("off {}", note.key),
                PluginEvent::NoteTuning {
                    note,
                    semitones_from_key,
                    semitones_from_onset,
                } => format!(
                    "tune {} {semitones_from_key} {semitones_from_onset}",
                    note.key
                ),
                PluginEvent::NoteExpression { note, kind, value } => {
                    format!("expr {} {kind:?} {value}", note.key)
                }
                PluginEvent::Param { .. } => "param".into(),
            };
            (block_starts[block] + s.at, text)
        })
        .collect()
}

fn expected(events: &[(u32, &str)]) -> Vec<(u32, String)> {
    events.iter().map(|&(at, e)| (at, e.to_owned())).collect()
}

fn cc(cc: u8, value: f32) -> GestureKind {
    GestureKind::ControlChange { cc, value }
}

fn bend(semitones: f32) -> GestureKind {
    GestureKind::PitchBend { semitones }
}

fn keyswitch(key: u8) -> GestureKind {
    GestureKind::Keyswitch { key }
}

#[test]
fn controllers_bends_and_transient_keyswitches_reach_the_plugin() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(512), NodeId(1), 1).unwrap();
    let events = [
        gesture(0, cc(64, 1.0)),
        gesture(1, cc(1, 64.0)),
        gesture(2, cc(200, 0.5)),
        gesture(2, cc(7, f32::NAN)),
        gesture(3, bend(2.0)),
        gesture(3, bend(f32::NAN)),
        gesture(4, keyswitch(24)),
        gesture(20, keyswitch(24)),
        gesture(30, keyswitch(200)),
        gesture(40, cc(11, 0.0)),
    ];
    run(&mut kernel, &events, &mut [0.0; 64]);
    // The second press releases 84 frames after the start, in the next block.
    run(&mut kernel, &[gesture(40, bend(-1.0))], &mut [0.0; 64]);
    // Held controls return to rest after a reset; untouched ones are not sent.
    kernel.reset(48_000);
    run(&mut kernel, &[], &mut [0.0; 16]);
    drop(kernel);
    // The recorder clears on reset, leaving the final block.
    assert_eq!(
        midi_log(&received.recv().unwrap(), &[0]),
        expected(&[(0, "bend 8192"), (0, "cc 64 0")])
    );

    let (controller, received) = mock();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(512), NodeId(1), 1).unwrap();
    run(&mut kernel, &events, &mut [0.0; 64]);
    run(&mut kernel, &[gesture(40, bend(-1.0))], &mut [0.0; 64]);
    drop(kernel);
    assert_eq!(
        midi_log(&received.recv().unwrap(), &[0, 64]),
        expected(&[
            (0, "cc 64 127"),
            (1, "cc 1 64"),
            (3, "bend 16383"),
            (4, "on 24 0"),
            (20, "off 24"),
            (20, "on 24 0"),
            (40, "cc 11 0"),
            (84, "off 24"),
            (104, "bend 4096"),
        ])
    );
}

#[test]
fn latched_keyswitches_hold_until_replaced() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(512), NodeId(1), 1).unwrap();
    kernel.set_keyswitch_mode(KeyswitchMode::Latched);
    kernel.set_bend_range(BendRange::symmetric(12.0));
    kernel.set_bend_range(BendRange::symmetric(-1.0));
    let events = [
        gesture(1, keyswitch(24)),
        gesture(200, keyswitch(24)),
        gesture(300, keyswitch(26)),
        gesture(301, bend(6.0)),
    ];
    run(&mut kernel, &events, &mut [0.0; 512]);
    drop(kernel);
    assert_eq!(
        midi_log(&received.recv().unwrap(), &[0]),
        expected(&[
            (1, "on 24 0"),
            (300, "off 24"),
            (300, "on 26 0"),
            (301, "bend 12288"),
        ])
    );
}

#[test]
fn plugins_without_a_pitch_wheel_bend_through_note_tuning() {
    let (mut controller, received) = mock();
    controller.bend_by_expression = true;
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(512), NodeId(1), 1).unwrap();
    let note_on = |slot, pitch_midi| GestureKind::NoteOn {
        voice_slot: slot,
        voicing_id: DefId(1),
        tone_id: DefId(u64::from(slot) as _),
        pitch_midi,
        velocity: 1.0,
    };
    let events = [
        gesture(0, note_on(1, 60.25)),
        gesture(10, bend(1.0)),
        gesture(20, note_on(2, 64.0)),
        gesture(30, bend(9.0)),
        gesture(40, bend(0.0)),
        gesture(50, keyswitch(24)),
    ];
    run(&mut kernel, &events, &mut [0.0; 64]);
    drop(kernel);
    assert_eq!(
        midi_log(&received.recv().unwrap(), &[0]),
        expected(&[
            (0, "on 60 0.25"),
            (10, "tune 60 1.25 1"),
            // A new note starts already bent.
            (20, "on 64 1"),
            // Limited to the bend range.
            (30, "tune 60 2.25 2"),
            (30, "tune 64 2 1"),
            (40, "tune 60 0.25 0"),
            (40, "tune 64 0 -1"),
            (50, "on 24 0"),
        ])
    );
}

fn spec_params(labels: &[&str]) -> (Vec<ParamSpec>, Vec<ParamSlot>) {
    let ids = [42, 7, 3, 1000];
    labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            (
                ParamSpec {
                    domain: Default::default(),
                    index: ParamIdx(i as u16),
                    id: ids[i].to_string(),
                    label: (*label).into(),
                    scale: ParamScale::Linear { min: 0.0, max: 1.0 },
                    default_value: 0.0,
                    automatable: true,
                    per_voice: false,
                },
                slot(ids[i], 1.0),
            )
        })
        .unzip()
}

#[test]
fn parameter_keys_address_ids_names_and_indices() {
    assert_eq!(parse_clap_param_key("p42"), Some(42));
    assert_eq!(parse_clap_param_key("p4294967295"), Some(u32::MAX));
    for bad in ["p", "p-1", "p+1", "p4294967296", "42", "P42", "pan"] {
        assert_eq!(parse_clap_param_key(bad), None, "{bad}");
    }
    let (params, slots) = spec_params(&["Filter Cutoff", "Gain", "gain", "p42"]);
    let resolve = |key| resolve_param_key(&params, &slots, key);
    // The numeric form wins over a parameter named like it.
    assert_eq!(resolve("p42"), Ok(ParamIdx(0)));
    assert_eq!(resolve("p1000"), Ok(ParamIdx(3)));
    assert_eq!(resolve("1000"), Ok(ParamIdx(3)));
    assert_eq!(resolve("Gain"), Ok(ParamIdx(1)));
    assert_eq!(resolve("gain"), Ok(ParamIdx(2)));
    assert_eq!(resolve("filter_cutoff"), Ok(ParamIdx(0)));
    assert_eq!(resolve("FILTER-CUTOFF"), Ok(ParamIdx(0)));
    assert_eq!(resolve("#2"), Ok(ParamIdx(2)));
    assert_eq!(
        resolve("GAIN"),
        Err(PluginError::AmbiguousParam { key: "GAIN".into() })
    );
    for unknown in ["p8", "#4", "resonance", "", "_"] {
        assert_eq!(
            resolve(unknown),
            Err(PluginError::UnknownParam {
                key: unknown.into()
            })
        );
    }
}

#[test]
fn native_values_keep_precision_and_limits() {
    let wide = slot(1, 20_000.0);
    assert_eq!(wide.clamp_native(1_234.567_890_123), 1_234.567_890_123);
    assert_eq!(wide.clamp_native(1e9), 20_000.0);
    let stepped = ParamSlot {
        mapping: ParamMapping::Integer,
        ..slot(2, 4.0)
    };
    assert_eq!(stepped.clamp_native(2.6), 3.0);
}

fn instance(extra: Option<muz_types::DeviceExtraSpec>) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "lead/synth".into(),
        spec: mock().0.spec,
        param_values: vec![(ParamIdx(1), 2.0)],
        voice_mode: muz_types::VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: extra.map(Box::new),
    }
}

#[test]
fn device_instances_overlay_alias_defaults() {
    let mut resolved = crate::config::resolve_plugin_in("/plugins/Synth.clap", &[]).unwrap();
    resolved.default_state_path = Some("/states/default.state".into());
    resolved.params = vec![("p1".into(), 0.5)];
    resolved.bend_range = Some(BendRange::symmetric(12.0));

    let plain = PluginDeviceOptions::from_instance(&instance(None), &resolved);
    assert_eq!(plain.state_path, resolved.default_state_path);
    assert_eq!(plain.params, resolved.params);
    assert_eq!(plain.param_values, [(ParamIdx(1), 2.0)]);
    assert!(!plain.offline_render && plain.native_params.is_empty());
    assert_eq!(plain.bend_range, BendRange::symmetric(12.0));
    assert_eq!(plain.keyswitch_mode, KeyswitchMode::Transient);

    let extra = muz_types::DeviceExtraSpec {
        plugin_state_path: Some("/states/song.state".into()),
        clap_param_values: vec![(42, 0.25)],
        offline_render: true,
        ..Default::default()
    };
    let full = PluginDeviceOptions::from_instance(&instance(Some(extra)), &resolved);
    assert_eq!(full.state_path, Some("/states/song.state".into()));
    assert_eq!(full.native_params, [(42, 0.25)]);
    assert!(full.offline_render);

    // Which plugin an instance names.
    let mut named = instance(None);
    assert_eq!(
        device_reference(&named),
        Err(PluginError::MissingPluginReference)
    );
    named.asset_path = Some("/plugins/Synth.clap".into());
    named.plugin_bundle_id = Some("org.example.synth".into());
    let reference = device_reference(&named).unwrap();
    assert_eq!(reference.path, PathBuf::from("/plugins/Synth.clap"));
    assert_eq!(reference.plugin_id.as_deref(), Some("org.example.synth"));
    named.asset_path = None;
    named.plugin_bundle_id = Some("/plugins/Other.vst3".into());
    let reference = device_reference(&named).unwrap();
    assert_eq!(reference.format, PluginFormat::Vst3);
    assert_eq!(reference.plugin_id, None);

    let mut host = MainThreadHost::new();
    named.plugin_bundle_id = Some("/nonexistent/Missing.clap".into());
    // A module that is not there is reported as such, before anything loads.
    let missing = host.load_device(&named).unwrap_err();
    assert_eq!(
        missing,
        PluginError::ModuleMissing {
            path: PathBuf::from("/nonexistent/Missing.clap")
        }
    );
    assert!(missing.is_not_on_this_machine());
    assert_eq!(locate_device_plugin(&named), Err(missing));
    assert!(matches!(
        inspect_plugin_params("/nonexistent/Missing.vst3"),
        Err(PluginError::Host(HostError::MissingEntryPoint { .. }))
    ));
}

#[test]
fn voice_expression_legato_notes_nih_state_automations_and_meter_map() {
    let json = r#"{"version":"0.2.1","params":{}}"#;
    let framed = crate::state::encode_nih_plug_state(json);
    assert_eq!(&framed[..8], &(json.len() as u64).to_le_bytes());
    assert_eq!(&framed[8..], json.as_bytes());

    let (mut controller, received) = mock();
    controller.spec.params[1].label = "Mode".into();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let opts = PluginDeviceOptions {
        state_nih_json: Some(json.to_owned()),
        legato_notes: true,
        ..Default::default()
    };
    host.configure(handle, &opts).unwrap();
    assert_eq!(host.save_state(handle).unwrap(), framed);

    // External automation resolution maps named & numeric keys to real ParamIdx
    let mut autos = vec![
        muz_types::AutomationSegment {
            target_node: NodeId(7),
            node_path: "vox.synth.Mode".into(),
            param: muz_types::UNRESOLVED_EXTERNAL_PARAM,
            span: muz_types::TickSpan::default(),
            from_value: 0.0,
            to_value: 1.0,
            smooth: true,
            waypoints: Vec::new(),
        },
        muz_types::AutomationSegment {
            target_node: NodeId(7),
            node_path: "vox.synth.p900".into(),
            param: muz_types::UNRESOLVED_EXTERNAL_PARAM,
            span: muz_types::TickSpan::default(),
            from_value: 0.0,
            to_value: 50.0,
            smooth: false,
            waypoints: Vec::new(),
        },
        muz_types::AutomationSegment {
            target_node: NodeId(7),
            node_path: "vox.synth.NoSuchParam".into(),
            param: muz_types::UNRESOLVED_EXTERNAL_PARAM,
            span: muz_types::TickSpan::default(),
            from_value: 0.0,
            to_value: 1.0,
            smooth: false,
            waypoints: Vec::new(),
        },
    ];
    let warnings = resolve_external_automations(&mut autos, |node, key| {
        (node == NodeId(7)).then(|| host.resolve_param(handle, key))
    });
    assert_eq!(autos[0].param, ParamIdx(1));
    assert_eq!(autos[1].param, ParamIdx(0));
    assert_eq!(autos[2].param, muz_types::UNRESOLVED_EXTERNAL_PARAM);
    assert_eq!(warnings.len(), 1);

    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(7), 0)
        .unwrap();
    let mut spine = muz_types::FormSpine::default();
    let beat = muz_types::CANONICAL_PPQ;
    spine.sections.push(muz_types::SectionSpine {
        id: "a".into(),
        span: muz_types::TickSpan {
            start: muz_types::ScoreTick(0),
            end: muz_types::ScoreTick(4 * beat),
        },
        meter: muz_types::Meter { beats: 4, unit: 4 },
        tempo: muz_types::TempoCurve::ConstantBpm(120.0),
        harmony: Vec::new(),
        meter_changes: Vec::new(),
    });
    spine.sections.push(muz_types::SectionSpine {
        id: "b".into(),
        span: muz_types::TickSpan {
            start: muz_types::ScoreTick(4 * beat),
            end: muz_types::ScoreTick(11 * beat / 2),
        },
        meter: muz_types::Meter { beats: 7, unit: 8 },
        tempo: muz_types::TempoCurve::ConstantBpm(120.0),
        harmony: Vec::new(),
        meter_changes: Vec::new(),
    });
    kernel.set_meter_map(&spine);
    assert_eq!(MeterSpan::resolve(&kernel.meters, 2.0), (4, 4, 0, 0.0));
    assert_eq!(MeterSpan::resolve(&kernel.meters, 4.5), (7, 8, 1, 4.0));

    let events = [
        gesture(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.0,
                velocity: 0.8,
            },
        ),
        gesture(
            4,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(6), // brightness
                value: 0.75,
            },
        ),
        gesture(
            8,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(7), // pressure
                value: 0.6,
            },
        ),
        gesture(
            12,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(5), // vibrato
                value: 0.4,
            },
        ),
        // With legato_notes: true, NoteGlide emits overlapping NoteOn(62) BEFORE NoteOff(60)
        gesture(
            20,
            GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(2),
                tone_id: DefId(2),
                predecessor_tone_id: DefId(1),
                target_pitch_midi: 62.0,
                glide_frames: 32,
                velocity: 0.75,
            },
        ),
        gesture(
            40,
            GestureKind::NoteOff {
                voice_slot: 0,
                tone_id: DefId(2),
                release_velocity: 0.0,
            },
        ),
    ];
    let mut left = vec![0.0; 64];
    run(&mut kernel, &events, &mut left);
    drop(kernel);

    let seen = received.recv().unwrap();
    let exprs: Vec<_> = seen
        .iter()
        .filter_map(|s| match s.event {
            PluginEvent::NoteExpression { kind, value, .. } => Some((s.at, kind, value)),
            _ => None,
        })
        .collect();
    assert_eq!(
        exprs,
        vec![
            (4, NoteExpressionKind::Brightness, 0.75),
            (8, NoteExpressionKind::Pressure, 0.6_f32 as f64),
            (12, NoteExpressionKind::Vibrato, 0.4_f32 as f64),
        ]
    );
    let note_seq: Vec<_> = seen
        .iter()
        .filter_map(|s| match s.event {
            PluginEvent::NoteOn { note, .. } => Some((s.at, "on", note.key)),
            PluginEvent::NoteOff { note, .. } => Some((s.at, "off", note.key)),
            _ => None,
        })
        .collect();
    assert_eq!(
        note_seq,
        vec![
            (0, "on", 60),
            (20, "on", 62),
            (20, "off", 60),
            (40, "off", 62)
        ]
    );
}

#[allow(non_snake_case)]
mod W_clap_pan;

/// The note expression sent on each frame, the tuning lane aside.
fn expressions(events: &[(u64, PluginEvent)]) -> Vec<(u64, NoteExpressionKind, f64)> {
    events
        .iter()
        .filter_map(|&(frame, event)| match event {
            PluginEvent::NoteExpression { kind, value, .. } => Some((frame, kind, value)),
            _ => None,
        })
        .collect()
}

fn set(voice_slot: u16, lane: u16, value: f32) -> GestureKind {
    GestureKind::VoiceExpression {
        voice_slot,
        param: ParamIdx(lane),
        value,
    }
}

/// A slur to a new tone returns what the last one moved to rest, before the
/// new tone's own values on the same frame. Lanes nobody moved are not sent.
#[test]
fn a_slurred_note_starts_with_its_expression_at_rest() {
    use NoteExpressionKind::{Pan, Pressure, Volume};
    let events = [
        gesture(0, slot_on(3, 1, 60.0)),
        gesture(0, curve(3, 0, 0.0, 128)),
        gesture(0, set(3, 7, 0.75)),
        gesture(0, set(3, 3, 2.0)),
        // Passes the centre on the frame of the slur, unsent.
        gesture(0, set(3, 1, -1.0)),
        gesture(0, curve(3, 1, 1.0, 400)),
        gesture(200, slot_glide(3, 2, 62.0, 640)),
        gesture(200, set(3, 7, 0.25)),
    ];
    let (seen, _) = perform(&events, 256, 256, &[256]);
    let slur: Vec<_> = expressions(&seen)
        .into_iter()
        .filter(|&(frame, ..)| frame == 200)
        .collect();
    assert_eq!(
        slur,
        [
            (200, Volume, 1.0),
            (200, Pan, 0.5),
            (200, Pressure, 0.0),
            (200, Pressure, 0.25),
        ]
    );
    // The last note's two semitones go at once, not at the next control point.
    assert!(tunings(&seen).contains(&(200, 0.0)));

    // The same tone retuned keeps its curves.
    let events = [
        gesture(0, slot_on(3, 1, 60.0)),
        gesture(0, curve(3, 0, 0.0, 256)),
        gesture(100, slot_glide(3, 1, 62.0, 0)),
    ];
    let (seen, _) = perform(&events, 512, 256, &[256]);
    assert_eq!(
        expressions(&seen),
        [
            (64, Volume, 0.75),
            (128, Volume, 0.5),
            (192, Volume, 0.25),
            (256, Volume, 0.0),
        ]
    );
}

/// With `legato_notes` the slur is a note of its own, which the plugin starts
/// at rest: nothing is sent for it.
#[test]
fn a_legato_note_takes_nothing_from_the_last_one() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(256), NodeId(1), 1).unwrap();
    kernel.set_legato_notes(true);
    let events = [
        gesture(0, slot_on(3, 1, 60.0)),
        gesture(0, curve(3, 0, 0.0, 1_000)),
        gesture(0, set(3, 3, 2.0)),
        gesture(100, slot_glide(3, 2, 62.0, 640)),
        gesture(100, curve(3, 6, 0.5, 128)),
    ];
    run(&mut kernel, &events, &mut [0.0; 256]);
    drop(kernel);
    let seen = received.recv().unwrap();
    let second = seen
        .iter()
        .filter_map(|s| match s.event {
            PluginEvent::NoteOn { note, .. } => Some(note),
            _ => None,
        })
        .nth(1)
        .unwrap();
    let after: Vec<_> = seen
        .iter()
        .filter(|s| s.at >= 100)
        .map(|s| s.event)
        .collect();
    let [
        PluginEvent::NoteOn {
            tuning_semitones, ..
        },
        PluginEvent::NoteOff { .. },
        own @ ..,
    ] = &after[..]
    else {
        panic!("{after:?}");
    };
    assert_eq!((*tuning_semitones, own.len()), (0.0, 3));
    assert!(
        own.iter().all(|e| matches!(
            e,
            PluginEvent::NoteExpression { note, kind: NoteExpressionKind::Brightness, .. }
                if *note == second
        )),
        "{own:?}"
    );
}

/// A reset forgets the notes held and what moves on them.
#[test]
fn a_reset_leaves_no_voice_behind() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(256), NodeId(1), 1).unwrap();
    let held = [
        gesture(0, slot_on(3, 1, 60.0)),
        gesture(0, curve(3, 3, 5.0, 100_000)),
    ];
    run(&mut kernel, &held, &mut [0.0; 256]);
    kernel.reset(48_000);
    // Neither a note-off for the old note nor its curve.
    run(
        &mut kernel,
        &[gesture(9, slot_on(3, 2, 64.0))],
        &mut [0.0; 256],
    );
    drop(kernel);
    let seen = received.recv().unwrap();
    assert!(
        matches!(
            seen[..],
            [Seen { at: 9, event: PluginEvent::NoteOn { note, .. }, .. }] if note.key == 64
        ),
        "{seen:?}"
    );
}

/// A ramp under way when state is loaded goes on from the value loaded.
#[test]
fn a_ramp_goes_on_from_the_state_loaded_during_it() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(64), NodeId(1), 1).unwrap();
    let ramp = GestureKind::ParamLinearRamp {
        param: ParamIdx(0),
        target: 100.0,
        duration_frames: 320,
    };
    run(&mut kernel, &[gesture(0, ramp)], &mut [0.0; 64]);
    host.restore_live_state(handle, &[60]).unwrap();
    for _ in 0..5 {
        run(&mut kernel, &[], &mut [0.0; 64]);
    }
    drop(kernel);
    let values: Vec<_> = received
        .recv()
        .unwrap()
        .iter()
        .filter_map(|s| match s.event {
            PluginEvent::Param { value, .. } => Some(value),
            _ => None,
        })
        .collect();
    assert_eq!(values, [60.0, 70.0, 80.0, 90.0, 100.0]);
}

/// Control points are counted from the first movement after a rest.
#[test]
fn a_rest_starts_the_control_clock_again() {
    let events = [
        gesture(0, slot_on(3, 1, 60.0)),
        gesture(0, curve(3, 3, 1.0, 100)),
        gesture(300, curve(3, 3, 2.0, 128)),
    ];
    let (seen, _) = perform(&events, 512, 256, &[256]);
    let frames: Vec<_> = tunings(&seen).iter().map(|&(frame, _)| frame).collect();
    assert_eq!(frames, [64, 100, 364, 428]);
}

/// As many events as a block holds, and what the format's own buffers lost of
/// them: each note-on is out of tune, the most either format makes of an event.
pub(crate) fn fullest_block(processor: &mut dyn PluginProcessor, extra: usize) -> u64 {
    let events: Vec<_> = (0..event_capacity(256) + extra)
        .map(|i| TimedEvent {
            offset: 0,
            seq: i as u32,
            event: PluginEvent::NoteOn {
                note: NoteRef {
                    note_id: i as i32,
                    key: 60,
                },
                velocity: 1.0,
                tuning_semitones: 0.5,
            },
        })
        .collect();
    let input = [0.0_f32; 256];
    let (mut left, mut right) = ([0.0_f32; 256], [0.0_f32; 256]);
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[&input, &input],
        sidechain: &[],
        outputs: &mut outputs,
        frames: 256,
    };
    let (mut feedback, _params) = RingBuffer::new(8);
    let dropped = AtomicU64::new(0);
    processor.process(PluginBlock {
        transport: BlockTransport {
            start_frame: 0,
            start_beat: 0.0,
            tempo_bpm: 120.0,
            sample_rate: 48_000,
            tsig_num: 4,
            tsig_denom: 4,
            bar_number: 0,
            bar_start_beats: 0.0,
        },
        events: &events,
        audio: &mut audio,
        offset: 0,
        frames: 256,
        feedback: &mut feedback,
        dropped: &dropped,
    });
    dropped.load(Ordering::Relaxed)
}
