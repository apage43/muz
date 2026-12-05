//! Every built-in kernel's `process` runs without touching the heap: notes,
//! releases, parameter moves, controllers and expression all play from
//! storage the kernel set up when it was built or reset.
#![allow(non_snake_case)]

use muz_kernels::{KernelError, builtin_device_specs, instantiate_kernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static HEAP_OPS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

fn bump() {
    let _ = HEAP_OPS.try_with(|c| c.set(c.get() + 1));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        bump();
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocator calls the current thread makes while running `f`.
fn heap_ops_during(f: impl FnOnce()) -> u64 {
    let before = HEAP_OPS.with(Cell::get);
    f();
    HEAP_OPS.with(Cell::get) - before
}

const RATE: u32 = 48_000;
const BLOCK: usize = 256;
const BLOCKS: usize = 48;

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

/// The events of block `b`: chords struck and released, a parameter step
/// and ramp, a controller, pitch bend and per-voice expression.
fn events(b: usize, out: &mut Vec<GestureEvent>) {
    out.clear();
    let at = |offset: u32, kind| GestureEvent {
        sample_offset: offset,
        kind,
    };
    let pitch = 48. + (b % 12) as f64;
    match b % 8 {
        0 => {
            for (slot, interval) in [0., 4., 7.].into_iter().enumerate() {
                out.push(at(
                    3,
                    GestureKind::NoteOn {
                        voice_slot: slot as u16,
                        voicing_id: DefId(1),
                        tone_id: DefId(b as u64 * 4 + slot as u64),
                        pitch_midi: pitch + interval,
                        velocity: 0.8,
                    },
                ));
            }
        }
        2 => {
            out.push(at(
                10,
                GestureKind::ParamSet {
                    param: ParamIdx(0),
                    value: 0.5,
                },
            ));
            out.push(at(
                40,
                GestureKind::VoiceExpression {
                    voice_slot: 0,
                    param: ParamIdx(0),
                    value: 0.7,
                },
            ));
            out.push(at(60, GestureKind::PitchBend { semitones: 0.5 }));
            out.push(at(90, GestureKind::ControlChange { cc: 1, value: 0.6 }));
        }
        4 => {
            out.push(at(
                0,
                GestureKind::ParamLinearRamp {
                    param: ParamIdx(0),
                    target: 0.25,
                    duration_frames: 600,
                },
            ));
            out.push(at(20, GestureKind::PitchBend { semitones: 0. }));
        }
        6 => {
            for slot in 0..3u16 {
                let tone = (b - 6) as u64 * 4 + u64::from(slot);
                out.push(at(
                    100,
                    GestureKind::NoteOff {
                        voice_slot: slot,
                        tone_id: DefId(tone),
                        release_velocity: 0.,
                    },
                ));
            }
        }
        _ => {}
    }
}

/// Plays `BLOCKS` blocks of the event pattern into `kernel`; returns the
/// allocator calls made inside `process`.
fn play(kernel: &mut dyn AudioKernel, scratch: &mut Vec<GestureEvent>) -> u64 {
    let input: Vec<f32> = (0..BLOCK).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
    let (mut left, mut right) = (vec![0.; BLOCK], vec![0.; BLOCK]);
    let mut ops = 0;
    for b in 0..BLOCKS {
        events(b, scratch);
        let transport = TransportSlice {
            start_tick: ScoreTick((b * BLOCK) as i64 * 20_000),
            end_tick: ScoreTick(((b + 1) * BLOCK) as i64 * 20_000),
            start_frame: (b * BLOCK) as u64,
            frames: BLOCK as u32,
        };
        let mut outputs = [&mut left[..], &mut right[..]];
        let mut audio = AudioBlock {
            inputs: &[&input, &input],
            sidechain: &[&input, &input],
            outputs: &mut outputs,
            frames: BLOCK,
        };
        ops += heap_ops_during(|| {
            let _ = kernel.process(transport, scratch, &mut audio);
        });
    }
    ops
}

#[test]
fn X_kernels_every_builtin_kernel_processes_without_allocating() {
    // The counter sees this thread's allocations.
    assert!(heap_ops_during(|| drop(std::hint::black_box(vec![1u8; 64]))) > 0);
    let mut failures = Vec::new();
    let mut checked = 0;
    let mut scratch = Vec::with_capacity(16);
    for spec in builtin_device_specs() {
        let device = instance(&spec);
        let mut kernel = match instantiate_kernel(&device, RATE) {
            Ok(kernel) => kernel,
            // Devices that play an external asset cannot be built without one.
            Err(KernelError::MissingAsset { .. }) => continue,
            Err(error) => panic!("{}: {error:?}", spec.type_id),
        };
        kernel.reset(RATE);
        // From the first block after a reset: nothing is sized lazily.
        for pass in ["first", "second"] {
            let ops = play(kernel.as_mut(), &mut scratch);
            if ops != 0 {
                failures.push(format!(
                    "{} ({pass} pass): {ops} allocator calls",
                    spec.type_id
                ));
            }
            kernel.reset(RATE);
        }
        checked += 1;
    }
    assert!(checked > 20, "only {checked} kernels were built");
    assert!(failures.is_empty(), "{failures:#?}");
}
