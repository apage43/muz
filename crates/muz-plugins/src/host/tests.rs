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
    event: PluginEvent,
}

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
                seen: Vec::with_capacity(1024),
                report: self.report.clone(),
                _attachment: attachment,
            }),
            latency_frames: 17,
        })
    }
    fn processor_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }
    fn deactivate(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        Err(HostError::StateUnsupported)
    }
    fn load_state(&mut self, _: &[u8]) -> Result<(), HostError> {
        Err(HostError::StateUnsupported)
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
    let frames = left.len();
    let mut right = vec![0.0; frames];
    let mut outputs = [left, &mut right[..]];
    let mut audio = AudioBlock {
        inputs: &[],
        sidechain: &[],
        outputs: &mut outputs,
        frames,
        sample_rate: 48_000,
    };
    let ops = heap_ops_during(|| kernel.process(transport(frames as u32), events, &mut audio));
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
    events.extend((0..MAX_BLOCK_EVENTS).map(|_| {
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
    // The recorder keeps the first 1024; drops happen only to parameters.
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
