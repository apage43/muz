use super::*;
use muz_types::*;
const RATE: u32 = 48000;
fn process(
    k: &mut dyn AudioKernel,
    events: &[GestureEvent],
    input: &[f32],
    side: &[&[f32]],
) -> Vec<f32> {
    let mut out = vec![0.; input.len()];
    let transport = TransportSlice {
        start_frame: 0,
        frames: input.len() as u32,
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(0),
    };
    k.process(
        transport,
        events,
        &mut AudioBlock {
            inputs: &[input, input],
            sidechain: side,
            outputs: &mut [&mut out],
            frames: input.len(),
            sample_rate: RATE,
        },
    );
    out
}
fn note(pitch: f64) -> GestureEvent {
    GestureEvent {
        sample_offset: 7,
        kind: GestureKind::NoteOn {
            voice_slot: 0,
            voicing_id: DefId(1),
            tone_id: DefId(2),
            pitch_midi: pitch,
            velocity: 0.8,
        },
    }
}
#[test]
fn instruments_emit_after_onset_and_drums_differ() {
    let mut synth = StudioSynthKernel::new(NodeId(0), RATE);
    let buffer = process(&mut synth, &[note(69.)], &[0.; 512], &[]);
    assert_eq!(buffer[..7], [0.; 7]);
    assert!(buffer.iter().any(|x| x.abs() > 0.001));
    let mut previous = vec![];
    for n in [36, 38, 42, 46, 41, 45, 48, 39, 49] {
        let buffer = process(
            &mut DrumSynthKernel::new(NodeId(0), RATE),
            &[note(n.into())],
            &[0.; 512],
            &[],
        );
        assert_eq!(buffer[..7], [0.; 7]);
        assert!(buffer.iter().any(|x| x.abs() > 0.001));
        assert_ne!(buffer, previous);
        previous = buffer;
    }
}
#[test]
fn compressor_uses_sidechain() {
    let main = [0.02; 2048];
    let mut comp = CompressorKernel::new(NodeId(0), RATE);
    let quiet = process(&mut comp, &[], &main, &[]);
    comp.reset(RATE);
    let ducked = process(&mut comp, &[], &main, &[&[1.; 2048]]);
    assert_eq!(quiet[2047], 0.02);
    assert!(ducked[2047] < quiet[2047] * 0.3);
}
#[test]
fn restore_all_builtin_kernels_during_automation() {
    let signal: Vec<_> = (0..512).map(|n| (n as f32 * 0.07).sin()).collect();
    for spec in builtin_device_specs() {
        let instance = DeviceInstanceSpec {
            node_id: NodeId(1),
            path: String::new(),
            spec,
            param_values: vec![],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
        };
        let mut kernel = instantiate_kernel(&instance, RATE);
        let glide = GestureEvent {
            sample_offset: 92,
            kind: GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(3),
                tone_id: DefId(4),
                target_pitch_midi: 54.,
                velocity: 0.6,
                glide_frames: 1024,
            },
        };
        process(
            &mut *kernel,
            &[
                note(38.),
                glide,
                GestureEvent {
                    sample_offset: 93,
                    kind: GestureKind::ParamLinearRamp {
                        param: ParamIdx(0),
                        target: 0.5,
                        duration_frames: 2000,
                    },
                },
            ],
            &signal,
            &[],
        );
        let mut buf = vec![0; kernel.snapshot_byte_len()];
        assert_eq!(kernel.write_snapshot(RATE, &mut buf), Ok(buf.len()));
        let expected = process(&mut *kernel, &[], &signal, &[]);
        let mut restored = instantiate_kernel(&instance, RATE);
        assert!(matches!(
            restored.read_snapshot(44100, &buf),
            Err(SnapshotError::SampleRateMismatch { .. })
        ));
        restored.read_snapshot(RATE, &buf).unwrap();
        let actual = process(&mut *restored, &[], &signal, &[]);
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "{}",
            instance.spec.type_id
        );
    }
}
#[test]
fn stereo_float_wav_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("roundtrip.wav");
    write_wav_stereo(&path, RATE, &[-1., 0.125], &[1.2, -0.25]).unwrap();
    let mut wav = hound::WavReader::open(path).unwrap();
    assert_eq!(wav.spec().channels, 2);
    assert_eq!(wav.spec().sample_rate, RATE);
    assert_eq!(wav.spec().sample_format, hound::SampleFormat::Float);
    assert_eq!(
        wav.samples().collect::<Result<Vec<f32>, _>>().unwrap(),
        [-1., 1.2, 0.125, -0.25]
    );
}
