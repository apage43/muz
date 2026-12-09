use super::*;
use muz_types::*;
const RATE: u32 = 48000;
pub(crate) fn process(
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
    let _ = k.process(
        transport,
        events,
        &mut AudioBlock {
            inputs: &[input, input],
            sidechain: side,
            outputs: &mut [&mut out],
            frames: input.len(),
        },
    );
    out
}
pub(crate) fn note(pitch: f64) -> GestureEvent {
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
    // Devices that read an asset get a small fixture once they report it missing.
    let fixtures = tempfile::tempdir().unwrap();
    let tone: Vec<f32> = (0..4800).map(|n| (n as f32 * 0.05).sin() * 0.5).collect();
    let wav = fixtures.path().join("tone_c4.wav");
    write_wav_stereo(&wav, RATE, &tone, &tone).unwrap();
    let sfz = fixtures.path().join("tone.sfz");
    std::fs::write(&sfz, "<region> sample=tone_c4.wav pitch_keycenter=60\n").unwrap();
    for spec in builtin_device_specs() {
        let mut instance = DeviceInstanceSpec {
            node_id: NodeId(1),
            path: String::new(),
            spec,
            param_values: vec![],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        };
        if let Err(KernelError::MissingAsset { type_id, .. }) = instantiate_kernel(&instance, RATE)
        {
            let fixture = match type_id.as_str() {
                "sampler.sfz" => &sfz,
                "sampler.dir" => fixtures.path(),
                "fx.convolution" => &wav,
                other => panic!("no asset fixture for `{other}`"),
            };
            instance.asset_path = Some(fixture.to_str().unwrap().to_owned());
        }
        let mut kernel = instantiate_kernel(&instance, RATE).unwrap();
        let glide = GestureEvent {
            sample_offset: 92,
            kind: GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(3),
                tone_id: DefId(4),
                predecessor_tone_id: DefId(2),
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
        let mut restored = instantiate_kernel(&instance, RATE).unwrap();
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

fn stereo(
    k: &mut dyn AudioKernel,
    events: &[GestureEvent],
    left: &[f32],
    right: &[f32],
) -> [Vec<f32>; 2] {
    let frames = left.len();
    let mut out = [vec![0.; frames], vec![0.; frames]];
    let [l, r] = &mut out;
    let _ = k.process(
        TransportSlice {
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            start_frame: 0,
            frames: frames as u32,
        },
        events,
        &mut AudioBlock {
            inputs: &[left, right],
            sidechain: &[],
            outputs: &mut [l, r],
            frames,
        },
    );
    out
}
pub(crate) fn snapshot(k: &dyn AudioKernel) -> Vec<u8> {
    let mut bytes = vec![0; k.snapshot_byte_len()];
    assert_eq!(k.write_snapshot(RATE, &mut bytes), Ok(bytes.len()));
    bytes
}
#[test]
fn patch_native_cross_restore_all_ops_and_voice_events() {
    use PatchOp::*;
    let ops = vec![
        NoteFreq,
        NoteVelocity,
        NoteGate,
        Param(ParamIdx(35)),
        DetuneRatio { cents: 12. },
        Mul(0, 4),
        OscSine {
            state_slot: 0,
            freq: 0,
        },
        OscSaw {
            state_slot: 1,
            freq: 5,
        },
        OscTriangle {
            state_slot: 2,
            freq: 0,
        },
        OscSquare {
            state_slot: 3,
            freq: 5,
            duty: 3,
        },
        NoiseWhite { state_slot: 4 },
        Add(6, 7),
        Sub(8, 9),
        Add(11, 12),
        Add(13, 10),
        Const(2300.),
        Const(0.8),
        FilterSvfLp {
            state_slot: 5,
            input: 14,
            cutoff_hz: 15,
            q: 16,
        },
        FilterSvfHp {
            state_slot: 7,
            input: 14,
            cutoff_hz: 15,
            q: 16,
        },
        FilterSvfBp {
            state_slot: 9,
            input: 14,
            cutoff_hz: 15,
            q: 16,
        },
        Add(17, 18),
        Add(20, 19),
        OnePoleLp {
            state_slot: 11,
            input: 21,
            cutoff_hz: 15,
        },
        Tanh(22),
        Clip {
            src: 23,
            min: -0.75,
            max: 0.75,
        },
        EnvAdsr {
            state_slot: 12,
            attack_s: 0.001,
            decay_s: 0.01,
            sustain: 0.8,
            release_s: 0.099,
            one_shot: false,
        },
        Mul(24, 25),
        Div(26, 16),
        Mul(27, 1),
        WaveguideString {
            delay_slot: 0,
            excite: 28,
            freq_hz: 0,
            feedback: 16,
            damping: 3,
        },
        Add(28, 29),
        Mul(2, 30),
    ];
    let p = PatchProgram {
        name: String::new(),
        ops,
        state_f32_slots: 16,
        delay_line_slots: 1,
        out_left: 30,
        out_right: 31,
        ..PatchProgram::default()
    };
    let mut a = VoicePatchKernel::new(NodeId(0), RATE, p.clone()).unwrap();
    let mut b = PatchJitKernel::new(NodeId(0), RATE, p).unwrap();
    let mut events = vec![GestureEvent {
        sample_offset: 0,
        kind: GestureKind::ParamSet {
            param: ParamIdx(35),
            value: 0.6,
        },
    }];
    for slot in 0..16 {
        events.push(GestureEvent {
            sample_offset: slot as u32,
            kind: GestureKind::NoteOn {
                voice_slot: slot,
                voicing_id: DefId(1),
                tone_id: DefId(slot.into()),
                pitch_midi: 50. + f64::from(slot),
                velocity: 0.3,
            },
        });
    }
    events.extend(
        [
            GestureKind::NoteGlide {
                voice_slot: 4,
                voicing_id: DefId(1),
                tone_id: DefId(4),
                predecessor_tone_id: DefId(4),
                target_pitch_midi: 70.,
                velocity: 0.7,
                glide_frames: 1600,
            },
            GestureKind::ParamLinearRamp {
                param: ParamIdx(35),
                target: 0.2,
                duration_frames: 2000,
            },
            GestureKind::VoiceExpression {
                voice_slot: 2,
                param: ParamIdx(35),
                value: 0.1,
            },
            GestureKind::NoteOff {
                voice_slot: 3,
                tone_id: DefId(3),
                release_velocity: 0.,
            },
        ]
        .into_iter()
        .map(|kind| GestureEvent {
            sample_offset: 100,
            kind,
        }),
    );
    let z = [0.; 353];
    let x = stereo(&mut a, &events, &z, &z);
    let y = stereo(&mut b, &events, &z, &z);
    assert!(x[0].iter().any(|x| x.abs() > 0.01));
    assert!(
        x.iter()
            .flatten()
            .zip(y.iter().flatten())
            .all(|(x, y)| (x - y).abs() < 1e-5)
    );
    for swap in [false, true] {
        let blob = if swap { snapshot(&b) } else { snapshot(&a) };
        if swap {
            a.reset(RATE);
            a.read_snapshot(RATE, &blob).unwrap();
        } else {
            b.reset(RATE);
            b.read_snapshot(RATE, &blob).unwrap();
        }
        assert_eq!(stereo(&mut a, &[], &z, &z), stereo(&mut b, &[], &z, &z));
    }
}
#[test]
fn convolution_zero_latency_stereo_and_partition_restore() {
    let left: Vec<_> = (0..293).map(|i| (i as f32 * 0.117).sin() * 0.25).collect();
    let right: Vec<_> = (0..171).map(|i| (i as f32 * 0.314).cos()).collect();
    let mut k = ConvolutionKernel::new(NodeId(1), RATE, &left, &right);
    assert_eq!(
        k.horizon(),
        RenderHorizon::ExactFiniteHistory { frames: 293 }
    );
    let mut pulse = [0.; 117];
    pulse[11] = 1.;
    let x = stereo(&mut k, &[], &pulse, &pulse);
    let checkpoint = snapshot(&k);
    let z = [0.; 493];
    let tail = stereo(&mut k, &[], &z, &z);
    k.reset(RATE);
    k.read_snapshot(RATE, &checkpoint).unwrap();
    assert_eq!(tail, stereo(&mut k, &[], &z, &z));
    for (ch, ir) in [left, right].iter().enumerate() {
        for (i, &v) in x[ch].iter().chain(&tail[ch]).enumerate() {
            let expected = i
                .checked_sub(11)
                .and_then(|n| ir.get(n))
                .copied()
                .unwrap_or(0.);
            assert!((v - expected).abs() < 1e-5);
        }
    }
}
#[test]
fn rack_sums_parallel_serial_chains_across_tiles() {
    let gain = |v| Box::new(GainKernel::new(NodeId(1), v)) as Box<dyn AudioKernel>;
    let mut rack = RackKernel::new(
        NodeId(0),
        RATE,
        vec![vec![gain(0.5), gain(0.5)], vec![gain(0.125)]],
    );
    let l = [1.; 659];
    let r = [-0.5; 659];
    let x = stereo(&mut rack, &[], &l, &r);
    assert_eq!(x[0], [0.375; 659]);
    assert_eq!(x[1], [-0.1875; 659]);
    let blob = snapshot(&rack);
    rack.reset(RATE);
    rack.read_snapshot(RATE, &blob).unwrap();
    assert_eq!(x, stereo(&mut rack, &[], &l, &r));
}
#[test]
fn waveguide_pluck_has_a_tuned_delay_and_exact_tail() {
    let mut k = WaveguideKernel::new(NodeId(1), RATE);
    let x = process(&mut k, &[note(69.)], &[0.; 512], &[]);
    assert!(x[..115].iter().all(|&x| x == 0.));
    assert!(x[117..].iter().any(|x| x.abs() > 0.01));
    let blob = snapshot(&k);
    let y = process(&mut k, &[], &[0.; 733], &[]);
    k.reset(RATE);
    k.read_snapshot(RATE, &blob).unwrap();
    assert_eq!(y, process(&mut k, &[], &[0.; 733], &[]));
}
#[test]
fn float_blocks_preserve_bits_and_reject_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("audio.wv");
    let left: Vec<_> = (0u32..9999)
        .map(|i| f32::from_bits(i.wrapping_mul(0xdeadc0de)))
        .collect();
    let right: Vec<_> = left.iter().rev().copied().collect();
    write_wavpack_stereo(&path, RATE, &left, &right).unwrap();
    let (rate, l, r) = read_wavpack_stereo(&path).unwrap();
    assert_eq!(rate, RATE);
    assert!(
        l.iter()
            .zip(left)
            .chain(r.iter().zip(right))
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    let mut data = std::fs::read(&path).unwrap();
    assert_eq!(&data[..4], b"wvpk");
    data[332] ^= 2;
    std::fs::write(&path, data).unwrap();
    assert!(read_wavpack_stereo(&path).is_err());
}

#[test]
fn sampler_directory_maps_root_and_sfz_release_uses_velocity_and_bounds() {
    let dir = tempfile::tempdir().unwrap();
    write_wav_stereo(
        &dir.path().join("sample_C4.wav"),
        RATE,
        &[1., 0.5, 0.25, 0.125],
        &[1.; 4],
    )
    .unwrap();
    write_wav_stereo(
        &dir.path().join("sample_F#4.wav"),
        RATE,
        &[-1.; 4],
        &[-0.5; 4],
    )
    .unwrap();
    let mut k = SfzKernel::load(NodeId(1), RATE, dir.path()).unwrap();
    assert_eq!(process(&mut k, &[note(66.)], &[0.; 10], &[])[7], -0.8);
    let src = "<global> key=c4 lovel=90 hivel=110 <region> sample=sample_C4.wav offset=1 end=2 transpose=12 tune=-1200 pan=100 <region> trigger=release sample=sample_F#4.wav volume=-6";
    let mut k = SfzKernel::from_text(NodeId(1), RATE, src, dir.path()).unwrap();
    let off = GestureEvent {
        sample_offset: 10,
        kind: GestureKind::NoteOff {
            voice_slot: 0,
            tone_id: DefId(2),
            release_velocity: 0.1,
        },
    };
    let x = stereo(&mut k, &[note(60.), off], &[0.; 18], &[0.; 18]);
    assert_eq!(&x[0][7..10], &[0.; 3]);
    assert_eq!(&x[1][7..10], &[0.8, 0.8, 0.]);
    assert!((x[0][10] + 0.8 * 10f32.powf(-0.3)).abs() < 1e-6);
}
