//! The `AudioKernel` tail contract for every built-in kernel: once `process`
//! reports `Tail::Silent`, further blocks of silent input without events
//! stay silent and leave the kernel as it was, so a host that skips them
//! hears exactly what a host that processes them hears.
#![allow(non_snake_case)]

use muz_kernels::{KernelError, builtin_device_specs, instantiate_kernel};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, Tail};
use muz_types::*;

const RATE: u32 = 48_000;
const BLOCK: usize = 256;

fn instance(spec: &DeviceSpec) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "t.dev".into(),
        spec: spec.clone(),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

fn note(offset: u32, pitch: f64, on: bool) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: if on {
            GestureKind::NoteOn {
                voice_slot: pitch as u16,
                voicing_id: DefId(1),
                tone_id: DefId(pitch as u64),
                pitch_midi: pitch,
                velocity: 0.8,
            }
        } else {
            GestureKind::NoteOff {
                voice_slot: pitch as u16,
                tone_id: DefId(pitch as u64),
                release_velocity: 0.,
            }
        },
    }
}

/// One block at timeline block `b`: `loud` feeds a sine, otherwise silence.
fn block(
    kernel: &mut dyn AudioKernel,
    b: u64,
    loud: bool,
    events: &[GestureEvent],
) -> (ProcessStatus, [Vec<f32>; 2]) {
    let input: Vec<f32> = (0..BLOCK)
        .map(|i| {
            if loud {
                ((b as usize * BLOCK + i) as f32 * 0.03).sin() * 0.4
            } else {
                0.
            }
        })
        .collect();
    let (mut left, mut right) = (vec![9.; BLOCK], vec![9.; BLOCK]);
    let status = kernel.process(
        TransportSlice {
            start_tick: ScoreTick(b as i64 * BLOCK as i64 * 20_000),
            end_tick: ScoreTick((b + 1) as i64 * BLOCK as i64 * 20_000),
            start_frame: b * BLOCK as u64,
            frames: BLOCK as u32,
        },
        events,
        &mut AudioBlock {
            inputs: &[&input, &input],
            sidechain: &[],
            outputs: &mut [&mut left, &mut right],
            frames: BLOCK,
        },
    );
    (status, [left, right])
}

fn build(spec: &DeviceSpec) -> Option<Box<dyn AudioKernel>> {
    match instantiate_kernel(&instance(spec), RATE) {
        Ok(mut kernel) => {
            kernel.reset(RATE);
            Some(kernel)
        }
        Err(KernelError::MissingAsset { .. }) => None,
        Err(error) => panic!("{}: {error:?}", spec.type_id),
    }
}

#[test]
fn X_kernels_skipping_silent_blocks_changes_nothing() {
    let mut failures = Vec::new();
    let mut silent_kernels = Vec::new();
    for spec in builtin_device_specs() {
        let (Some(mut processed), Some(mut skipped)) = (build(&spec), build(&spec)) else {
            continue;
        };
        let name = spec.type_id.as_str();
        // Sound, then let it die away in lockstep until the kernel says so.
        let mut b = 0;
        let mut silent_at = None;
        while b < 1_500 {
            let loud = b < 8;
            let events: Vec<_> = match b {
                0 => vec![note(5, 60., true), note(9, 64., true)],
                4 => vec![note(30, 60., false), note(31, 64., false)],
                _ => vec![],
            };
            let (status, _) = block(processed.as_mut(), b, loud, &events);
            let (twin, _) = block(skipped.as_mut(), b, loud, &events);
            assert_eq!(status, twin, "{name}: twins disagree at block {b}");
            b += 1;
            if !loud && b > 8 && status.tail == Tail::Silent {
                silent_at = Some(b);
                break;
            }
        }
        let Some(from) = silent_at else {
            continue;
        };
        silent_kernels.push(name.to_owned());
        // One host processes the silent stretch, the other skips it.
        for b in from..from + 40 {
            let (status, output) = block(processed.as_mut(), b, false, &[]);
            if status.tail != Tail::Silent || output.iter().flatten().any(|&x| x != 0.) {
                failures.push(format!("{name}: block {b} after Silent was not silent"));
                break;
            }
        }
        // Both hear the same material afterwards.
        for b in from + 40..from + 56 {
            let events: Vec<_> = match b - from - 40 {
                0 => vec![note(17, 67., true)],
                8 => vec![note(3, 67., false)],
                _ => vec![],
            };
            let loud = b < from + 44;
            let (_, a) = block(processed.as_mut(), b, loud, &events);
            let (_, z) = block(skipped.as_mut(), b, loud, &events);
            if a != z {
                failures.push(format!("{name}: skipping silent blocks changed block {b}"));
                break;
            }
        }
    }
    // Filters, the reverb and the stage report their silence.
    for expected in ["fx.lp", "fx.reverb", "fx.eq", "fx.stage"] {
        assert!(
            silent_kernels.iter().any(|k| k == expected),
            "{expected} never reported silence; silent kernels: {silent_kernels:?}"
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
