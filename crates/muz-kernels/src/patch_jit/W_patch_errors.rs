//! Program and code-generation errors name the instruction at fault, so the
//! compiler can point at the expression it was lowered from.

use super::*;
use crate::{MAX_DELAY_READ_S, PatchJitKernel, VoicePatchKernel};
use muz_types::NodeId;

fn program() -> PatchProgram {
    PatchProgram {
        ops: vec![
            PatchOp::Const(0.25),
            PatchOp::Tanh(0),
            PatchOp::Mul(0, 1),
            PatchOp::Sqrt(2),
        ],
        out_left: 3,
        out_right: 3,
        ..PatchProgram::default()
    }
}

#[test]
fn W_patch_refused_code_names_its_instruction() {
    for op in 0..4 {
        BREAK_OP.set(Some(op));
        let result = PatchJitKernel::new(NodeId(1), 48_000, program());
        BREAK_OP.set(None);
        assert_eq!(
            result.err(),
            Some(PatchError::Jit {
                stage: JitStage::Define,
                op: Some(op as u16),
            }),
            "instruction {op}"
        );
    }
    assert!(PatchJitKernel::new(NodeId(1), 48_000, program()).is_ok());
}

#[test]
fn W_patch_refused_delay_write_names_the_write() {
    // A delay write's code is emitted after every instruction; its location is
    // still its own instruction.
    let p = PatchProgram {
        delay_line_slots: 1,
        ops: vec![
            PatchOp::AudioInL,
            PatchOp::Const(0.001),
            PatchOp::DelayRead {
                delay_slot: 0,
                delay_s: 1,
                max_s: 0.01,
                interp: 0,
            },
            PatchOp::Const(0.5),
            PatchOp::DelayWrite {
                delay_slot: 0,
                input: 0,
                feedback: 3,
                damping: 3,
            },
            PatchOp::Add(0, 2),
        ],
        out_left: 5,
        out_right: 5,
        is_fx: true,
        feedback_edges: vec![(4, 2)],
        ..PatchProgram::default()
    };
    assert!(PatchJitKernel::new(NodeId(1), 48_000, p.clone()).is_ok());
    for op in [4, 5] {
        BREAK_OP.set(Some(op));
        let result = PatchJitKernel::new(NodeId(1), 48_000, p.clone());
        BREAK_OP.set(None);
        assert_eq!(result.err().and_then(|e| e.op()), Some(op as u16));
    }
}

#[test]
fn W_patch_invalid_programs_name_their_instruction() {
    let mut p = program();
    // Instruction 2 reads instruction 3, which runs after it.
    p.ops[2] = PatchOp::Mul(0, 3);
    let expected = Some(PatchError::InvalidProgram { op: Some(2) });
    assert_eq!(
        VoicePatchKernel::new(NodeId(1), 48_000, p.clone()).err(),
        expected
    );
    assert_eq!(PatchJitKernel::new(NodeId(1), 48_000, p).err(), expected);
    // A fault that is not in one instruction names none.
    let mut p = program();
    p.out_right = 9;
    assert_eq!(
        PatchJitKernel::new(NodeId(1), 48_000, p).err(),
        Some(PatchError::InvalidProgram { op: None })
    );
}

fn delay(max_s: f32) -> PatchProgram {
    PatchProgram {
        delay_line_slots: 1,
        ops: vec![
            PatchOp::AudioInL,
            PatchOp::Const(0.01),
            PatchOp::DelayRead {
                delay_slot: 0,
                delay_s: 1,
                max_s,
                interp: 1,
            },
        ],
        out_left: 2,
        out_right: 2,
        is_fx: true,
        ..PatchProgram::default()
    }
}

#[test]
fn W_patch_delay_lines_longer_than_the_cap_are_refused_before_allocation() {
    assert!(PatchJitKernel::new(NodeId(1), 48_000, delay(MAX_DELAY_READ_S)).is_ok());
    for max_s in [
        MAX_DELAY_READ_S * 1.001,
        3600.,
        f32::MAX,
        f32::INFINITY,
        f32::NAN,
        -1.,
    ] {
        let expected = Some(PatchError::InvalidProgram { op: Some(2) });
        assert_eq!(
            VoicePatchKernel::new(NodeId(1), 48_000, delay(max_s)).err(),
            expected,
            "{max_s}"
        );
        assert_eq!(
            PatchJitKernel::new(NodeId(1), 48_000, delay(max_s)).err(),
            expected,
            "{max_s}"
        );
    }
}
