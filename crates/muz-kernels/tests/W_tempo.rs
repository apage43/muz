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
