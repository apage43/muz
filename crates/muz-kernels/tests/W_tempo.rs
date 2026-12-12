#![allow(non_snake_case)]
use muz_kernels::{PatchJitKernel, VoicePatchKernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::*;

fn song(ramp: bool) -> FormSpine {
    let beat = CANONICAL_PPQ;
    FormSpine {
        sections: vec![SectionSpine {
            id: "a#1".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(beat * 8),
            },
            meter: Meter { beats: 4, unit: 4 },
            harmony: vec![],
            meter_changes: vec![],
            tempo: TempoCurve::PiecewisePoints(vec![
                (ScoreTick(0), 120., false),
                (ScoreTick(2 * beat), 120., ramp),
                (ScoreTick(4 * beat), 60., false),
            ]),
        }],
        ..Default::default()
    }
}

fn signal(
    k: &mut dyn AudioKernel,
    map: &TempoMap,
    rate: u32,
    start: usize,
    input: &[f32],
    blocks: &[usize],
) -> Vec<f32> {
    let mut left = vec![0.; input.len()];
    let mut right = left.clone();
    let mut cursor = 0;
    let tick = |frame: usize| map.seconds_to_tick(Seconds(frame as f64 / rate as f64));
    for &n in blocks.iter().cycle() {
        if cursor == input.len() {
            break;
        }
        let end = (cursor + n).min(input.len());
        let frames = end - cursor;
        let src = &input[cursor..end];
        let _ = k.process(
            TransportSlice {
                start_frame: (start + cursor) as u64,
                start_tick: tick(start + cursor),
                end_tick: tick(start + end),
                frames: frames as u32,
            },
            &[],
            &mut AudioBlock {
                inputs: &[src, src],
                outputs: &mut [&mut left[cursor..end], &mut right[cursor..end]],
                sidechain: &[],
                frames,
            },
        );
        cursor = end;
    }
    left
}

#[test]
fn synced_phase_is_absolute_across_ramp_step_seek_loop_and_tail() {
    let analysis = muz_sema::QueryDb::check_source_once(
        "tempo.mz",
        r#"
patch wobble() : Fx {
  let l = lfo.sync(1.75beats, wave = "sine", phase = 0.23)
  out stereo(l, l)
}
"#,
    );
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let p = &analysis.patches["wobble"].program;
    for rate in [44100, 48000] {
        for ramp in [false, true] {
            let spine = song(ramp);
            let map = TempoMap::new(&spine);
            let mut jit = PatchJitKernel::new(NodeId(1), rate, p.clone()).unwrap();
            let mut reference = VoicePatchKernel::new(NodeId(1), rate, p.clone()).unwrap();
            jit.set_tempo_map(&map);
            reference.set_tempo_map(&map);
            for sec in [1.25, 2.0, 6.75, 1.25] {
                let start = (sec * rate as f64) as usize - 123;
                let input = vec![0.; 1501];
                let a = signal(&mut jit, &map, rate, start, &input, &[7, 191, 53, 256]);
                let b = signal(&mut jit, &map, rate, start, &input, &[128]);
                let c = signal(&mut reference, &map, rate, start, &input, &[255, 1]);
                assert!(a == b, "phase moved with block size");
                for (i, (x, y)) in a.into_iter().zip(c).enumerate() {
                    let t = (start + i) as f64 / rate as f64;
                    let (beats, _) = map.position(Seconds(t));
                    assert!(
                        (spine
                            .ticks_to_seconds(ScoreTick(
                                (beats * CANONICAL_PPQ as f64).round() as i64
                            ))
                            .0
                            - t)
                            .abs()
                            < 1e-6
                    );
                    let expected = ((beats / 1.75 + 0.23) * std::f64::consts::TAU).sin() as f32;
                    assert!(
                        (x - expected).abs() < 1e-5 && (x - y).abs() < 1e-5,
                        "at {t} got {x} and {y}, expected {expected}"
                    );
                }
            }
        }
    }
}

fn effect(
    id: &str,
    rate: u32,
    map: &TempoMap,
    beats: bool,
    params: &[(u16, f32)],
) -> Box<dyn AudioKernel> {
    let mut spec = muz_kernels::builtin_device_specs()
        .into_iter()
        .find(|s| s.type_id == id)
        .unwrap();
    if beats {
        let slot = spec
            .params
            .iter_mut()
            .find(|p| p.domain.time == TimePolicy::Tempo)
            .unwrap();
        slot.domain.storage = ParamUnit::Beats;
        slot.domain.display = ParamUnit::Beats;
    }
    let instance = DeviceInstanceSpec {
        node_id: NodeId(4),
        path: id.into(),
        spec,
        param_values: params.iter().map(|&(i, v)| (ParamIdx(i), v)).collect(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    muz_kernels::instantiate_on_timeline(&instance, rate, Some(map))
        .unwrap()
        .kernel
}
fn delay(rate: u32, map: &TempoMap, beats: bool) -> Box<dyn AudioKernel> {
    effect(
        "fx.delay",
        rate,
        map,
        beats,
        &[(0, if beats { 1. } else { 0.5 }), (1, 0.), (2, 1.)],
    )
}
const BLOCKS: &[usize] = &[191, 3, 256, 45, 11];

#[test]
fn delay_uses_preceding_beats_and_fixed_seconds_null_across_clocks() {
    for rate in [44100, 48000] {
        let mut fixed = None;
        for ramp in [false, true] {
            let spine = song(ramp);
            let map = TempoMap::new(&spine);
            let frame = |beat: f64| {
                (spine
                    .ticks_to_seconds(ScoreTick((beat * CANONICAL_PPQ as f64).round() as i64))
                    .0
                    * rate as f64)
                    .round() as usize
            };
            let mut x = vec![0.; rate as usize * 8];
            let mut expected = Vec::new();
            for b in [0.25, 2.25, 3.5, 5.5, 7.75] {
                x[frame(b)] = 1.;
                expected.push(frame(b + 1.));
            }
            let y = signal(delay(rate, &map, true).as_mut(), &map, rate, 0, &x, BLOCKS);
            let again = signal(delay(rate, &map, true).as_mut(), &map, rate, 0, &x, &[256]);
            assert!(y == again);
            for (i, &at) in expected.iter().enumerate() {
                let peak = (at - 3..=at + 3)
                    .max_by(|&a, &b| y[a].total_cmp(&y[b]))
                    .unwrap();
                assert!(
                    peak.abs_diff(at) <= 1 && y[peak] > 0.4,
                    "{i} at {at} peaked at {peak} with {}",
                    y[peak]
                );
            }
            let mut pulse = vec![0.; rate as usize * 6];
            for b in [0, 3] {
                pulse[b * rate as usize] = 1.;
            }
            let direct = signal(
                delay(rate, &map, false).as_mut(),
                &map,
                rate,
                0,
                &pulse,
                BLOCKS,
            );
            assert_eq!(direct[rate as usize / 2], 1.);
            assert_eq!(direct[rate as usize * 7 / 2], 1.);
            if let Some(reference) = fixed.take() {
                assert!(direct == reference);
            }
            fixed = Some(direct);
        }
    }
}

fn control(kernel: &mut dyn AudioKernel, map: &TempoMap, rate: u32, at: usize, kind: GestureKind) {
    let tick = |i| map.seconds_to_tick(Seconds(i as f64 / rate as f64));
    let _ = kernel.process(
        TransportSlice {
            start_frame: at as u64,
            frames: 1,
            start_tick: tick(at),
            end_tick: tick(at + 1),
        },
        &[GestureEvent {
            sample_offset: 0,
            kind,
        }],
        &mut AudioBlock {
            inputs: &[&[0.], &[0.]],
            outputs: &mut [&mut [0.], &mut [0.]],
            sidechain: &[],
            frames: 1,
        },
    );
}

#[test]
fn a_checkpoint_carries_the_beat_ramp_through_a_tempo_step() {
    let rate = 16000;
    let map = TempoMap::new(&song(false));
    let mut k = delay(rate, &map, true);
    let input: Vec<_> = (0..64000).map(|i| (i as f32 * 0.057).sin()).collect();
    signal(&mut *k, &map, rate, 0, &input[..30000], BLOCKS);
    control(
        &mut *k,
        &map,
        rate,
        30000,
        GestureKind::ParamLinearRamp {
            param: ParamIdx(0),
            target: 0.5,
            duration_frames: 8000,
        },
    );
    signal(&mut *k, &map, rate, 30001, &input[30001..31000], BLOCKS);
    let mut state = vec![0; k.snapshot_byte_len()];
    k.write_snapshot(rate, &mut state).unwrap();
    let y = signal(&mut *k, &map, rate, 31000, &input[31000..], BLOCKS);
    let mut restored = delay(rate, &map, true);
    restored.read_snapshot(rate, &state).unwrap();
    let z = signal(&mut *restored, &map, rate, 31000, &input[31000..], &[128]);
    assert!(y == z);
    assert!(
        delay(rate, &map, false)
            .read_snapshot(rate, &state)
            .is_err()
    );
    assert_eq!(y[21000], input[44000]);
}

#[test]
fn stutter_holds_the_pre_trigger_window_until_recapture() {
    let map = TempoMap::new(&song(false));
    let rate = 8000;
    let input: Vec<_> = (0..40000).map(|n| ((n as f32) * 0.013).sin()).collect();
    let mut synced = effect("fx.stutter", rate, &map, true, &[(1, 1.), (6, 1.)]);
    let mut seconds = effect("fx.stutter", rate, &map, false, &[(1, 0.5), (6, 1.)]);
    let active = |value| GestureKind::ParamSet {
        param: ParamIdx(0),
        value,
    };
    for k in [&mut synced, &mut seconds] {
        signal(&mut **k, &map, rate, 0, &input[..12000], BLOCKS);
        control(&mut **k, &map, rate, 12000, active(1.));
    }
    let a = signal(
        &mut *synced,
        &map,
        rate,
        12001,
        &input[12001..26000],
        BLOCKS,
    );
    let b = signal(
        &mut *seconds,
        &map,
        rate,
        12001,
        &input[12001..26000],
        &[256],
    );
    assert!(a == b);
    for k in [&mut synced, &mut seconds] {
        control(&mut **k, &map, rate, 26000, active(0.));
        signal(&mut **k, &map, rate, 26001, &input[26001..36000], BLOCKS);
    }
    control(
        &mut *seconds,
        &map,
        rate,
        36000,
        GestureKind::ParamSet {
            param: ParamIdx(1),
            value: 1.,
        },
    );
    control(&mut *synced, &map, rate, 36000, active(0.));
    for k in [&mut synced, &mut seconds] {
        control(&mut **k, &map, rate, 36001, active(1.));
    }
    let a = signal(&mut *synced, &map, rate, 36002, &input[36002..], BLOCKS);
    let b = signal(&mut *seconds, &map, rate, 36002, &input[36002..], &[256]);
    assert!(a == b);
}

// Compare against two fixed delay taps. Fade over the ramp, or over 20 ms
// at a step. Compare isolated attacks to avoid mistaking a different echo
// for a hit on the intended beat.
#[test]
fn crossfading_fixed_heads_misses_the_attack_inside_a_transition() {
    let rate = 48000;
    for ramp in [false, true] {
        let spine = song(ramp);
        let map = TempoMap::new(&spine);
        let seconds = |beats: f64| {
            spine
                .ticks_to_seconds(ScoreTick((beats * CANONICAL_PPQ as f64).round() as i64))
                .0
        };
        let trigger = if ramp { 2.25 } else { 3.5 };
        let frame = |b| (seconds(b) * f64::from(rate)).round() as usize;
        let mut input = vec![0.; 4 * rate as usize];
        input[frame(trigger)] = 1.;
        let moving = signal(
            delay(rate, &map, true).as_mut(),
            &map,
            rate,
            0,
            &input,
            BLOCKS,
        );
        let first = seconds(if ramp { 2. } else { 4. });
        let duration = if ramp { seconds(4.) - first } else { 0.020 };
        let at = frame(trigger + 1.);
        let fixed = |d| effect("fx.delay", rate, &map, false, &[(0, d), (1, 0.), (2, 1.)]);
        let a = signal(fixed(0.5).as_mut(), &map, rate, 0, &input, BLOCKS);
        let b = signal(fixed(1.).as_mut(), &map, rate, 0, &input, BLOCKS);
        let blended: Vec<_> = a
            .iter()
            .zip(b)
            .enumerate()
            .map(|(i, (a, b))| {
                let mix = ((i as f64 / f64::from(rate) - first) / duration).clamp(0., 1.) as f32;
                a + (b - a) * mix
            })
            .collect();
        let peak = |values: &[f32]| {
            values
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .unwrap()
                .0
        };
        let offset = |samples: &[f32]| peak(samples) as i64 - at as i64;
        eprintln!(
            "ramp={ramp} moving={} frames crossfade={} frames",
            offset(&moving),
            offset(&blended)
        );
        assert!(offset(&moving).abs() <= 1);
        assert!(offset(&blended).abs() > 480);
        assert!(blended[at - 1..=at + 1].iter().all(|&v| v == 0.));
    }
}
