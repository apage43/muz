//! Validation read from the instruction footprint table.

use super::*;

fn string(delay_slot: u16) -> PatchOp {
    PatchOp::WaveguideString {
        delay_slot,
        excite: 0,
        freq_hz: 1,
        feedback: 0,
        damping: 0,
    }
}

fn program(ops: Vec<PatchOp>, lines: u16) -> PatchProgram {
    let out = (ops.len() - 1) as u16;
    PatchProgram {
        ops,
        out_left: out,
        out_right: out,
        delay_line_slots: lines,
        is_fx: true,
        ..PatchProgram::default()
    }
}

// Strings and delay lines keep their write cursors by delay slot, so a string
// cannot share its slot with another string or with a delay line.
#[test]
fn a_string_owns_its_delay_slot() {
    let head = || vec![PatchOp::AudioInL, PatchOp::Const(440.)];
    let mut ops = head();
    ops.extend([string(0), string(1)]);
    assert_eq!(validate(&program(ops, 2)), Ok(()));

    let mut ops = head();
    ops.extend([string(0), string(0)]);
    assert_eq!(
        validate(&program(ops, 1)),
        Err(PatchError::InvalidProgram { op: Some(3) })
    );

    let mut ops = head();
    ops.extend([
        string(0),
        PatchOp::DelayRead {
            delay_slot: 0,
            delay_s: 0,
            max_s: 0.01,
            interp: 0,
        },
    ]);
    assert_eq!(
        validate(&program(ops, 1)),
        Err(PatchError::InvalidProgram { op: Some(3) })
    );
}

// Each row of the table is checked the same way: a register read must name an
// earlier instruction, except the deferred input of a delay write.
#[test]
fn register_reads_must_precede_the_reader() {
    let forward = program(
        vec![
            PatchOp::Const(1.),
            PatchOp::Clamp {
                src: 0,
                min: 0,
                max: 2,
            },
            PatchOp::Const(2.),
        ],
        0,
    );
    assert_eq!(
        validate(&forward),
        Err(PatchError::InvalidProgram { op: Some(1) })
    );
    let deferred = program(
        vec![
            PatchOp::Const(0.5),
            PatchOp::DelayWrite {
                delay_slot: 0,
                input: 2,
                feedback: 0,
                damping: 0,
            },
            PatchOp::Const(2.),
        ],
        1,
    );
    assert_eq!(validate(&deferred), Ok(()));
}
