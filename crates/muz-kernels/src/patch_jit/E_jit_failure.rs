//! A program the code generator refuses is an error for the caller, never a
//! kernel that quietly interprets.

use super::*;
use crate::patch_interp::Assets;
use crate::{PatchJitKernel, VoicePatchKernel};
use muz_types::NodeId;

fn program() -> PatchProgram {
    PatchProgram {
        ops: vec![PatchOp::Const(0.25), PatchOp::Tanh(0)],
        out_left: 1,
        out_right: 1,
        ..PatchProgram::default()
    }
}

#[test]
fn a_refused_program_is_an_error_naming_the_stage() {
    for stage in [
        JitStage::Settings,
        JitStage::Declare,
        JitStage::Define,
        JitStage::Finalize,
    ] {
        FAIL_AT.set(Some(stage));
        let result = PatchJitKernel::new(NodeId(1), 48_000, program());
        FAIL_AT.set(None);
        assert_eq!(result.err(), Some(PatchError::Jit { stage, op: None }));
    }
    // Nothing else is wrong with the program, and a caller that wants it
    // interpreted asks for that by name.
    let compiled = PatchJitKernel::new(NodeId(1), 48_000, program())
        .ok()
        .unwrap();
    assert_eq!(
        compiled.jit_report(),
        JitReport {
            native_ops: 2,
            interpreted_ops: 0
        }
    );
    assert!(VoicePatchKernel::new(NodeId(1), 48_000, program()).is_ok());
}

#[test]
fn an_invalid_program_never_reaches_the_code_generator() {
    let mut p = program();
    p.out_left = 2;
    assert_eq!(
        PatchJitKernel::new(NodeId(1), 48_000, p).err(),
        Some(PatchError::InvalidProgram { op: None })
    );
    // Node indices that do not fit the plan's arena are refused as well.
    let p = PatchProgram {
        state_f32_slots: 1,
        ops: vec![
            PatchOp::Const(1.),
            PatchOp::Hold {
                state_slot: 0,
                input: 0,
                rate_hz: 0,
            },
        ],
        out_left: 1,
        out_right: 1,
        ..PatchProgram::default()
    };
    assert_eq!(
        Native::compile(&p, &[0, 0], 0, &[], &Assets::new(&p).unwrap()).err(),
        Some(PatchError::InvalidProgram { op: Some(1) })
    );
    assert_eq!(
        Native::compile(&p, &[0], 1, &[], &Assets::new(&p).unwrap()).err(),
        Some(PatchError::InvalidProgram { op: None })
    );
    assert!(Native::compile(&p, &[0, 0], 1, &[], &Assets::new(&p).unwrap()).is_ok());
}
