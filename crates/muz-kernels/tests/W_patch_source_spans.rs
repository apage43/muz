#![allow(non_snake_case)]
//! An instruction the engine refuses maps back to the `.mz` expression the compiler
//! lowered it from, through the instruction index the kernel error carries.

use muz_kernels::{KernelError, MAX_DELAY_READ_S, PatchError, PatchJitKernel, instantiate_kernel};
use muz_sema::QueryDb;
use muz_types::*;

const SRC: &str = "patch echo(fb: Float = 0.4) : Fx {\n  \
                   node d = delay.read(120ms, max_s = 0.5s)\n  \
                   delay.write(d, audio.in_l, fb, 0.1)\n  \
                   out stereo(audio.in_l + d)\n}\n";

#[test]
fn W_patch_the_compiler_and_the_engine_share_the_delay_cap() {
    assert_eq!(f64::from(MAX_DELAY_READ_S), muz_sema::MAX_DELAY_READ_S);
}

#[test]
fn W_patch_a_refused_instruction_is_reported_at_its_source() {
    let a = QueryDb::check_source_once("probe.mz", SRC);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let cp = &a.patches["echo"];
    assert!(PatchJitKernel::new(NodeId(1), 48_000, cp.program.clone()).is_ok());

    // A program the compiler would never emit: a delay longer than the cap.
    let mut program = cp.program.clone();
    let read = program
        .ops
        .iter()
        .position(|op| matches!(op, PatchOp::DelayRead { .. }))
        .unwrap();
    if let PatchOp::DelayRead { max_s, .. } = &mut program.ops[read] {
        *max_s = 1.0e6;
    }
    let instance = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "t.echo".into(),
        spec: cp.device_spec.clone(),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: Some(program),
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    let Err(KernelError::InvalidPatch { error, .. }) = instantiate_kernel(&instance, 48_000) else {
        panic!("the program is refused");
    };
    assert_eq!(
        error,
        PatchError::InvalidProgram {
            op: Some(read as u16)
        }
    );
    let d = cp.engine_rejection(error.op(), &format!("{error:?}"));
    assert_eq!(d.code, "E0249");
    assert_eq!(
        &SRC[d.span.start as usize..d.span.end as usize],
        "delay.read(120ms, max_s = 0.5s)"
    );
}
