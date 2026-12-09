//! Points the control lanes of each part (see [`crate::perf_meta::PartLane`]) at the
//! devices that play it, as automation.
//!
//! A lane called `name` drives the parameter with exactly that id on every device of each
//! track that plays the part: the instrument and the track's inserts. Its values are read in
//! that parameter's unit, like `automate` values. Every renderer then plays it as it plays
//! automation, so it runs independently of the notes (before the first one, across them and
//! through the gaps), and a section render resumes it where the section starts.

use crate::eval::{Evaluator, Value};
use crate::perf_meta::{LaneShape, PartLane, PartPerformanceData, ScoreGesture};
use muz_sema::CompiledPatch;
use muz_syntax::TrackDecl;
use muz_types::DiagCode;
use muz_types::{
    AutomationSegment, ByteSpan, CANONICAL_PPQ, Diagnostic, DiagnosticSeverity, SessionTopology,
    TickSpan,
};
use std::collections::BTreeMap;

/// A lane names no parameter of any device of a track that plays its part.
pub const LANE_WITHOUT_TARGET: DiagCode = DiagCode::E0556;
/// A lane and an `automate` declaration, or two lanes, drive one parameter at once.
pub const LANE_CONFLICT: DiagCode = DiagCode::E0557;

/// Adds one automation segment to `topology` for each lane of each played part and each
/// device parameter it drives. Mistakes are reported at the declaration of the track that
/// plays the part.
pub(crate) fn lower_part_lanes(
    topology: &mut SessionTopology,
    part_performance: &BTreeMap<String, PartPerformanceData>,
    track_decls: &[(String, TrackDecl)],
    patches: &BTreeMap<String, CompiledPatch>,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let written = topology.automations.len();
    let mut lowered: Vec<(AutomationSegment, (String, ByteSpan), String)> = Vec::new();
    for track in &topology.tracks {
        let Some(perf) = track.part_id.as_ref().and_then(|p| part_performance.get(p)) else {
            continue;
        };
        let part_id = track.part_id.as_deref().unwrap_or_default();
        let mut lanes: Vec<PartLane> = perf
            .gestures
            .iter()
            .filter_map(|g| match g {
                ScoreGesture::Lane(lane) if !lane.points.is_empty() => Some(lane.clone()),
                _ => None,
            })
            .collect();
        if lanes.is_empty() {
            continue;
        }
        let at = track_decls
            .iter()
            .find(|(_, t)| t.name.name == track.track_id)
            .map_or_else(Default::default, |(file, t)| (file.clone(), t.span));
        // Of a part's lanes with one name, a later one takes over from an earlier one
        // where it starts (a phrase's breath lane runs on until the next phrase's lane).
        lanes.sort_by(|a, b| a.name.cmp(&b.name).then(a.points[0].0.cmp(&b.points[0].0)));
        for i in 1..lanes.len() {
            let (earlier, later) = lanes.split_at_mut(i);
            let (prev, next) = (&mut earlier[i - 1], &later[0]);
            if prev.name != next.name {
                continue;
            }
            let start = next.points[0].0;
            if prev.points[0].0 == start {
                diagnostics.push(Diagnostic {
                    code: LANE_CONFLICT.to_owned(),
                    severity: DiagnosticSeverity::Error,
                    file: at.0.clone(),
                    span: at.1,
                    message: format!(
                        "part `{part_id}` has two `{}` lanes starting on beat {}; a lane can only take over from another at a later beat",
                        next.name,
                        start.0 as f64 / CANONICAL_PPQ as f64
                    ),
                });
                continue;
            }
            prev.clip(prev.points[0].0, start);
        }
        let lanes = &lanes;
        let chain: Vec<_> = track
            .instrument_node
            .iter()
            .chain(&track.insert_nodes)
            .filter_map(|id| topology.devices.iter().find(|d| d.node_id == *id))
            .collect();
        let mut reported = Vec::new();
        for lane in lanes {
            let targets: Vec<_> = chain
                .iter()
                .filter_map(|d| {
                    let p = d.spec.params.iter().find(|p| p.id == lane.name)?;
                    Some((*d, p.index))
                })
                .collect();
            if targets.is_empty() {
                if !reported.contains(&lane.name) {
                    reported.push(lane.name.clone());
                    diagnostics.push(no_target(&at, &track.track_id, part_id, lane, &chain));
                }
                continue;
            }
            for (dev, param) in targets {
                if let Some(patch) = dev.spec.type_id.strip_prefix("patch.")
                    && patches
                        .get(patch)
                        .is_some_and(|p| p.is_compile_time_param(&lane.name))
                {
                    diagnostics.push(muz_sema::automated_compile_time_param_error(
                        &at.0, at.1, patch, &lane.name,
                    ));
                    continue;
                }
                let mut waypoints = Vec::with_capacity(lane.points.len());
                for &(tick, value) in &lane.points {
                    let v = Value::Num {
                        value,
                        dim: crate::eval::lane_dim(lane.unit),
                    };
                    match eval.automation_value(&dev.spec, param, &lane.name, None, &v) {
                        Ok(y) if y.is_finite() => waypoints.push((
                            tick,
                            y,
                            !matches!(lane.shape, LaneShape::Step | LaneShape::SmoothStep),
                        )),
                        Ok(_) | Err(_) => {
                            let message = format!(
                                "lane `{}` of part `{part_id}` cannot drive `{}.{}`",
                                lane.name, dev.path, lane.name
                            );
                            let mut d =
                                eval.error_diagnostic(DiagCode::E0302, &at.0, at.1, message);
                            if !d.message.starts_with("lane ") {
                                d.message = format!(
                                    "lane `{}` of part `{part_id}` on `{}`: {}",
                                    lane.name, dev.path, d.message
                                );
                            }
                            diagnostics.push(d);
                            waypoints.clear();
                            break;
                        }
                    }
                }
                let (Some(first), Some(last)) = (waypoints.first(), waypoints.last()) else {
                    continue;
                };
                let segment = AutomationSegment {
                    target_node: dev.node_id,
                    node_path: format!("{}.{}", dev.path, lane.name),
                    param,
                    span: TickSpan {
                        start: first.0,
                        end: last.0,
                    },
                    from_value: first.1,
                    to_value: last.1,
                    smooth: matches!(lane.shape, LaneShape::Smooth | LaneShape::SmoothStep),
                    waypoints,
                };
                lowered.push((
                    segment,
                    at.clone(),
                    format!("lane `{}` of part `{part_id}`", lane.name),
                ));
            }
        }
    }
    // A parameter is driven by one lane or automation at a time.
    for (i, (segment, (file, span), what)) in lowered.iter().enumerate() {
        let earlier = topology.automations[..written]
            .iter()
            .map(|a| (a, "an `automate` declaration".to_owned()))
            .chain(lowered[..i].iter().map(|(a, _, w)| (a, w.clone())));
        for (other, other_what) in earlier {
            if other.target_node == segment.target_node
                && other.param == segment.param
                && overlaps(other.span, segment.span)
            {
                let beats = |t: muz_types::ScoreTick| t.0 as f64 / CANONICAL_PPQ as f64;
                let (from, to) = (
                    beats(segment.span.start.max(other.span.start)),
                    beats(segment.span.end.min(other.span.end)),
                );
                diagnostics.push(Diagnostic {
                    code: LANE_CONFLICT.to_owned(),
                    severity: DiagnosticSeverity::Error,
                    file: file.clone(),
                    span: *span,
                    message: format!(
                        "{what} and {other_what} both drive `{}` from beat {from} to beat {to}",
                        segment.node_path
                    ),
                });
                break;
            }
        }
    }
    topology
        .automations
        .extend(lowered.into_iter().map(|(segment, _, _)| segment));
}

/// Whether two segments drive a parameter at the same time. Segments that only meet end to
/// start take turns.
fn overlaps(a: TickSpan, b: TickSpan) -> bool {
    (a.start < b.end && b.start < a.end) || a.start == b.start
}

fn no_target(
    (file, span): &(String, ByteSpan),
    track: &str,
    part: &str,
    lane: &PartLane,
    chain: &[&muz_types::DeviceInstanceSpec],
) -> Diagnostic {
    let mut params: Vec<&str> = chain
        .iter()
        .flat_map(|d| d.spec.params.iter().map(|p| p.id.as_str()))
        .collect();
    params.sort_unstable();
    params.dedup();
    let devices: Vec<String> = chain.iter().map(|d| format!("`{}`", d.path)).collect();
    let hint = if params.is_empty() {
        String::new()
    } else {
        format!("; available parameters: {}", params.join(", "))
    };
    Diagnostic {
        code: LANE_WITHOUT_TARGET.to_owned(),
        severity: DiagnosticSeverity::Error,
        file: file.clone(),
        span: *span,
        message: format!(
            "track `{track}` plays part `{part}`, whose lane `{}` has no target: no device on the track ({}) has parameter `{}`{hint}",
            lane.name,
            devices.join(", "),
            lane.name
        ),
    }
}
