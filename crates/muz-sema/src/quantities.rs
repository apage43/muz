//! Quantity rules shared by semantic analysis, patch expressions and evaluation.
//! A missing type postpones a decision. A scalar is a known dimensionless value.

use crate::DimType;
use muz_syntax::BinaryOp;

pub const SCORE_TIME_DIVISION: &str =
    "cannot divide a scalar by score time. For a quarter beat write `1beats / 4` or `1/4beats`";

fn midi_number(d: DimType) -> DimType {
    if d == DimType::Pitch {
        DimType::Scalar
    } else {
        d
    }
}

/// Common numeric unit for comparisons, extrema and clamp bounds. Unlike
/// addition this cannot transpose a pitch. Ratio and MIDI readings can be
/// compared with ordinary numbers.
pub fn comparable(lhs: DimType, rhs: DimType) -> Result<DimType, String> {
    use DimType::*;
    match (lhs, rhs) {
        (Any, _) | (_, Any) => Ok(Any),
        (a, b) if a == b => Ok(a),
        (Signal, Scalar | Ratio) | (Scalar | Ratio, Signal) => Ok(Signal),
        (Scalar, d @ (Pitch | Ratio)) | (d @ (Pitch | Ratio), Scalar) => Ok(d),
        (Ratio, Pitch) | (Pitch, Ratio) => Ok(Scalar),
        _ => Err(format!(
            "cannot compare incompatible dimensions `{lhs}` and `{rhs}`"
        )),
    }
}

/// The dimension of an arithmetic expression. Raw device units are handled
/// by the argument binder and never inferred from the other operand here.
pub fn arithmetic(op: BinaryOp, lhs: DimType, rhs: DimType) -> Result<DimType, String> {
    use BinaryOp::*;
    use DimType::*;
    if lhs == Any || rhs == Any {
        return Ok(Any);
    }
    match (op, lhs, rhs) {
        (Add | Sub, Pitch, Semitones) | (Add, Semitones, Pitch) => return Ok(Pitch),
        (Add | Sub, Pitch | Scalar, Pitch) | (Add | Sub, Pitch, Scalar) => return Ok(Scalar),
        (Add | Sub, a, b) if a == b => return Ok(a),
        (Add | Sub, Ratio, Scalar) | (Add | Sub, Scalar, Ratio) => return Ok(Scalar),
        (Add | Sub, Signal, Scalar | Ratio) | (Add | Sub, Scalar | Ratio, Signal) => {
            return Ok(Signal);
        }
        (Add | Sub, _, _) => {
            return Err(format!(
                "cannot add or subtract incompatible dimensions `{lhs}` and `{rhs}`"
            ));
        }
        _ => {}
    }
    let (a, b) = (midi_number(lhs), midi_number(rhs));
    match (op, a, b) {
        (Mul, Scalar, d) | (Mul, d, Scalar) => Ok(d),
        (Mul, Ratio, d) | (Mul, d, Ratio) => Ok(d),
        (Mul, Signal, d) | (Mul, d, Signal) => Ok(d),
        (Mul, Hz, Seconds) | (Mul, Seconds, Hz) => Ok(Scalar),
        (Mul, Stereo, Stereo) => Ok(Stereo),
        (Div, x, y) if x == y && (x.is_physical_dimension() || x == Ratio) => Ok(Scalar),
        (Div, d, Scalar | Ratio) => Ok(d),
        (Div, Scalar | Ratio | Signal, Hz) => Ok(Seconds),
        (Div, Scalar | Ratio | Signal, Seconds) => Ok(Hz),
        (Div, Signal, Signal) => Ok(Signal),
        (Mod, x, y) if x == y => Ok(x),
        (Mod, Ratio, Scalar) | (Mod, Scalar, Ratio) => Ok(Scalar),
        (Div, Scalar, ScoreTick) => Err(SCORE_TIME_DIVISION.into()),
        (Mul, _, _) => Err(format!(
            "cannot multiply incompatible dimensions `{lhs}` and `{rhs}`"
        )),
        (Div, _, _) => Err(format!(
            "cannot divide incompatible dimensions `{lhs}` by `{rhs}`"
        )),
        (Mod, _, _) => Err(format!("cannot take the remainder of `{lhs}` by `{rhs}`")),
        _ => Err(format!("expected arithmetic, found `{op:?}`")),
    }
}
