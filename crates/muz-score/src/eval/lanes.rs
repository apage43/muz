//! Part-level control lanes: `lane(name, curve)` and `pattern.lane(name, curve)`.
//!
//! A lane is pattern content, like a control change: it moves with the pattern through
//! `seq`, `stack`, `repeat`, `slice`, `shift` and score splices, and is placed with the
//! part. The compiler then points it at the parameter of that name on the devices of the
//! tracks that play the part (see `crate::part_lanes`).

use super::errors::EvalErrorKind;
use super::{CurveInterp, DimHint, Evaluator, PatternVal, Value};
use crate::perf_meta::{LaneShape, LaneUnit, PartLane, ScoreGesture};
use muz_types::{CANONICAL_PPQ, ScoreTick};
use std::collections::BTreeMap;
use std::rc::Rc;

impl Evaluator {
    /// Reads the `name` and `curve` arguments of `callee` into a lane. Positions are score
    /// time from the start of the pattern (`beats`, or plain numbers of beats); values may
    /// be in any unit and are read in the unit of the parameter the lane drives.
    pub(super) fn lane_arg(
        &mut self,
        callee: &str,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
    ) -> Result<PartLane, String> {
        let name = match pos.first().or_else(|| named.get("name")) {
            Some(Value::Str(s)) if is_lane_name(s) => s.clone(),
            Some(other) => {
                return self.fail(EvalErrorKind::ArgumentType {
                    callee: callee.to_owned(),
                    name: "name".to_owned(),
                    expected: "a parameter name such as `\"air\"`",
                    found: super::value_kind(other),
                });
            }
            None => {
                return self.fail(EvalErrorKind::MissingArgument {
                    callee: callee.to_owned(),
                    name: "name".to_owned(),
                });
            }
        };
        let curve = match pos.get(1).or_else(|| named.get("curve")) {
            Some(Value::Curve(c)) => c.clone(),
            Some(other) => {
                return self.fail(EvalErrorKind::ArgumentType {
                    callee: callee.to_owned(),
                    name: "curve".to_owned(),
                    expected: "a curve",
                    found: super::value_kind(other),
                });
            }
            None => {
                return self.fail(EvalErrorKind::MissingArgument {
                    callee: callee.to_owned(),
                    name: "curve".to_owned(),
                });
            }
        };
        if curve.points.is_empty() {
            return self.fail(EvalErrorKind::AutomationEmptyCurve);
        }
        if curve.points.windows(2).any(|w| w[1].0 < w[0].0) {
            return self.fail(EvalErrorKind::AutomationOutOfOrder);
        }
        let ticks_per_x = match curve.x_dim {
            DimHint::Ticks => 1.0,
            DimHint::None => CANONICAL_PPQ as f64,
            other => {
                return self.fail(EvalErrorKind::ArgumentUnit {
                    callee: callee.to_owned(),
                    name: "curve position".to_owned(),
                    expected: "score time (`beats`) or a plain number of beats",
                    found: other.label(),
                });
            }
        };
        let mut points = Vec::with_capacity(curve.points.len());
        for &(x, y) in &curve.points {
            if !x.is_finite() || !y.is_finite() {
                return self.fail(EvalErrorKind::AutomationEndpoint {
                    found: "a non-finite number",
                });
            }
            points.push((ScoreTick((x * ticks_per_x).round() as i64), y));
        }
        Ok(PartLane {
            name,
            points,
            unit: lane_unit(curve.y_dim),
            shape: match curve.interp {
                CurveInterp::Linear => LaneShape::Linear,
                CurveInterp::Smooth => LaneShape::Smooth,
                CurveInterp::Step => LaneShape::Step,
                CurveInterp::SmoothStep => LaneShape::SmoothStep,
            },
        })
    }

    /// `lane(name, curve)`: a pattern with no notes and no length that carries one lane.
    pub(super) fn lane_builtin(
        &mut self,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        let lane = self.lane_arg("lane", pos, named)?;
        Ok(Value::pattern(PatternVal {
            gestures: vec![ScoreGesture::Lane(lane)],
            ..PatternVal::default()
        }))
    }

    /// `pattern.lane(name, curve)`: the pattern with one more lane, starting where the
    /// pattern starts. Its length is unchanged.
    pub(super) fn lane_method(
        &mut self,
        mut pattern: Rc<PatternVal>,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        let lane = self.lane_arg("pattern.lane", pos, named)?;
        Rc::make_mut(&mut pattern)
            .gestures
            .push(ScoreGesture::Lane(lane));
        Ok(Value::Pattern(pattern))
    }
}

/// A lane name is a parameter name: letters, digits and `_`, not starting with a digit.
fn is_lane_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The lane unit of values written with dimension `dim`.
pub(crate) fn lane_unit(dim: DimHint) -> LaneUnit {
    match dim {
        DimHint::None => LaneUnit::None,
        DimHint::Ticks => LaneUnit::Beats,
        DimHint::Seconds => LaneUnit::Seconds,
        DimHint::Hz => LaneUnit::Hz,
        DimHint::Db => LaneUnit::Db,
        DimHint::Ratio => LaneUnit::Ratio,
        DimHint::Bpm => LaneUnit::Bpm,
        DimHint::Semitones => LaneUnit::Semitones,
        DimHint::Pitch => LaneUnit::Pitch,
    }
}

/// The dimension a value written in lane unit `unit` has.
pub(crate) fn lane_dim(unit: LaneUnit) -> DimHint {
    match unit {
        LaneUnit::None => DimHint::None,
        LaneUnit::Beats => DimHint::Ticks,
        LaneUnit::Seconds => DimHint::Seconds,
        LaneUnit::Hz => DimHint::Hz,
        LaneUnit::Db => DimHint::Db,
        LaneUnit::Ratio => DimHint::Ratio,
        LaneUnit::Bpm => DimHint::Bpm,
        LaneUnit::Semitones => DimHint::Semitones,
        LaneUnit::Pitch => DimHint::Pitch,
    }
}
