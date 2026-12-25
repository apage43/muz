use muz_kernels::{
    PatchJitKernel, VoicePatchKernel, builtin_device_specs, generate_procedural_ir,
    instantiate_kernel, write_wav_stereo,
};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob};
use muz_types::*;
use std::f32::consts::TAU;

const RATE: u32 = 16_000;
const ID: NodeId = NodeId(7);

fn transport(start: usize, n: usize) -> TransportSlice {
    let ticks = |frames: usize| ScoreTick((2 * CANONICAL_PPQ * frames as i64) / i64::from(RATE));
    TransportSlice {
        start_frame: start as u64,
        start_tick: ticks(start),
        end_tick: ticks(start + n),
        frames: n as u32,
    }
}

fn render(
    kernel: &mut dyn AudioKernel,
    start: usize,
    x: &[Vec<f32>; 2],
    events: &[GestureEvent],
) -> [Vec<f32>; 2] {
    render_keyed(kernel, start, x, events, &[])
}

fn render_keyed(
    kernel: &mut dyn AudioKernel,
    start: usize,
    x: &[Vec<f32>; 2],
    events: &[GestureEvent],
    sidechain: &[&[f32]],
) -> [Vec<f32>; 2] {
    let n = x[0].len();
    let [mut l, mut r] = [vec![0.; n], vec![0.; n]];
    let _ = kernel.process(
        transport(start, n),
        events,
        &mut AudioBlock {
            inputs: &[&x[0], &x[1]],
            sidechain,
            outputs: &mut [&mut l, &mut r],
            frames: n,
        },
    );
    [l, r]
}
fn continuation(
    kernel: &mut dyn AudioKernel,
    start: usize,
    x: &[Vec<f32>; 2],
    events: &[GestureEvent],
) -> [Vec<f32>; 2] {
    let mut state = vec![0; kernel.snapshot_byte_len()];
    assert_eq!(
        kernel.write_snapshot(RATE, &mut state).unwrap(),
        state.len()
    );
    let expected = render(kernel, start, x, events);
    kernel.reset(RATE);
    kernel.read_snapshot(RATE, &state).unwrap();
    assert_eq!(expected, render(kernel, start, x, events));
    expected
}
fn silence(n: usize) -> [Vec<f32>; 2] {
    [vec![0.; n], vec![0.; n]]
}
fn impulse(n: usize) -> [Vec<f32>; 2] {
    let mut x = silence(n);
    x[0][0] = 1.;
    x[1][0] = -0.5;
    x
}
fn set(offset: u32, param: u16, value: f32) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::ParamSet {
            param: ParamIdx(param),
            value,
        },
    }
}
fn note(offset: u32, key: u8, slot: u16) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(1),
            tone_id: DefId(slot as u64 + 1),
            pitch_midi: f64::from(key),
            velocity: 0.8,
        },
    }
}
fn off(offset: u32, slot: u16) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::NoteOff {
            voice_slot: slot,
            tone_id: DefId(slot as u64 + 1),
            release_velocity: 0.,
        },
    }
}
fn at(offset: u32, kind: GestureKind) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind,
    }
}

fn program(ops: Vec<PatchOp>, left: u16, right: u16) -> PatchProgram {
    PatchProgram {
        ops,
        out_left: left,
        out_right: right,
        ..PatchProgram::default()
    }
}
fn fx_patch(ops: Vec<PatchOp>, left: u16, right: u16) -> PatchProgram {
    PatchProgram {
        is_fx: true,
        ..program(ops, left, right)
    }
}
fn instance(id: &str) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: ID,
        path: id.into(),
        spec: builtin_device_specs()
            .into_iter()
            .find(|s| s.type_id == id)
            .unwrap(),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}
fn parameters(device: &mut DeviceInstanceSpec, values: &[(u16, f32)]) {
    device.param_values = values.iter().map(|&(i, v)| (ParamIdx(i), v)).collect();
}
fn close(a: f32, b: f32, epsilon: f32) {
    assert!((a - b).abs() <= epsilon, "expected {b}, got {a}");
}

#[test]
fn patch_fx_stereo_and_registry_dispatch() {
    use PatchOp::*;
    let p = fx_patch(vec![AudioInL, AudioInR, Const(-0.25), Mul(1, 2)], 3, 0);
    let mut d = instance("fx.gain");
    d.patch = Some(p.clone());
    let mut registered = instantiate_kernel(&d, RATE).unwrap();
    let mut interpreted = VoicePatchKernel::new(ID, RATE, p).unwrap();
    let input = [vec![0.5, 1.], vec![-1., 0.25]];
    let expected = [vec![0.25, -0.0625], input[0].clone()];
    assert_eq!(render(&mut *registered, 0, &input, &[]), expected);
    assert_eq!(render(&mut interpreted, 0, &input, &[]), expected);
}

#[test]
fn feedback_delay_edges_resolve_after_all_ops() {
    use PatchOp::*;
    for interp in [0, 1] {
        let p = PatchProgram {
            delay_line_slots: 2,
            feedback_edges: vec![(4, 5)],
            ..fx_patch(
                vec![
                    Const(4. / RATE as f32),
                    Const(0.5),
                    Const(0.),
                    AudioInL,
                    DelayRead {
                        delay_slot: 0,
                        delay_s: 0,
                        max_s: 0.01,
                        interp,
                    },
                    DelayWrite {
                        delay_slot: 1,
                        input: 6,
                        feedback: 1,
                        damping: 2,
                    },
                    Add(3, 2),
                ],
                4,
                4,
            )
        };
        let mut a = VoicePatchKernel::new(ID, RATE, p.clone()).unwrap();
        let mut b = PatchJitKernel::new(ID, RATE, p).unwrap();
        let x = render(&mut a, 0, &impulse(9), &[]);
        assert_eq!(x[0], [0., 0., 0., 0., 1., 0., 0., 0., 0.5]);
        let mut state = vec![0; a.snapshot_byte_len()];
        a.write_snapshot(RATE, &mut state).unwrap();
        b.read_snapshot(RATE, &state).unwrap();
        assert_eq!(
            render(&mut a, 9, &silence(16), &[]),
            render(&mut b, 9, &silence(16), &[])
        );
    }
}

#[test]
fn fractional_delay_thiran_preserves_impulse_energy() {
    use PatchOp::*;
    let make = |interp| PatchProgram {
        delay_line_slots: 1,
        ..fx_patch(
            vec![
                Const(4.5 / RATE as f32),
                Const(0.),
                AudioInL,
                DelayRead {
                    delay_slot: 0,
                    delay_s: 0,
                    max_s: 0.01,
                    interp,
                },
                DelayWrite {
                    delay_slot: 0,
                    input: 2,
                    feedback: 1,
                    damping: 1,
                },
            ],
            3,
            3,
        )
    };
    for (mode, energy) in [(0, 0.5), (1, 1.)] {
        let mut k = VoicePatchKernel::new(ID, RATE, make(mode)).unwrap();
        let y = render(&mut k, 0, &impulse(256), &[]);
        close(y[0].iter().map(|v| v * v).sum(), energy, 1e-5);
    }
}

#[test]
fn bow_junction_drives_a_delayed_string_with_no_external_excitation() {
    use PatchOp::*;
    let p = PatchProgram {
        state_f32_slots: 1,
        delay_line_slots: 2,
        feedback_edges: vec![(4, 14), (5, 15)],
        ..program(
            vec![
                Const(14.5 / RATE as f32),
                Const(39.5 / RATE as f32),
                Const(0.),
                Const(0.25),
                DelayRead {
                    delay_slot: 0,
                    delay_s: 0,
                    max_s: 0.02,
                    interp: 1,
                },
                DelayRead {
                    delay_slot: 1,
                    delay_s: 1,
                    max_s: 0.02,
                    interp: 1,
                },
                Const(0.4),
                Const(1.),
                BowJunction {
                    state_slot: 0,
                    v_h: 4,
                    v_bow: 3,
                    force: 6,
                    v_hr: 5,
                    z_eff: 7,
                    mu_s: 1.2,
                    mu_d: 0.25,
                    v0: 0.08,
                    noise: 0.,
                },
                Const(-0.98),
                Const(-0.49),
                Mul(8, 10),
                Mul(5, 9),
                Mul(4, 9),
                DelayWrite {
                    delay_slot: 0,
                    input: 16,
                    feedback: 2,
                    damping: 2,
                },
                DelayWrite {
                    delay_slot: 1,
                    input: 17,
                    feedback: 2,
                    damping: 2,
                },
                Add(11, 12),
                Add(11, 13),
            ],
            8,
            16,
        )
    };
    let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
    let warm = render(&mut k, 0, &silence(2048), &[note(0, 60, 0)]);
    let y = continuation(&mut k, 2048, &silence(2048), &[]);
    assert!(warm[0].iter().chain(&y[0]).all(|x| x.is_finite()));
    let range = y[0]
        .iter()
        .copied()
        .fold((1f32, -1f32), |(lo, hi), v| (lo.min(v), hi.max(v)));
    assert!(range.1 - range.0 > 0.03, "{range:?}");
}

#[test]
fn wavetable_morph_and_all_four_warps_change_output() {
    use PatchOp::*;
    let sine: Vec<_> = (0..128).map(|i| (TAU * i as f32 / 128.).sin()).collect();
    let cosine: Vec<_> = (0..128).map(|i| (TAU * i as f32 / 128.).cos()).collect();
    let mut renders = Vec::new();
    for (mode, warp) in [(0, 0.), (1, 0.62), (2, 2.4), (3, 0.65), (4, -0.6)] {
        let p = PatchProgram {
            state_f32_slots: 1,
            wavetables: vec![vec![sine.clone(), cosine.clone()]],
            ..program(
                vec![
                    Const(131.),
                    Param(ParamIdx(0)),
                    Const(warp),
                    Wavetable {
                        state_slot: 0,
                        table_idx: 0,
                        freq: 0,
                        position: 1,
                        warp_mode: mode,
                        warp: 2,
                    },
                ],
                3,
                3,
            )
        };
        let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
        let y = render(&mut k, 0, &silence(512), &[note(0, 60, 0), set(200, 0, 1.)]);
        assert!(y[0].iter().all(|v| v.is_finite() && v.abs() < 1.05));
        assert!(renders.iter().all(|prior| prior != &y[0]));
        if mode == 0 {
            close(y[0][0], 0., 1e-6);
            close(y[0][200], (TAU * 131. * 200. / RATE as f32).cos(), 1e-4);
        }
        continuation(&mut k, 512, &silence(777), &[]);
        renders.push(y[0].clone());
    }
}

#[test]
fn adaa_integrates_piecewise_linear_shape_between_samples() {
    use PatchOp::*;
    let p = PatchProgram {
        state_f32_slots: 2,
        shape_tables: vec![vec![[-1., 1.], [0., 0.], [1., 1.]]],
        ..fx_patch(
            vec![
                AudioInL,
                Shape {
                    state_slot: 0,
                    table_idx: 0,
                    src: 0,
                    adaa: true,
                },
                Shape {
                    state_slot: 1,
                    table_idx: 0,
                    src: 0,
                    adaa: false,
                },
            ],
            1,
            2,
        )
    };
    let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
    let y = render(&mut k, 0, &[vec![-1., 1., 1., 0.], vec![0.; 4]], &[]);
    assert_eq!(y, [vec![1., 0.5, 1., 0.5], vec![1., 1., 1., 0.]]);
    continuation(&mut k, 4, &impulse(65), &[]);
}

#[test]
fn transport_expression_and_note_state_are_sample_accurate() {
    use PatchOp::*;
    let p = program(
        vec![
            SongBeats,
            NoteExpr { slot: 6 },
            Mul(0, 1),
            NoteAge,
            SongSeconds,
            Tempo,
            SampleRate,
            TargetFreq,
            NoteFreq,
            Sub(7, 8),
        ],
        2,
        9,
    );
    let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
    let y = render(
        &mut k,
        4000,
        &silence(160),
        &[
            note(0, 69, 0),
            at(
                10,
                GestureKind::VoiceExpression {
                    voice_slot: 0,
                    param: ParamIdx(6),
                    value: 0.8,
                },
            ),
            at(
                20,
                GestureKind::NoteGlide {
                    voice_slot: 0,
                    voicing_id: DefId(1),
                    tone_id: DefId(2),
                    predecessor_tone_id: DefId(1),
                    target_pitch_midi: 81.,
                    glide_frames: 20,
                    velocity: 0.8,
                },
            ),
        ],
    );
    close(y[0][9], 0.4009, 1e-6);
    close(y[0][10], 0.401, 1e-6);
    close(y[1][20], 440., 1e-5);
    assert_eq!(y[1][40], 0.);
    continuation(&mut k, 4160, &silence(200), &[]);

    let p = program(vec![KeysHeld { gap_s: 0.01 }, NoteAge], 0, 1);
    let mut k = VoicePatchKernel::new(ID, RATE, p).unwrap();
    let y = render(
        &mut k,
        0,
        &silence(500),
        &[
            note(0, 60, 0),
            off(4, 0),
            note(8, 62, 1),
            off(9, 1),
            note(200, 64, 2),
        ],
    );
    assert_eq!([y[0][0], y[0][8], y[0][200]], [0., 1., 0.]);
    close(y[1][201], 1. / RATE as f32, 1e-7);

    let mut k = VoicePatchKernel::new(
        ID,
        RATE,
        fx_patch(vec![SongSeconds, Tempo, SampleRate, Sub(2, 1)], 0, 3),
    )
    .unwrap();
    let y = render(&mut k, 8000, &silence(32), &[]);
    assert_eq!(y[0][0], 0.5);
    assert_eq!(y[1][0], RATE as f32 - 120.);
}

#[test]
fn oversampling_preserves_dc_stereo_latency_and_checkpoints() {
    use PatchOp::*;
    for (factor, latency) in [(2, 16), (4, 24)] {
        let mut p = fx_patch(vec![AudioInL, AudioInR], 0, 1);
        p.oversample = factor;
        let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
        assert_eq!(k.latency_frames(), latency);
        let y = render(&mut k, 0, &impulse(128), &[]);
        let peak = y[0]
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0;
        assert_eq!(peak, latency as usize);
        close(y[0].iter().sum(), 1., 1e-5);
        assert!(y[0].iter().zip(&y[1]).all(|(&l, &r)| l * -0.5 == r));
        let y = continuation(&mut k, 128, &[vec![0.7; 512], vec![0.2; 512]], &[]);
        close(y[0][511], 0.7, 1e-6);
        close(y[1][511], 0.2, 1e-6);
    }
}

#[test]
fn oscillator_filter_envelope_and_math_ops_execute() {
    use PatchOp::*;
    let p = PatchProgram {
        state_f32_slots: 9,
        ..program(
            vec![
                Const(340.),
                Const(0.35),
                Const(0.),
                Const(0.7),
                Const(0.01),
                Osc {
                    state_slot: 0,
                    waveform: 2,
                    freq: 0,
                    duty: 1,
                    fm: 3,
                    phase: 2,
                },
                OnePoleHp {
                    state_slot: 1,
                    input: 5,
                    cutoff_hz: 0,
                },
                Allpass1 {
                    state_slot: 2,
                    input: 6,
                    freq_hz: 0,
                },
                FilterNotch {
                    state_slot: 3,
                    input: 7,
                    cutoff_hz: 0,
                    q: 3,
                },
                Resonator {
                    state_slot: 4,
                    input: 8,
                    freq_hz: 0,
                    decay_s: 4,
                },
                Hold {
                    state_slot: 5,
                    input: 9,
                    rate_hz: 0,
                },
                Slew {
                    state_slot: 6,
                    input: 10,
                    rise_s: 4,
                    fall_s: 4,
                },
                Mseg {
                    state_slot: 7,
                    attack: vec![(0.004, 0.7, 1.)],
                    release: vec![(0.01, 0., 2.)],
                    sustain: 0.7,
                    one_shot: false,
                },
                Abs(11),
                Clamp {
                    src: 13,
                    min: 2,
                    max: 3,
                },
                Mul(12, 14),
                Const(4.),
                Sqrt(16),
                Recip(17),
                Log2(18),
                Exp2(19),
            ],
            15,
            20,
        )
    };
    let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
    let y = render(&mut k, 0, &silence(512), &[note(0, 60, 0), off(300, 0)]);
    assert!(y[0].iter().all(|v| v.is_finite()));
    assert!(y[0][20..300].iter().any(|&v| v > 0.01));
    assert_eq!(y[0][480], 0.);
    assert_eq!(&y[1][..300], &[0.5; 300]);
}

#[test]
fn zone_reader_selects_and_interpolates_stereo_and_resumes_one_shot() {
    use PatchOp::*;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zone.wav");
    let left: Vec<_> = (0..30).map(|i| i as f32 / 32.).collect();
    let right: Vec<_> = left.iter().map(|&x| -x).collect();
    write_wav_stereo(&path, RATE, &left, &right).unwrap();
    let p = PatchProgram {
        state_f32_slots: 2,
        sample_zones: vec![SampleZoneSpec {
            path: path.to_string_lossy().into_owned(),
            one_shot: true,
            lokey: 60,
            hikey: 60,
            offset_s: 2. / f64::from(RATE),
            ..SampleZoneSpec::default()
        }],
        ..program(
            vec![
                Const(0.5),
                ZoneReader {
                    state_slot: 0,
                    first_zone: 0,
                    zone_count: 1,
                    channel: 1,
                    speed: 0,
                },
                ZoneReader {
                    state_slot: 1,
                    first_zone: 0,
                    zone_count: 1,
                    channel: 2,
                    speed: 0,
                },
            ],
            1,
            2,
        )
    };
    let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
    let y = render(&mut k, 0, &silence(5), &[note(0, 60, 0), off(1, 0)]);
    assert_eq!(y[0], [2., 2.5, 3., 3.5, 4.].map(|v| v / 32.));
    assert!(y[0].iter().zip(&y[1]).all(|(&l, &r)| l == -r));
    let y = continuation(&mut k, 5, &silence(80), &[]);
    assert_eq!(y[0][0], 4.5 / 32.);
    assert_eq!(y[0][60], 0.);
}

#[test]
fn procedural_irs_convolve_stereo_across_partition_checkpoints() {
    let specs = [
        ProceduralIrSpec::PlateBody {
            low_modes: vec![[110., 0.3, 0.22, -0.7]],
            f_lo: 420.,
            f_hi: 6500.,
            density: 0.004,
            eta_curve: vec![[420., 0.01], [6500., 0.06]],
            direct_ratio: vec![[420., 0.8], [6500., 0.2]],
            taps: 361,
            seed: 11,
        },
        ProceduralIrSpec::ModalBank {
            modes: vec![[733., 0.4, 0.07, 0.85]],
            taps: 361,
            direct: 0.25,
        },
        ProceduralIrSpec::MinPhase {
            points_hz_db: vec![[0., 0.], [300., 0.], [1700., -21.], [8000., -30.]],
            taps: 361,
        },
    ];
    for (i, spec) in specs.into_iter().enumerate() {
        let (left, right) = generate_procedural_ir(&spec, f64::from(RATE));
        assert_ne!(left, vec![0.; 361]);
        assert_eq!(left == right, i == 2);
        let mut d = instance("fx.convolution");
        d.extra = Some(Box::new(DeviceExtraSpec {
            procedural_ir: Some(spec),
            ..DeviceExtraSpec::default()
        }));
        parameters(&mut d, &[(1, 6.020_6)]);
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let y = render(&mut *k, 0, &impulse(71), &[]);
        let rest = continuation(&mut *k, 71, &silence(350), &[]);
        for (j, (&l, &r)) in left.iter().zip(&right).enumerate() {
            let v = |ch: usize| if j < 71 { y[ch][j] } else { rest[ch][j - 71] };
            close(v(0), 2. * l, 5e-6);
            close(v(1), -r, 5e-6);
        }
    }
    let flat = ProceduralIrSpec::MinPhase {
        points_hz_db: vec![[0., -6.020_6]],
        taps: 64,
    };
    let (left, _) = generate_procedural_ir(&flat, f64::from(RATE));
    close(left[0], 0.5, 1e-6);
    assert!(left[1..].iter().all(|v| v.abs() < 1e-7));
}

const CREATIVE: [&str; 19] = [
    "fx.limiter",
    "fx.chorus",
    "fx.allpass",
    "fx.pitch_shift",
    "fx.sympathetic",
    "fx.granular",
    "fx.stereo",
    "fx.drive",
    "fx.tape",
    "fx.spring",
    "fx.rotary",
    "fx.envelope_filter",
    "fx.bitcrusher",
    "fx.dynamic_eq",
    "fx.transient",
    "fx.morph_filter",
    "fx.freq_shift",
    "fx.stutter",
    "fx.gate",
];
fn signal(start: usize, n: usize) -> [Vec<f32>; 2] {
    std::array::from_fn(|ch| {
        (start..start + n)
            .map(|i| {
                let f = i as f32 * TAU / RATE as f32;
                let amp = if i % 2000 < 850 {
                    0.85
                } else if i % 2000 < 1700 {
                    0.18
                } else {
                    0.005
                };
                amp * ((f * (735. + ch as f32 * 77.)).sin() + 0.33 * (f * 220.).cos())
            })
            .collect()
    })
}

#[test]
fn canonical_registry_and_all_creative_fx_have_exact_stereo_checkpoints() {
    let specs = builtin_device_specs();
    let mut ids: Vec<_> = specs.iter().map(|s| s.type_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), specs.len(), "duplicate built-in device ID");
    for spec in specs {
        assert!(
            spec.params
                .iter()
                .enumerate()
                .all(|(i, p)| p.index == ParamIdx(i as u16))
        );
        assert!(spec.supports_exact_checkpoint);
    }
    let zones = instance("sampler.zones");
    assert_eq!(zones.spec.category, DeviceCategory::Instrument);
    assert_eq!(
        zones
            .spec
            .params
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        ["gain_db", "pan", "release_s", "velocity_track", "attack_ms"]
    );
    let mut outputs = Vec::new();
    for id in CREATIVE {
        let mut d = instance(id);
        match id {
            "fx.limiter" => parameters(&mut d, &[(0, -12.), (2, 7.)]),
            "fx.stereo" => parameters(&mut d, &[(0, 1.35), (1, 4.2), (2, 240.), (3, -0.18)]),
            "fx.gate" => parameters(&mut d, &[(0, -16.), (3, 6.), (4, 15.)]),
            "fx.pitch_shift" => parameters(&mut d, &[(0, 12.)]),
            "fx.freq_shift" => parameters(&mut d, &[(0, 37.), (1, 10.)]),
            "fx.transient" => parameters(&mut d, &[(0, 6.)]),
            "fx.bitcrusher" => parameters(&mut d, &[(0, 8.), (1, 4.)]),
            _ => {}
        }
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let events = if id == "fx.stutter" {
            vec![
                set(2500, 0, 1.),
                set(3000, 2, 1.3),
                set(3400, 3, 1.),
                set(3600, 4, 0.25),
                set(3800, 5, -0.05),
            ]
        } else {
            vec![]
        };
        render(&mut *k, 0, &signal(0, 4107), &events);
        let x = signal(4107, 2531);
        let y = continuation(&mut *k, 4107, &x, &[]);
        assert!(y.iter().flatten().all(|v| v.is_finite()), "{id}");
        assert!(y.iter().all(|ch| ch.iter().any(|v| v.abs() > 1e-4)), "{id}");
        assert_ne!(y[0], y[1], "{id}");
        let discrepancy: f32 = y
            .iter()
            .flatten()
            .zip(x.iter().flatten())
            .map(|(a, b)| (a - b).abs())
            .sum();
        assert!(discrepancy > 1., "{id}: {discrepancy}");
        assert!(outputs.iter().all(|prior| prior != &y), "{id}");
        if id == "fx.limiter" {
            assert_eq!(k.latency_frames(), 112);
            assert!(
                y.iter()
                    .flatten()
                    .all(|&v| v.abs() <= 10f32.powf(-0.6) + 1e-6)
            );
        }
        outputs.push(y);
    }
}

#[test]
fn frequency_shift_rejects_the_image_sideband() {
    let mut d = instance("fx.freq_shift");
    parameters(&mut d, &[(0, 70.), (1, 30.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let input: Vec<_> = (0..RATE * 2)
        .map(|i| (TAU * 1000. * i as f32 / RATE as f32).sin())
        .collect();
    let y = render(&mut *k, 0, &[input.clone(), input], &[]);
    let energy = |samples: &[f32], hz: f32| {
        let (re, im) = samples
            .iter()
            .enumerate()
            .fold((0f64, 0f64), |(a, b), (i, &v)| {
                let (sin, cos) =
                    (std::f64::consts::TAU * f64::from(hz) * i as f64 / f64::from(RATE)).sin_cos();
                (a + f64::from(v) * cos, b + f64::from(v) * sin)
            });
        re * re + im * im
    };
    for (ch, shift) in [100., 40.].into_iter().enumerate() {
        let samples = &y[ch][RATE as usize..];
        assert!(energy(samples, 1000. + shift) > 1000. * energy(samples, 1000. - shift));
    }
}

#[test]
fn gain_inverts_and_upward_compression_lifts_quiet_input() {
    let mut d = instance("fx.gain");
    parameters(&mut d, &[(0, 6.020_6), (1, 1.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    assert_eq!(render(&mut *k, 0, &impulse(4), &[])[0][0], -2.);
    assert_eq!(render(&mut *k, 4, &impulse(4), &[set(0, 1, 0.)])[0][0], 2.);

    let mut d = instance("fx.comp");
    parameters(
        &mut d,
        &[(2, 0.01), (3, 0.01), (5, 1.), (6, -30.), (7, 4.), (8, 3.)],
    );
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let y = render(&mut *k, 0, &[vec![0.001; 150], vec![-0.001; 150]], &[]);
    close(y[0][149], 0.001 * 10_f32.powf(18. / 20.), 1e-7);
    assert_eq!(y[0][149], -y[1][149]);
    let y = continuation(&mut *k, 150, &[vec![0.9; 20], vec![0.5; 20]], &[]);
    assert!(y[0][19] < 0.4);
    let y = render(&mut *k, 170, &impulse(4), &[set(0, 9, 0.)]);
    assert_eq!(y, impulse(4));
}

#[test]
fn delay_ping_pong_reverb_predelay_and_eq_modes() {
    let mut d = instance("fx.delay");
    parameters(&mut d, &[(0, 0.004), (1, 0.5), (2, 1.), (3, 1.), (4, 0.5)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let y = render(&mut *k, 0, &[impulse(200)[0].clone(), vec![0.; 200]], &[]);
    close(y[0][64], 1., 1e-5);
    close(y[1][128], 0.25, 1e-5);
    assert_eq!(y[1][64], 0.);
    continuation(&mut *k, 200, &silence(132), &[]);

    let mut d = instance("fx.reverb");
    parameters(&mut d, &[(2, 1.), (3, 0.8), (4, 23.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let y = render(&mut *k, 0, &impulse(1500), &[]);
    assert!(y[0][..700].iter().all(|&v| v == 0.));
    assert!(y[0][700..].iter().any(|v| v.abs() > 0.003));
    continuation(&mut *k, 1500, &silence(900), &[]);

    let mut outputs = Vec::new();
    for mode in 0..4 {
        let mut d = instance("fx.eq");
        parameters(
            &mut d,
            &[(0, 900.), (1, 0.707), (2, -12.), (3, mode as f32)],
        );
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        outputs.push(render(&mut *k, 0, &impulse(350), &[]));
    }
    assert!(
        outputs
            .iter()
            .enumerate()
            .all(|(i, x)| !outputs[..i].contains(x))
    );
}

#[test]
fn rack_parallel_bands_use_lfo_and_envelope_modulation() {
    let modulator =
        |source, branch_index, device_index, param, param_id: &str, base_value, depth| {
            RackModSpec {
                source,
                target: RackModTarget {
                    branch_index,
                    device_index,
                    param: ParamIdx(param),
                    param_id: param_id.into(),
                },
                base_value,
                depth,
                rate_hz: 25.,
                phase: 0.,
                attack_ms: 3.,
                release_ms: 20.,
            }
        };
    let mut gain_a = instance("fx.gain");
    gain_a.param_values = vec![(ParamIdx(0), -3.)];
    let mut rack = instance("fx.rack");
    let spec = RackSpec {
        branches: vec![
            RackBranchSpec {
                devices: vec![instance("fx.lp"), gain_a],
                gain_db: -1.,
                pan: -1.,
            },
            RackBranchSpec {
                devices: vec![instance("fx.hp"), instance("fx.gain")],
                gain_db: -2.,
                pan: 1.,
            },
        ],
        modulations: vec![
            modulator(RackModSource::LfoSine, 0, 1, 999, "gain_db", -4., 5.),
            modulator(RackModSource::EnvelopeFollower, 1, 1, 0, "", -12., 12.),
            modulator(RackModSource::LfoSquare, 1, u16::MAX, 0, "invert", 0.5, 0.5),
        ],
    };
    let snapshot = |spec| {
        Some(Box::new(DeviceExtraSpec {
            rack: Some(spec),
            ..DeviceExtraSpec::default()
        }))
    };
    rack.extra = snapshot(spec.clone());
    let x = signal(0, 769);
    let mut modulated = instantiate_kernel(&rack, RATE).unwrap();
    let y = render(&mut *modulated, 0, &x, &[]);
    rack.extra = snapshot(RackSpec {
        modulations: vec![],
        ..spec
    });
    let mut baseline = instantiate_kernel(&rack, RATE).unwrap();
    let baseline = render(&mut *baseline, 0, &x, &[]);
    assert_ne!(y[0], baseline[0]);
    assert_ne!(y[1], baseline[1]);
    assert!(y.iter().flatten().all(|x| x.is_finite()));
    continuation(&mut *modulated, 769, &signal(769, 701), &[]);
}

#[test]
fn kit_dispatches_samples_and_patches_with_pan_and_choke() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pad.wav");
    write_wav_stereo(&path, RATE, &vec![0.125; 1024], &vec![0.25; 1024]).unwrap();
    let sample = KitVoiceSource::Sample(Box::new(SampleZoneSpec {
        path: path.to_string_lossy().into_owned(),
        one_shot: true,
        ..SampleZoneSpec::default()
    }));
    let voice = |midi_note, pan_bias, source| KitVoiceSpec {
        name: String::new(),
        midi_note,
        pan_bias,
        source,
        gain_db: 0.,
        choke_group: Some(1),
    };
    let patch = KitVoiceSource::Patch(Box::new(program(vec![PatchOp::Const(0.5)], 0, 0)));
    let mut kit = instance("synth.kit");
    kit.extra = Some(Box::new(DeviceExtraSpec {
        kit: Some(KitSpec {
            voices: vec![voice(36, -1., sample), voice(38, 1., patch)],
        }),
        ..DeviceExtraSpec::default()
    }));
    let mut k = instantiate_kernel(&kit, RATE).unwrap();
    let y = render(
        &mut *k,
        0,
        &silence(200),
        &[note(0, 36, 0), note(64, 38, 1)],
    );
    assert_eq!([y[0][0], y[1][0]], [0.125 * 0.8, 0.]);
    assert_eq!(y[1][64], 0.5);
    assert!(y[0][140] < 0.1);
    assert_eq!(y[0][199], 0.);
    let y = continuation(&mut *k, 200, &silence(81), &[off(55, 1)]);
    assert_eq!(y[1][54], 0.5);
    assert_eq!(y[1][55], 0.);
}

#[test]
fn limiter_anticipates_a_peak_at_the_advertised_latency() {
    let mut d = instance("fx.limiter");
    parameters(&mut d, &[(0, -6.020_6), (1, 80.), (2, 7.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let delayed = k.latency_frames() as usize;
    let mut x = [vec![0.25; 512], vec![-0.125; 512]];
    x[0][200] = 2.;
    let y = render(&mut *k, 0, &x, &[]);
    close(y[0][200 + delayed], 0.5, 1e-6);
    assert!(y[0][199 + delayed] < 0.1);
    assert!(y[0][200] < 0.25);
    assert!(y[0][..delayed].iter().all(|&v| v == 0.));
}

#[test]
fn rack_recalculates_parallel_latency_when_sample_rate_changes() {
    let mut limiter = instance("fx.limiter");
    parameters(&mut limiter, &[(2, 5.)]);
    let rack = RackSpec {
        branches: vec![
            RackBranchSpec {
                devices: vec![limiter],
                ..RackBranchSpec::default()
            },
            RackBranchSpec::default(),
        ],
        ..RackSpec::default()
    };
    let mut k = muz_kernels::RackKernel::from_spec(ID, RATE / 2, &rack).unwrap();
    assert_eq!(k.latency_frames(), 40);
    k.reset(RATE);
    assert_eq!(k.latency_frames(), 80);
    let y = render(&mut k, 0, &impulse(160), &[]);
    assert!(y[0][..80].iter().all(|&v| v == 0.));
    assert!(y[0][80] > 1.5);
    continuation(&mut k, 160, &signal(160, 240), &[]);
}

#[test]
fn limiter_prevents_intersample_crest_overshoot() {
    let rate = 48_000u32;
    let mut d = instance("fx.limiter");
    // ceiling_db = -1.0 dB (~0.89125), release = 60ms, lookahead = 5ms, gain = 0dB
    parameters(&mut d, &[(0, -1.0), (1, 60.), (2, 5.), (3, 0.)]);
    let mut k = instantiate_kernel(&d, rate).unwrap();
    let n = 4096usize;
    let mut l = vec![0.0_f32; n];
    let mut r = vec![0.0_f32; n];
    // Alternating +1.8, +1.8, -1.8, -1.8 crests (worst-case +3dB intersample peak pattern)
    // plus a hot high-frequency sine burst.
    for i in 600..1200 {
        let s = if ((i / 2) % 2) == 0 { 1.8 } else { -1.8 };
        l[i] = s;
        r[i] = -s;
    }
    for i in 1600..3000 {
        let s = 2.0 * (2.0 * std::f32::consts::PI * 9_700.0 * i as f32 / rate as f32).sin();
        l[i] = s;
        r[i] = s;
    }
    let y = render(&mut *k, 0, &[l, r], &[]);
    let ceiling = 10.0_f32.powf(-1.0 / 20.0);
    // Check both sample peak AND 4-point cubic intersample peak stay at or below ceiling!
    let mut max_sample = 0.0_f32;
    let mut max_isp = 0.0_f32;
    for ch in &y {
        for &s in ch {
            max_sample = max_sample.max(s.abs());
        }
        for w in ch.windows(4) {
            let (a, b, d, e) = (w[0], w[1], w[2], w[3]);
            let c0 = b;
            let c1 = 0.5 * (d - a);
            let c2 = a - 2.5 * b + 2.0 * d - 0.5 * e;
            let c3 = 0.5 * (e - a) + 1.5 * (b - d);
            for u in [0.25_f32, 0.5_f32, 0.75_f32] {
                let v = ((c3 * u + c2) * u + c1) * u + c0;
                max_isp = max_isp.max(v.abs());
            }
        }
    }
    assert!(
        max_sample <= ceiling + 1e-4,
        "sample peak {max_sample} exceeded ceiling {ceiling}"
    );
    assert!(
        max_isp <= ceiling * 1.02,
        "intersample peak {max_isp} exceeded ceiling {ceiling} (overshoot {:.2} dB)",
        20.0 * (max_isp / ceiling).log10()
    );
}

#[test]
fn patch_parameters_are_independent_of_velocity_and_note_expression() {
    use PatchOp::*;
    let mut d = instance("fx.gain");
    parameters(&mut d, &[(0, 4200.)]);
    d.patch = Some(program(vec![Param(ParamIdx(0)), NoteVelocity], 0, 1));
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let mut events = vec![];
    for (i, velocity) in [0.1, 0.9, 0.25].into_iter().enumerate() {
        let offset = 2 * i as u32;
        let mut on = note(offset, 69, 0);
        if let GestureKind::NoteOn {
            velocity: value, ..
        } = &mut on.kind
        {
            *value = velocity;
        }
        events.extend([
            on,
            at(
                offset,
                GestureKind::VoiceExpression {
                    voice_slot: 0,
                    param: ParamIdx(6),
                    value: 0.33,
                },
            ),
            off(offset + 1, 0),
        ]);
    }
    let y = render(&mut *k, 0, &silence(6), &events);
    assert_eq!(y[0], [4200., 0., 4200., 0., 4200., 0.]);
    assert_eq!(y[1], [0.1, 0., 0.9, 0., 0.25, 0.]);
}

#[test]
fn upward_compression_follows_amplitude_and_gates_noise() {
    let mut d = instance("fx.comp");
    parameters(
        &mut d,
        &[(1, 1.), (2, 10.), (3, 100.), (5, 1.), (6, -22.), (7, 10.)],
    );
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let noise = [vec![0.0001; 512], vec![-0.0001; 512]];
    assert_eq!(render(&mut *k, 0, &noise, &[]), noise);
    let tone = [vec![0.003; 2048], vec![0.003; 2048]];
    let y = render(&mut *k, 512, &tone, &[]);
    close(y[0][0], 0.003, 1e-7);
    close(y[0][2047], 0.003 * 10_f32.powf(18. / 20.), 1e-7);
    // After a loud cycle, a few quiet samples see the released envelope.
    let y = continuation(&mut *k, 2560, &[vec![0.9; 2048], vec![0.9; 2048]], &[]);
    close(y[0][2047], 0.9, 1e-6);
    let crossings = [vec![0., 1e-5, -1e-5], vec![0., -1e-5, 1e-5]];
    assert_eq!(render(&mut *k, 4608, &crossings, &[]), crossings);
}

#[test]
fn rack_output_trim_applies_after_the_parallel_mix_and_restores() {
    let mut d = instance("fx.rack");
    let mut gain = instance("fx.gain");
    parameters(&mut gain, &[(0, 6.020_6)]);
    d.extra = Some(Box::new(DeviceExtraSpec {
        rack: Some(RackSpec {
            branches: vec![RackBranchSpec {
                devices: vec![gain],
                ..RackBranchSpec::default()
            }],
            ..RackSpec::default()
        }),
        ..DeviceExtraSpec::default()
    }));
    for trim in [-2.5, 2.5] {
        parameters(&mut d, &[(0, 0.5), (1, trim)]);
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let x = [vec![0.5; 16], vec![0.5; 16]];
        let y = render(&mut *k, 0, &x, &[]);
        close(y[0][0], 0.75 * 10_f32.powf(trim / 20.), 1e-6);
        let y = continuation(&mut *k, 16, &x, &[set(0, 1, 0.)]);
        close(y[0][0], 0.75, 1e-6);
    }
}

#[test]
fn reverb_matches_v1_early_and_diffused_arrivals() {
    let n = 1800;
    let mut input = silence(n);
    input[0][0] = 1.;
    input[1][0] = 1.;
    let mut d = instance("fx.reverb");
    parameters(&mut d, &[(0, 0.), (1, 0.5), (2, 1.), (4, 10.), (5, 1.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let y = render(&mut *k, 0, &input, &[]);
    let high = (-TAU * 180. / RATE as f32).exp();
    let damping = 1. - 0.5_f32.powf(48000. / RATE as f32);
    let arrival = |fraction: f32| 160 + (fraction * 0.04 * RATE as f32).round() as usize;
    for (ch, (fraction, gain)) in [(0.07, 0.9), (0.13, 0.85)].into_iter().enumerate() {
        let early = arrival(fraction);
        assert!(y[ch][..early].iter().all(|&v| v == 0.));
        close(y[ch][early], high * gain * 0.66 * damping, 1e-6);
    }

    parameters(&mut d, &[(0, 0.), (2, 1.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let y = render(&mut *k, 0, &input, &[]);
    // Room lines have fractional, slowly modulated lengths: the diffused stream (the v1 direct
    // four-allpass product of the high-passed impulse) arrives linearly interpolated.
    let delay = 1423_f32 * RATE as f32 / 48000.;
    let depth = 1.5 * RATE as f32 / 48000.;
    let first = y[0].iter().position(|&v| v != 0.).unwrap();
    assert!(first + 1 >= (delay - depth) as usize && first <= (delay + depth) as usize + 1);
    let stream = |n: i32| {
        let pre = if n == 0 {
            high
        } else {
            -(1. - high) * high.powi(n)
        };
        0.6_f32.powi(4) * 0.35 * 0.5 * pre
    };
    let fraction = 1. - y[0][first] / stream(0);
    assert!((0.05..0.95).contains(&fraction), "fraction {fraction}");
    for n in 1..4 {
        let expected = fraction * stream(n - 1) + (1. - fraction) * stream(n);
        close(y[0][first + n as usize], expected, 1e-5);
    }
    // Earliest input diffuser return follows the direct four-allpass product.
    let i = first + (149_f32 * RATE as f32 / 48000.).round() as usize;
    assert!(y[0][i] < y[0][i - 1] || y[0][i + 1] < y[0][i]);

    parameters(&mut d, &[(0, 0.84), (2, 1.), (5, 0.5)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    render(&mut *k, 0, &input, &[]);
    let tail = continuation(&mut *k, n, &silence(1600), &[]);
    assert!(tail[0].iter().any(|v| v.abs() > 1e-5));
}

#[test]
fn dynamic_eq_uses_wired_stereo_detector_and_falls_back_to_input() {
    let mut d = instance("fx.dynamic_eq");
    parameters(&mut d, &[(0, 1000.), (4, 18.), (5, 0.1)]);
    let make_signal = |amplitude| {
        (0..1600)
            .map(|i| amplitude * (TAU * i as f32 / 16.).sin())
            .collect::<Vec<_>>()
    };
    let signal = make_signal(0.01);
    let input = [signal.clone(), signal];
    let key = make_signal(1.);
    let quiet = vec![0.; key.len()];
    let mix = |sidechain: &[&[f32]]| {
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        render_keyed(&mut *k, 0, &input, &[], sidechain)
    };
    assert_eq!(d.spec.sidechain_in_channels, 2);
    let silent_key = mix(&[&quiet, &quiet]);
    assert_eq!(silent_key, mix(&[]));
    assert_eq!(silent_key, mix(&[&key]));
    let keyed = mix(&[&quiet, &key]);
    assert!(peak_abs(&keyed[0][1300..]) < 0.005);
}

fn peak_abs(samples: &[f32]) -> f32 {
    samples.iter().map(|v| v.abs()).fold(0., f32::max)
}

#[test]
fn z_plane_presets_match_v1_reference_impulses() {
    let reference = [
        [-0.0049446602, 0.0019897977],
        [0.012021675, 0.009379308],
        [0.008693746, -0.016214222],
        [-0.000761936, -0.0033017066],
        [0.0023903667, 0.016546048],
        [-0.0053332355, -0.00718259],
    ];
    let mut input = silence(32);
    input[0][0] = 0.25;
    input[1][0] = 0.25;
    for (preset, expected) in reference.into_iter().enumerate() {
        let mut d = instance("fx.morph_filter");
        parameters(
            &mut d,
            &[
                (0, 1000.),
                (1, 0.5),
                (2, 0.5),
                (3, 8.),
                (5, preset as f32),
                (6, 0.125),
            ],
        );
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let y = render(&mut *k, 0, &input, &[]);
        for ch in 0..2 {
            close(y[ch][31], expected[ch], 1e-8);
        }
        continuation(&mut *k, 32, &silence(96), &[set(0, 2, 0.9)]);
    }
}

#[test]
fn mono_legato_glides_back_to_held_pitch_with_the_same_envelope_phase() {
    use PatchOp::*;
    for mode in [VoiceMode::Mono, VoiceMode::MonoLegato] {
        let mut d = instance("fx.gain");
        d.voice_mode = mode.clone();
        d.patch = Some(PatchProgram {
            ops: vec![
                NoteFreq,
                EnvAdsr {
                    state_slot: 0,
                    attack_s: 0.1,
                    decay_s: 0.01,
                    sustain: 0.5,
                    release_s: 0.05,
                    one_shot: false,
                },
            ],
            state_f32_slots: 4,
            out_left: 0,
            out_right: 1,
            ..PatchProgram::default()
        });
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let y = render(
            &mut *k,
            0,
            &silence(600),
            &[note(0, 69, 3), note(100, 81, 9)],
        );
        close(y[0][100], 440., 1e-5);
        close(y[0][580], 880., 1e-5);
        match mode {
            VoiceMode::MonoLegato => assert!(y[1][100] > y[1][99]),
            _ => assert!(y[1][100] < y[1][99]),
        }
        let y = continuation(&mut *k, 600, &silence(550), &[off(0, 9), off(520, 3)]);
        close(y[0][0], 880., 1e-5);
        close(y[0][500], 440., 1e-5);
        assert!(y[1][549] < y[1][519]);
    }
}

#[test]
fn allpass_with_zero_pinch_matches_a_single_frequency_cascade() {
    let mut d = instance("fx.allpass");
    parameters(&mut d, &[(0, 1200.), (1, 12.), (2, 0.), (3, 1.), (4, 0.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let input = impulse(64);
    let y = render(&mut *k, 0, &input, &[]);
    let g = (std::f64::consts::PI * 1200. / f64::from(RATE)).tan();
    let gain = g / (1. + g);
    let mut states = [0.; 12];
    for (i, &x) in input[0].iter().enumerate() {
        let mut expected = f64::from(x);
        for s in &mut states {
            let v = (expected - *s) * gain;
            let low = v + *s;
            *s = low + v;
            expected = 2. * low - expected;
        }
        close(y[0][i], expected as f32, 1e-7);
    }
    continuation(&mut *k, 64, &silence(240), &[set(0, 0, 2700.)]);
}

#[test]
fn drive_normalizes_full_scale_and_compensates_oversampling_latency() {
    let mut d = instance("fx.drive");
    for oversample in [1., 2., 4.] {
        parameters(&mut d, &[(0, 3.), (2, 20000.), (6, oversample)]);
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let x = [vec![1.; 512], vec![-1.; 512]];
        let y = render(&mut *k, 0, &x, &[]);
        close(y[0][511], 1., 1e-6);
        close(y[1][511], -1., 1e-6);
        let expected_latency = [0, 0, 16, 0, 24][oversample as usize] as usize;
        assert_eq!(k.latency_frames() as usize, expected_latency);
        k.reset(RATE);
        let dry = render(&mut *k, 0, &impulse(64), &[set(0, 4, 0.)]);
        assert_eq!(dry[0][expected_latency], 1.);
        continuation(&mut *k, 64, &silence(128), &[set(0, 4, 1.)]);
    }

    parameters(&mut d, &[(0, 4.), (2, 20000.), (6, 1.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let y = render(&mut *k, 0, &[vec![0.3], vec![-0.3]], &[]);
    close(y[0][0], 1.2_f32.tanh() / 4_f32.tanh(), 1e-7);
}

/// Level in dB, mean and second-harmonic amplitude of a 220 Hz sine of peak
/// `amplitude` after `fx.drive` at 24 dB.
fn driven(mode: f32, asymmetry: f32, amplitude: f32) -> [f32; 3] {
    let rate = 48_000;
    let mut d = instance("fx.drive");
    let drive = 10f32.powf(24. / 20.);
    parameters(&mut d, &[(0, drive), (1, mode), (3, asymmetry), (6, 4.)]);
    let mut k = instantiate_kernel(&d, rate).unwrap();
    // The second half is whole periods, long after the DC blocker settled.
    let n = rate as usize;
    let phase = |i: usize| (i * 220 % n) as f32 / n as f32 * TAU;
    let x: Vec<f32> = (0..2 * n).map(|i| amplitude * phase(i % n).sin()).collect();
    let [y, _] = render(&mut *k, 0, &[x.clone(), x], &[]);
    let y = &y[n..];
    let mean =
        |f: &dyn Fn(usize) -> f32| (0..n).map(|i| f64::from(f(i))).sum::<f64>() as f32 / n as f32;
    let (re, im) = (
        mean(&|i| y[i] * (2. * phase(i)).cos()),
        mean(&|i| y[i] * (2. * phase(i)).sin()),
    );
    [
        10. * mean(&|i| y[i] * y[i]).max(1e-30).log10(),
        mean(&|i| y[i]),
        2. * re.hypot(im),
    ]
}

#[test]
fn drive_asymmetry_adds_even_harmonics_and_keeps_quiet_signal() {
    for mode in [0., 1., 2., 3., 4.] {
        for amplitude in [0.5, 0.1, 0.03, 0.001] {
            let [even, ..] = driven(mode, 0., amplitude);
            for asymmetry in [-1., -0.25, 0.2, 0.25, 1.] {
                let what = format!("mode {mode}, asymmetry {asymmetry}, amplitude {amplitude}");
                let [level, dc, second] = driven(mode, asymmetry, amplitude);
                assert!(dc.abs() < 1e-4, "{what}: mean {dc}");
                if amplitude == 0.5 {
                    assert!(second > 0.02, "{what}: second harmonic {second}");
                    continue;
                }
                // The rectifier's symmetric level counts the mean that an
                // asymmetric one blocks.
                let loss = if asymmetry.abs() == 1. {
                    18.
                } else if mode == 4. {
                    9.
                } else {
                    4.5
                };
                assert!(level > even - loss, "{what}: {even} dB became {level} dB");
            }
        }
    }
}

#[test]
fn legacy_saw_and_square_use_polyblep_at_the_wrap() {
    use PatchOp::*;
    let patch = PatchProgram {
        ops: vec![
            Const(6000.),
            Const(0.5),
            OscSaw {
                state_slot: 0,
                freq: 0,
            },
            OscSquare {
                state_slot: 1,
                freq: 0,
                duty: 1,
            },
        ],
        out_left: 2,
        out_right: 3,
        state_f32_slots: 2,
        ..PatchProgram::default()
    };
    let mut k = PatchJitKernel::new(ID, RATE, patch).unwrap();
    let y = render(&mut k, 0, &silence(16), &[note(0, 69, 0)]);
    assert_eq!([y[0][0], y[1][0]], [0., 0.]);
    assert_eq!([y[0][8], y[1][8]], [0., 0.]);
    assert!(y[1].iter().any(|v| v.abs() > 0.5));
}

#[test]
fn stereo_chorus_and_stutter_respect_v1_gain_and_delay() {
    let mut stereo = instance("fx.stereo");
    parameters(&mut stereo, &[(3, 0.5)]);
    let mut k = instantiate_kernel(&stereo, RATE).unwrap();
    let y = render(&mut *k, 0, &[vec![1.], vec![1.]], &[]);
    close(y[0][0], 0.5_f32.sqrt(), 1e-7);
    close(y[1][0], 1.5_f32.sqrt(), 1e-7);

    let mut chorus = instance("fx.chorus");
    parameters(&mut chorus, &[(1, 0.), (6, 1.)]);
    let mut k = instantiate_kernel(&chorus, RATE).unwrap();
    let x = impulse(700);
    let y = render(&mut *k, 0, &x, &[]);
    let delay = (0.018 * RATE as f32).round() as usize;
    close(y[0][delay], 1., 1e-4);
    assert!(y[0][delay + 2..].iter().all(|&x| x == 0.));

    let mut k = instantiate_kernel(&instance("fx.stutter"), RATE).unwrap();
    let n = 256;
    let x = [
        vec![0.; n],
        (0..n).map(|i| (i as f32 / 32.).sin()).collect(),
    ];
    // An inactive stutter passes dry audio; `rate` only shapes a held slice.
    let y = render(&mut *k, 0, &x, &[set(0, 2, 0.5)]);
    assert_eq!(y[1], x[1]);
    continuation(&mut *k, n, &x, &[set(12, 2, 1.)]);
}

#[test]
fn mono_legato_sample_kernels_return_to_a_held_note() {
    let dir = tempfile::tempdir().unwrap();
    let sample = dir.path().join("tone.wav");
    let sine: Vec<_> = (0..16_000)
        .map(|i| 0.2 * (TAU * i as f32 / 64.).sin())
        .collect();
    write_wav_stereo(&sample, RATE, &sine, &sine).unwrap();
    let sfz_path = dir.path().join("test.sfz");
    std::fs::write(
        &sfz_path,
        "<region> sample=tone.wav pitch_keycenter=69 ampeg_attack=0.01",
    )
    .unwrap();

    let mut sfz = instance("sampler.sfz");
    sfz.voice_mode = VoiceMode::MonoLegato;
    sfz.asset_path = Some(sfz_path.to_string_lossy().into_owned());

    let mut zones = instance("sampler.zones");
    zones.voice_mode = VoiceMode::MonoLegato;
    zones.extra = Some(Box::new(DeviceExtraSpec {
        zones: vec![SampleZoneSpec {
            path: sample.to_string_lossy().into_owned(),
            root_midi: 69.,
            ..SampleZoneSpec::default()
        }],
        ..DeviceExtraSpec::default()
    }));
    parameters(&mut zones, &[(2, 0.2)]);

    for instance in [sfz, zones] {
        let mut k = instantiate_kernel(&instance, RATE).unwrap();
        let events = [note(0, 69, 2), note(1024, 81, 7)];
        let attack = render(&mut *k, 0, &silence(2600), &events);
        let tail = continuation(&mut *k, 2600, &silence(2400), &[off(0, 7), off(1800, 2)]);
        let crossings = |x: &[f32]| x.windows(2).filter(|w| w[0] <= 0. && w[1] > 0.).count();
        assert!((30..=32).contains(&crossings(&attack[0][1600..2600])));
        assert!((15..=17).contains(&crossings(&tail[0][600..1600])));
        if instance.spec.type_id == "sampler.zones" {
            assert!(peak_abs(&tail[0][2380..]) > 0.02);
        }
    }
}

#[test]
fn patch_expression_defaults_clear_per_note_and_cc64_holds_gate() {
    use PatchOp::*;
    let mut kernel = VoicePatchKernel::new(
        ID,
        RATE,
        program(
            vec![
                NoteExpr { slot: 6 },
                NoteExpr { slot: 7 },
                NoteExpr { slot: 2 },
                NoteExpr { slot: 3 },
                Const(10.),
                Mul(1, 4),
                Add(2, 5),
                Mul(3, 4),
                Add(6, 7),
            ],
            0,
            8,
        ),
    )
    .unwrap();
    let events = [
        note(0, 60, 0),
        at(
            1,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(6),
                value: 0.2,
            },
        ),
        at(
            1,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(7),
                value: 0.1,
            },
        ),
        at(2, GestureKind::ControlChange { cc: 64, value: 1. }),
        off(2, 0),
        at(4, GestureKind::ControlChange { cc: 64, value: 0. }),
        note(5, 62, 0),
    ];
    let y = render(&mut kernel, 0, &silence(6), &events);
    assert_eq!(y[0], [0.8, 0.2, 0.2, 0.2, 0., 0.8]);
    assert_eq!(y[1], [1., 2., 2., 2., 0., 1.]);
}

#[test]
fn adsr_matches_exponential_segments_and_completes_a_short_one_shot() {
    let rate = RATE as f32;
    let (attack, decay, release) = (32. / rate, 96. / rate, 64. / rate);
    let shape = |frame: usize, sustain: f32| {
        let t = frame as f32 / rate;
        if t < attack {
            t / attack
        } else {
            sustain + (1. - sustain) * (-5. * (t - attack) / decay).exp()
        }
    };
    for one_shot in [false, true] {
        let sustain = if one_shot { 0. } else { 0.25 };
        let p = PatchProgram {
            state_f32_slots: 4,
            ops: vec![PatchOp::EnvAdsr {
                state_slot: 0,
                attack_s: attack,
                decay_s: decay,
                sustain,
                release_s: release,
                one_shot,
            }],
            ..Default::default()
        };
        let mut k = VoicePatchKernel::new(ID, RATE, p).unwrap();
        let gate_end = if one_shot { 8 } else { 64 };
        let y = render(
            &mut k,
            0,
            &silence(160),
            &[note(0, 69, 0), off(gate_end, 0)],
        );
        for (frame, &value) in y[0].iter().enumerate() {
            let expected = if frame >= 128 {
                0.
            } else if frame < gate_end as usize || one_shot {
                shape(frame, sustain)
            } else {
                let elapsed = (frame - gate_end as usize + 1) as f32 / rate;
                shape(gate_end as usize - 1, sustain) * (-5. * elapsed / release).exp()
            };
            close(value, expected, 1e-7);
        }
    }
}

#[test]
fn plain_patch_applies_volume_curve_level_and_pan_without_overwriting_param_zero() {
    use PatchOp::*;
    let p = program(vec![Param(ParamIdx(0))], 0, 0);
    let mut k = PatchJitKernel::new(ID, RATE, p).unwrap();
    let expression = |offset, slot, value| {
        at(
            offset,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(slot),
                value,
            },
        )
    };
    let y = render(
        &mut k,
        0,
        &silence(100),
        &[
            note(0, 69, 0),
            set(0, 0, 0.8),
            expression(0, 0, 0.5),
            expression(24, 0, 0.75),
            expression(48, 0, 1.),
            expression(72, 4, 0.5),
            expression(72, 1, -0.5),
        ],
    );
    close(20. * (y[0][0] / 0.8).log10(), -6.0206, 1e-5);
    close(y[0][24], 0.6, 1e-7);
    assert_eq!(y[0][48], 0.8);
    assert_eq!(y[0][..72], y[1][..72]);
    close(y[0][72], 0.4 * 1.5_f32.sqrt(), 1e-7);
    close(y[1][72], 0.4 * 0.5_f32.sqrt(), 1e-7);
}

#[test]
fn sample_zones_apply_velocity_exponent_short_attack_and_stereo_pan() {
    let rate = 48_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("constant.wav");
    write_wav_stereo(&path, rate, &[0.5; 128], &[0.5; 128]).unwrap();
    let mut device = instance("sampler.zones");
    device.extra = Some(Box::new(DeviceExtraSpec {
        zones: vec![SampleZoneSpec {
            path: path.to_string_lossy().into_owned(),
            root_midi: 69.,
            ..Default::default()
        }],
        ..Default::default()
    }));
    parameters(&mut device, &[(1, -0.5), (3, 0.2), (4, 0.3)]);
    let mut k = instantiate_kernel(&device, rate).unwrap();
    let mut on = note(0, 69, 0);
    if let GestureKind::NoteOn { velocity, .. } = &mut on.kind {
        *velocity = 0.25;
    }
    let [mut left, mut right] = [[0.; 32]; 2];
    let _ = k.process(
        transport(0, 32),
        &[on, set(24, 1, 0.5)],
        &mut AudioBlock {
            inputs: &[],
            sidechain: &[],
            outputs: &mut [&mut left, &mut right],
            frames: 32,
        },
    );
    let gain = 0.5 * 0.25_f32.powf(0.2);
    for n in 0..24 {
        let env = ((n + 1) as f32 / 14.4).min(1.);
        close(left[n], gain * env * 1.5_f32.sqrt(), 2e-6);
        close(right[n], gain * env * 0.5_f32.sqrt(), 2e-6);
    }
    close(left[24], gain * 0.5_f32.sqrt(), 2e-6);
    close(right[24], gain * 1.5_f32.sqrt(), 2e-6);
}

#[test]
fn stutter_stops_immediately_and_releases_into_fresh_history() {
    let mut d = instance("fx.stutter");
    parameters(&mut d, &[(1, 256. / RATE as f32)]);
    assert_eq!(
        d.spec.params[2].scale,
        ParamScale::Linear { min: -2., max: 4. }
    );
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let mut input = [vec![0.75; 1000], vec![-0.75; 1000]];
    input[0][512..].fill(0.25);
    input[1][512..].fill(-0.25);
    let y = render(
        &mut *k,
        0,
        &input,
        &[
            set(512, 0, 1.),
            set(530, 2, 0.01),
            set(600, 2, 0.),
            set(630, 0, 0.),
            set(700, 2, 0.5),
        ],
    );
    close(y[0][590], 0.375, 1e-6);
    for ch in &y {
        assert!(ch[600..630].iter().all(|&v| v == 0.));
    }
    // Releasing fades from the stopped slice into the dry input.
    close(y[0][900], 0.25, 1e-7);
    close(y[1][900], -0.25, 1e-7);
}

#[test]
fn stutter_reverse_wrap_tracks_pre_slice_history_with_a_hann_fade() {
    let mut d = instance("fx.stutter");
    parameters(&mut d, &[(1, 256. / RATE as f32)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let slope = (0..900).map(|i| i as f32 / 1024.).collect::<Vec<_>>();
    let y = render(
        &mut *k,
        0,
        &[slope.clone(), slope.clone()],
        &[set(512, 2, -1.), set(512, 0, 1.)],
    );
    close(y[0][766], slope[257], 1e-6);
    close(y[0][767], slope[255], 1e-6);
    for i in 1..64 {
        let weight = (0.5 * (1. - (std::f64::consts::PI * i as f64 / 64.).cos())) as f32;
        close(
            y[0][767 + i],
            slope[255 - i] * (1. - weight) + slope[512 - i] * weight,
            1e-6,
        );
    }
}

#[test]
fn stutter_slice_shrink_keeps_the_initial_capture_onset() {
    let mut d = instance("fx.stutter");
    parameters(&mut d, &[(1, 256. / RATE as f32)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let slope = (0..768).map(|i| i as f32 / 1024.).collect::<Vec<_>>();
    let y = render(
        &mut *k,
        0,
        &[slope.clone(), slope.clone()],
        &[set(512, 0, 1.), set(664, 1, 128. / RATE as f32)],
    );
    close(y[0][664], slope[280], 1e-6);
}

#[test]
fn dynamic_eq_follows_linear_broadband_peak_into_the_soft_knee() {
    let mut d = instance("fx.dynamic_eq");
    parameters(&mut d, &[(2, -18.), (3, 4.), (5, 1.), (8, 1.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let attack = (-1. / (0.001 * f64::from(RATE))).exp();
    let key = [(10f64.powf(-18. / 20.) / (1. - attack)) as f32];
    let actual = render_keyed(&mut *k, 0, &impulse(1), &[], &[&[0.], &key]);
    let cut = (1. - 1. / 4.) * 3. * 3. / 12.;
    let a = 10f32.powf(-cut / 40.);
    let alpha = (TAU * 1000. / RATE as f32).sin() / (2. * 1.5);
    close(actual[0][0], (1. + alpha * a) / (1. + alpha / a), 1e-7);
}

#[test]
fn wavetable_half_octave_band_retains_v1_upper_harmonics() {
    use PatchOp::*;
    let input = (0..2048)
        .map(|i| {
            let phase = TAU * i as f32 / 2048.;
            (80. * phase).sin() + (120. * phase).sin()
        })
        .collect();
    let p = PatchProgram {
        ops: vec![
            Const(60.),
            Const(0.),
            Wavetable {
                state_slot: 0,
                table_idx: 0,
                freq: 0,
                position: 1,
                warp_mode: 0,
                warp: 1,
            },
        ],
        wavetables: vec![vec![input]],
        state_f32_slots: 1,
        out_left: 2,
        out_right: 2,
        ..Default::default()
    };
    let mut scalar = VoicePatchKernel::new(ID, RATE, p.clone()).unwrap();
    let mut k = VoicePatchKernel::new(ID, RATE, p).unwrap();
    let y = render(&mut k, 0, &silence(800), &[note(0, 69, 0)]);
    for start in (0..800).step_by(7) {
        let on = [note(0, 69, 0)];
        let frames = (800 - start).min(7);
        let block = render(
            &mut scalar,
            start,
            &silence(frames),
            if start == 0 { &on } else { &[] },
        );
        for channel in 0..2 {
            assert!(
                block[channel]
                    .iter()
                    .zip(&y[channel][start..])
                    .all(|(a, b)| a.to_bits() == b.to_bits())
            );
        }
    }
    let amplitude = |bin| {
        2. / 800.
            * y[0]
                .iter()
                .enumerate()
                .map(|(i, x)| x * (TAU * (bin * i) as f32 / 800.).sin())
                .sum::<f32>()
    };
    close(amplitude(240), 0.9893, 2e-3);
    close(amplitude(360), 0., 1e-4);
}

#[test]
fn transient_matches_v1_envelopes_and_smoothed_gain() {
    let mut d = instance("fx.transient");
    for param in &d.spec.params[..2] {
        assert_eq!(
            param.scale,
            ParamScale::Decibel {
                min_db: -36.,
                max_db: 36.
            }
        );
    }
    parameters(&mut d, &[(0, 16.), (1, -10.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let input = (0..1800)
        .map(|n| match n {
            0..=127 => 0.5,
            128..=511 => 0.015625,
            512..=1023 => 0.25,
            _ => 0.0002,
        })
        .collect::<Vec<_>>();
    let y = render(&mut *k, 0, &[input.clone(), input.clone()], &[]);
    let mut env = [0.; 3];
    let mut gain_db = 0.;
    let step = |previous: f64, target: f64, ms: f64| {
        let c = (-1000. / (ms * f64::from(RATE))).exp();
        target + c * (previous - target)
    };
    for (n, &x) in input.iter().enumerate() {
        let x = f64::from(x);
        for (v, (attack, release)) in env.iter_mut().zip([(0.15, 4.), (14., 120.), (54., 384.)]) {
            *v = step(*v, x, if x > *v { attack } else { release });
        }
        let [fast, medium, slow] = env.map(|v| 20. * v.max(1e-12).log10());
        let floor = ((fast.max(slow) + 78.) / 6.).clamp(0., 1.);
        let a = ((fast - medium).max(0.) / 10.).tanh();
        let s = ((slow - fast).max(0.) / 14.).tanh();
        gain_db = step(
            gain_db,
            (16. * a - 10. * s) * floor * floor * (3. - 2. * floor),
            3.,
        );
        let wet = x * 10f64.powf(gain_db / 20.);
        let expected = if wet > 2. {
            2. + (wet - 2.).tanh()
        } else {
            wet
        };
        close(y[0][n], expected as f32, 2e-7);
    }
}

#[test]
fn delay_default_repeats_undamped_impulses() {
    let mut d = instance("fx.delay");
    assert_eq!(d.spec.params[4].default_value, 0.);
    parameters(&mut d, &[(0, 16. / RATE as f32), (1, 0.5), (2, 1.)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let y = render(&mut *k, 0, &impulse(64), &[]);
    for (i, &v) in y[0].iter().enumerate() {
        close(
            v,
            match i {
                16 => 1.,
                32 => 0.5,
                48 => 0.25,
                _ => 0.,
            },
            1e-7,
        );
    }
}

#[test]
fn bitcrusher_supports_fractional_period_and_bit_depth() {
    let mut d = instance("fx.bitcrusher");
    parameters(&mut d, &[(0, 3.5), (1, 2.5)]);
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    let x = [0.3, 0., 0., 0.55, 0., 0.8, 0., 0., -0.3, 0.];
    let y = render(&mut *k, 0, &[x.to_vec(), x.to_vec()], &[]);
    let scale = 2f32.powf(2.5);
    for (i, source) in [0, 0, 0, 3, 3, 5, 5, 5, 8, 8].into_iter().enumerate() {
        close(y[0][i], (x[source] * scale).round() / scale, 1e-7);
    }
}

#[test]
fn upward_compressor_tapers_gain_from_minus_78_to_minus_72_db() {
    let mut d = instance("fx.comp");
    parameters(&mut d, &[(1, 1.), (2, 0.01), (5, 1.), (6, -22.), (7, 10.)]);
    for (db, boost) in [(-79., 0.), (-75., 9.), (-72., 18.), (-71., 18.)] {
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let x = 10f32.powf(db / 20.);
        let y = render(&mut *k, 0, &[vec![x; 64], vec![x; 64]], &[]);
        close(y[0][63], x * 10f32.powf(boost / 20.), 1e-8);
    }
}

#[test]
fn direct_triangle_matches_leaky_square_integrator() {
    use PatchOp::*;
    let p = PatchProgram {
        ops: vec![
            Const(2000.),
            Const(0.),
            OscTriangle {
                state_slot: 0,
                freq: 0,
            },
            Osc {
                state_slot: 1,
                waveform: 3,
                freq: 0,
                duty: 1,
                fm: 1,
                phase: 1,
            },
        ],
        state_f32_slots: 2,
        out_left: 2,
        out_right: 3,
        ..Default::default()
    };
    let mut k = VoicePatchKernel::new(ID, RATE, p).unwrap();
    let y = render(&mut k, 0, &silence(32), &[note(0, 69, 0)]);
    assert_eq!(y[0], y[1]);
    let mut integrator = 0.;
    for (n, &v) in y[0].iter().enumerate() {
        let square = [0., 1., 1., 1., 0., -1., -1., -1.][n % 8];
        integrator = 0.5 * square + 0.5 * integrator;
        assert_eq!(v, integrator);
    }
}

fn dbfs(v: f32) -> f32 {
    20. * v.abs().max(1e-12).log10()
}

fn pearson_corr(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len()) as f64;
    let mean_a = a.iter().map(|&x| f64::from(x)).sum::<f64>() / n;
    let mean_b = b.iter().map(|&x| f64::from(x)).sum::<f64>() / n;
    let mut num = 0.0;
    let mut da = 0.0;
    let mut db = 0.0;
    for (&x, &y) in a.iter().zip(b) {
        let dx = f64::from(x) - mean_a;
        let dy = f64::from(y) - mean_b;
        num += dx * dy;
        da += dx * dx;
        db += dy * dy;
    }
    num / (da * db).sqrt().max(1e-24)
}

#[test]
fn delay_read_allpass_code_2_and_bowed_cello_waveguide_render_cleanly() {
    use PatchOp::*;
    // 1. Verify DelayRead interp=2 ("allpass"/"thiran" from muz-sema) validates and preserves energy.
    let allpass = PatchProgram {
        delay_line_slots: 1,
        ..fx_patch(
            vec![
                Const(4.5 / RATE as f32),
                Const(0.),
                AudioInL,
                DelayRead {
                    delay_slot: 0,
                    delay_s: 0,
                    max_s: 0.01,
                    interp: 2,
                },
                DelayWrite {
                    delay_slot: 0,
                    input: 2,
                    feedback: 1,
                    damping: 1,
                },
            ],
            3,
            3,
        )
    };
    let mut ap_k = VoicePatchKernel::new(ID, RATE, allpass).unwrap();
    let ap_y = render(&mut ap_k, 0, &impulse(256), &[]);
    close(ap_y[0].iter().map(|v| v * v).sum(), 1.0, 1e-5);

    // 2. Bowed cello waveguide using interp=2, oversample=2, and Poly + MonoLegato voice modes.
    let ops = vec![
        Const(55.0),    // 0
        Const(10000.0), // 1
        NoteFreq,       // 2
        Clamp {
            src: 2,
            min: 0,
            max: 1,
        }, // 3
        Recip(3),       // 4
        Const(0.00025), // 5
        Const(0.024),   // 6
        Clamp {
            src: 4,
            min: 5,
            max: 6,
        }, // 7: period
        Const(0.14),    // 8
        Mul(7, 8),      // 9: bridge_delay_s
        Const(0.86),    // 10
        Mul(7, 10),     // 11: nut_delay_s
        DelayRead {
            delay_slot: 0,
            delay_s: 9,
            max_s: 0.008,
            interp: 2,
        }, // 12: bridge_dl
        DelayRead {
            delay_slot: 1,
            delay_s: 11,
            max_s: 0.025,
            interp: 2,
        }, // 13: nut_dl
        Const(1850.0),  // 14: brightness
        OnePoleLp {
            state_slot: 0,
            input: 12,
            cutoff_hz: 14,
        }, // 15
        Const(-0.978),  // 16
        Mul(15, 16),    // 17: vb
        Const(2405.0),  // 18: brightness * 1.3
        OnePoleLp {
            state_slot: 1,
            input: 13,
            cutoff_hz: 18,
        }, // 19
        Const(-0.988),  // 20
        Mul(19, 20),    // 21: vn
        EnvAdsr {
            state_slot: 2,
            attack_s: 0.095,
            decay_s: 0.24,
            sustain: 0.88,
            release_s: 0.32,
            one_shot: false,
        }, // 22: bow_env
        NoteVelocity,   // 23: vel
        Const(0.15),    // 24
        Const(0.24),    // 25
        Mul(23, 25),    // 26
        Add(24, 26),    // 27
        Mul(27, 22),    // 28: v_bow
        Const(0.50),    // 29
        Const(0.50),    // 30
        Mul(23, 30),    // 31
        Add(29, 31),    // 32: force base
        Const(0.35),    // 33
        Const(0.65),    // 34
        Mul(22, 34),    // 35
        Add(33, 35),    // 36
        Mul(32, 36),    // 37: force
        Const(1.0),     // 38: z_eff
        BowJunction {
            state_slot: 6,
            v_h: 17,
            v_bow: 28,
            force: 37,
            v_hr: 21,
            z_eff: 38,
            mu_s: 0.94,
            mu_d: 0.32,
            v0: 0.04,
            noise: 0.024,
        }, // 39: f_bow
        Const(0.5),     // 40
        Mul(39, 40),    // 41: f_bow * 0.5
        Add(21, 41),    // 42: bridge_in
        Add(17, 41),    // 43: nut_in
        Const(0.0),     // 44: zero
        DelayWrite {
            delay_slot: 0,
            input: 42,
            feedback: 44,
            damping: 44,
        }, // 45
        DelayWrite {
            delay_slot: 1,
            input: 43,
            feedback: 44,
            damping: 44,
        }, // 46
        Const(52.0),    // 47: hp cutoff
        OnePoleHp {
            state_slot: 7,
            input: 12,
            cutoff_hz: 47,
        }, // 48: dc
        Tanh(48),       // 49
        Mul(49, 22),    // 50
        Mul(50, 23),    // 51
        Const(0.52),    // 52
        Mul(51, 52),    // 53: out
    ];
    let p = PatchProgram {
        state_f32_slots: 12,
        delay_line_slots: 2,
        oversample: 2,
        feedback_edges: vec![(45, 12), (46, 13)],
        ..program(ops, 53, 53)
    };
    for mode in [VoiceMode::Poly, VoiceMode::MonoLegato] {
        let mut d = instance("bus.stereo");
        d.spec.type_id = "patch.cello".into();
        d.spec.category = DeviceCategory::Instrument;
        d.spec.params.clear();
        d.voice_mode = mode.clone();
        d.patch = Some(p.clone());
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        let y = render(&mut *k, 0, &silence(24_000), &[note(0, 48, 0)]);
        assert!(y[0].iter().all(|x| x.is_finite()));
        let steady = &y[0][8_000..24_000];
        let peak = steady.iter().map(|v| v.abs()).fold(0f32, f32::max);
        let dc = steady.iter().copied().sum::<f32>() / steady.len() as f32;
        let peak_db = dbfs(peak);
        assert!(
            peak_db > -30.0 && peak_db < -6.0,
            "mode={mode:?} peak_db={peak_db:.2} dc={dc:.4}"
        );
        assert!(dc.abs() < 0.05, "mode={mode:?} dc={dc:.4}");
    }
}

#[test]
fn plate_body_ir_convolved_with_minus_10_dbfs_stays_near_unity() {
    let cello = ProceduralIrSpec::PlateBody {
        low_modes: vec![
            [98.0, 0.085, 0.36, 0.0],
            [142.0, -0.080, 0.25, 0.0],
            [195.0, 0.090, 0.20, 0.0],
        ],
        f_lo: 240.0,
        f_hi: 11000.0,
        density: 0.030,
        eta_curve: vec![
            [125.0, 0.048],
            [250.0, 0.044],
            [500.0, 0.036],
            [1000.0, 0.028],
            [2000.0, 0.022],
            [4000.0, 0.020],
            [8000.0, 0.022],
        ],
        direct_ratio: vec![
            [100.0, 0.08],
            [300.0, 0.20],
            [700.0, 0.45],
            [1500.0, 1.0],
            [3000.0, 1.8],
            [6000.0, 3.0],
        ],
        taps: 12288,
        seed: 1,
    };
    let (ir_l, ir_r) = generate_procedural_ir(&cello, f64::from(RATE));
    assert_eq!(ir_l.len(), 12288);
    assert_ne!(ir_l, ir_r, "plate body IR should preserve stereo character");
    let total_energy: f32 = ir_l.iter().map(|v| v * v).sum();
    let tail_energy: f32 = ir_l[1024..4096].iter().map(|v| v * v).sum();
    assert!(
        tail_energy > total_energy * 0.01,
        "wooden soundboard decay tail must persist (tail={tail_energy}, total={total_energy})"
    );

    let mut d = instance("fx.convolution");
    d.extra = Some(Box::new(DeviceExtraSpec {
        procedural_ir: Some(cello),
        ..DeviceExtraSpec::default()
    }));
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    // -10 dBFS peak (~0.3162) sawtooth at 130.81 Hz (C3 cello note).
    let amp = 10f32.powf(-10.0 / 20.0);
    let n = 48_000;
    let saw: Vec<f32> = (0..n)
        .map(|i| {
            let phase = (i as f32 * 130.81 / RATE as f32).fract();
            amp * (2.0 * phase - 1.0)
        })
        .collect();
    let y = render(&mut *k, 0, &[saw.clone(), saw], &[]);
    assert!(y[0].iter().chain(&y[1]).all(|x| x.is_finite()));
    let steady = &y[0][16_000..];
    let peak = steady.iter().map(|v| v.abs()).fold(0f32, f32::max);
    let rms = (steady.iter().map(|&v| v * v).sum::<f32>() / steady.len() as f32).sqrt();
    let peak_db = dbfs(peak);
    let rms_db = dbfs(rms);
    assert!(
        peak_db > -20.0 && peak_db < -4.0,
        "cello plate_body_ir saw peak_db={peak_db:.2} rms_db={rms_db:.2}"
    );
    assert!(
        rms_db > -22.0 && rms_db < -6.0,
        "cello plate_body_ir saw rms_db={rms_db:.2}"
    );
}

#[test]
fn modal_bank_sympathy_ir_convolved_with_minus_10_dbfs_stays_near_unity() {
    // Build a 24-mode cello open-string sympathetic resonance bank (C2, G2, D3, A3 x 6 partials).
    let open_midis = [36.0_f32, 43.0, 50.0, 57.0];
    let mut modes = Vec::new();
    for m in open_midis {
        let f0 = 440.0 * 2.0_f32.powf((m - 69.0) / 12.0);
        let pitch_t60 = 4.2 * (220.0 / f0.max(32.0)).powf(0.35);
        for k in 1..=6 {
            let kf = k as f32;
            let fk = f0 * kf * (1.0 + 0.00014 * kf * kf).sqrt();
            let t60 = (pitch_t60 / kf.powf(0.72)).max(0.25);
            let amp = 1.0 / kf.powf(1.25);
            modes.push([fk, amp, t60, 0.0]);
        }
    }
    let sympathy = ProceduralIrSpec::ModalBank {
        modes,
        taps: 32_768,
        direct: 0.0,
    };
    let (ir_l, ir_r) = generate_procedural_ir(&sympathy, f64::from(RATE));
    assert_eq!(ir_l.len(), 32_768);
    assert!(ir_l.iter().chain(&ir_r).all(|v| v.is_finite()));

    let mut d = instance("fx.convolution");
    d.extra = Some(Box::new(DeviceExtraSpec {
        procedural_ir: Some(sympathy),
        ..DeviceExtraSpec::default()
    }));
    let mut k = instantiate_kernel(&d, RATE).unwrap();
    // -10 dBFS peak sawtooth at C2 (65.41 Hz), exciting all 6 C-string sympathetic partials.
    let amp = 10f32.powf(-10.0 / 20.0);
    let n = 48_000;
    let saw: Vec<f32> = (0..n)
        .map(|i| {
            let phase = (i as f32 * 65.40639 / RATE as f32).fract();
            amp * (2.0 * phase - 1.0)
        })
        .collect();
    let y = render(&mut *k, 0, &[saw.clone(), saw], &[]);
    assert!(y[0].iter().chain(&y[1]).all(|x| x.is_finite()));
    let steady = &y[0][24_000..];
    let peak = steady.iter().map(|v| v.abs()).fold(0f32, f32::max);
    let rms = (steady.iter().map(|&v| v * v).sum::<f32>() / steady.len() as f32).sqrt();
    let peak_db = dbfs(peak);
    let rms_db = dbfs(rms);
    assert!(
        peak_db > -24.0 && peak_db < -2.0,
        "modal_bank cello sympathy saw peak_db={peak_db:.2} rms_db={rms_db:.2}"
    );
    assert!(
        rms_db > -28.0 && rms_db < -6.0,
        "modal_bank cello sympathy saw rms_db={rms_db:.2}"
    );

    // Edge cases: empty mode list and zero-amplitude modes must not divide by zero or NaN.
    for spec in [
        ProceduralIrSpec::ModalBank {
            modes: vec![],
            taps: 256,
            direct: 0.0,
        },
        ProceduralIrSpec::ModalBank {
            modes: vec![[440.0, 0.0, 1.0, 0.0], [880.0, 0.0, 0.5, 0.5]],
            taps: 256,
            direct: 0.5,
        },
    ] {
        let (l, r) = generate_procedural_ir(&spec, f64::from(RATE));
        assert!(l.iter().chain(&r).all(|v| v.is_finite()));
        if let ProceduralIrSpec::ModalBank { direct, .. } = spec {
            close(l[0], direct, 1e-6);
            close(r[0], direct, 1e-6);
            assert!(l[1..].iter().all(|&v| v == 0.0));
        }
    }
}

#[test]
fn noise_white_nodes_are_decorrelated_and_deterministic() {
    use PatchOp::*;
    let p = PatchProgram {
        state_f32_slots: 2,
        ..program(
            vec![NoiseWhite { state_slot: 0 }, NoiseWhite { state_slot: 1 }],
            0,
            1,
        )
    };
    let mut a = PatchJitKernel::new(ID, RATE, p.clone()).unwrap();
    let mut b = PatchJitKernel::new(ID, RATE, p.clone()).unwrap();
    let ya = render(&mut a, 0, &silence(16_384), &[note(0, 60, 0)]);
    let yb = render(&mut b, 0, &silence(16_384), &[note(0, 60, 0)]);

    // Bit-identical across two deterministic runs.
    assert_eq!(
        ya[0].iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
        yb[0].iter().map(|v| v.to_bits()).collect::<Vec<_>>()
    );
    assert_eq!(
        ya[1].iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
        yb[1].iter().map(|v| v.to_bits()).collect::<Vec<_>>()
    );

    // Uncorrelated stereo noise between the two noise.white() nodes in one voice.
    let lr_corr = pearson_corr(&ya[0], &ya[1]);
    assert!(
        lr_corr.abs() < 0.15,
        "expected |LR_corr| < 0.15, got {lr_corr:.4}"
    );

    // Snapshot save/restore mid-stream remains bit-identical.
    let mut snap = vec![0u8; a.snapshot_byte_len()];
    a.write_snapshot(RATE, &mut snap).unwrap();
    let mut restored = PatchJitKernel::new(ID, RATE, p.clone()).unwrap();
    restored.read_snapshot(RATE, &snap).unwrap();
    let cont_a = continuation(&mut a, 16_384, &silence(1024), &[]);
    let cont_r = continuation(&mut restored, 16_384, &silence(1024), &[]);
    assert_eq!(cont_a, cont_r);

    // Also verify two distinct polyphonic voice slots produce uncorrelated noise.
    let p_mono = PatchProgram {
        state_f32_slots: 1,
        ..program(vec![NoiseWhite { state_slot: 0 }], 0, 0)
    };
    let mut v0 = PatchJitKernel::new(ID, RATE, p_mono.clone()).unwrap();
    let mut v1 = PatchJitKernel::new(ID, RATE, p_mono).unwrap();
    let y0 = render(&mut v0, 0, &silence(16_384), &[note(0, 60, 0)]);
    let y1 = render(&mut v1, 0, &silence(16_384), &[note(0, 60, 1)]);
    let voice_corr = pearson_corr(&y0[0], &y1[0]);
    assert!(
        voice_corr.abs() < 0.15,
        "expected |voice_corr| < 0.15, got {voice_corr:.4}"
    );
}
