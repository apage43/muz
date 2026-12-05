//! Kernels running the same program share one compilation; any difference in a
//! compile-time constant, a table or a zone gives a kernel its own code.

use super::*;
use crate::{PatchJitKernel, instantiate_kernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::*;

// An instrument whose envelope times are compile-time constants. A distinct
// name keeps other tests' programs out of these comparisons.
fn program(name: &str, release_s: f32) -> PatchProgram {
    PatchProgram {
        name: name.into(),
        state_f32_slots: 5,
        ops: vec![
            PatchOp::NoteFreq,
            PatchOp::OscSaw {
                state_slot: 0,
                freq: 0,
            },
            PatchOp::EnvAdsr {
                state_slot: 1,
                attack_s: 0.002,
                decay_s: 0.05,
                sustain: 0.6,
                release_s,
                one_shot: false,
            },
            PatchOp::Mul(1, 2),
        ],
        out_left: 3,
        out_right: 3,
        ..PatchProgram::default()
    }
}

fn kernel(p: PatchProgram) -> PatchJitKernel {
    PatchJitKernel::new(NodeId(1), 48_000, p).unwrap()
}

#[test]
fn W_patch_identical_instances_share_one_compile() {
    let a = kernel(program("cache_share", 0.3));
    let b = kernel(program("cache_share", 0.3));
    assert!(a.native().shares_code_with(b.native()));
    // A kernel at another sample rate runs the same code: the rate is read at
    // run time.
    let c = PatchJitKernel::new(NodeId(2), 96_000, program("cache_share", 0.3)).unwrap();
    assert!(a.native().shares_code_with(c.native()));
}

#[test]
fn W_patch_different_compile_time_constants_do_not_share() {
    let a = kernel(program("cache_constants", 0.3));
    let b = kernel(program("cache_constants", 0.31));
    assert!(!a.native().shares_code_with(b.native()));
    // The sign of a zero is a different constant too.
    let mut zero = program("cache_constants", 0.3);
    zero.ops.push(PatchOp::Const(0.));
    let mut negative = zero.clone();
    negative.ops[4] = PatchOp::Const(-0.);
    assert!(
        !kernel(zero)
            .native()
            .shares_code_with(kernel(negative).native())
    );
    // Tables and zones are part of the program.
    let mut table = program("cache_constants", 0.3);
    table.shape_tables = vec![vec![[-1., -1.], [1., 1.]]];
    let mut other = table.clone();
    other.shape_tables[0][1][1] = 0.9;
    assert!(
        !kernel(table)
            .native()
            .shares_code_with(kernel(other).native())
    );
}

#[test]
fn W_patch_shared_code_renders_like_its_own() {
    let render = |k: &mut PatchJitKernel| {
        let n = 512;
        let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
        let z = vec![0f32; n];
        k.process(
            TransportSlice {
                start_frame: 0,
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                frames: n as u32,
            },
            &[GestureEvent {
                sample_offset: 3,
                kind: GestureKind::NoteOn {
                    voice_slot: 0,
                    voicing_id: DefId(1),
                    tone_id: DefId(1),
                    pitch_midi: 57.,
                    velocity: 0.8,
                },
            }],
            &mut AudioBlock {
                inputs: &[&z, &z],
                sidechain: &[],
                outputs: &mut [&mut l, &mut r],
                frames: n,
                sample_rate: 48_000,
            },
        );
        l
    };
    let mut a = kernel(program("cache_render", 0.2));
    let first = render(&mut a);
    let mut b = kernel(program("cache_render", 0.2));
    assert!(a.native().shares_code_with(b.native()));
    assert_eq!(render(&mut b), first);
    assert!(first.iter().any(|&x| x != 0.));
    // The code outlives the kernel that compiled it.
    drop(a);
    let mut c = kernel(program("cache_render", 0.2));
    assert!(b.native().shares_code_with(c.native()));
    assert_eq!(render(&mut c), first);
}

#[test]
fn W_patch_code_is_freed_with_its_last_kernel() {
    let a = kernel(program("cache_lifetime", 0.4));
    let weak = Arc::downgrade(&a.native().code);
    drop(a);
    assert!(weak.upgrade().is_none());
    // A later instance compiles again.
    let b = kernel(program("cache_lifetime", 0.4));
    assert_eq!(b.jit_report().native_ops, 4);
}

#[test]
fn W_patch_patch_devices_share_compiles_through_instantiation() {
    let device = |path: &str| DeviceInstanceSpec {
        node_id: NodeId(9),
        path: path.into(),
        spec: DeviceSpec {
            type_id: "patch.cache_device".into(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![],
            supports_exact_checkpoint: true,
        },
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: Some(program("cache_device", 0.25)),
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    let key = cache::key(&program("cache_device", 0.25));
    let a = instantiate_kernel(&device("a.inst"), 48_000).unwrap();
    let live = CODE.lock().get(&key).and_then(std::sync::Weak::upgrade);
    let first = live.expect("the device's code is cached");
    let b = instantiate_kernel(&device("b.inst"), 48_000).unwrap();
    // Both devices hold the one compilation (plus `first` here).
    assert_eq!(Arc::strong_count(&first), 3);
    drop((a, b));
    assert_eq!(Arc::strong_count(&first), 1);
}
