//! Compare actual controls on either side of one source splice. A routed
//! signal can change throughout the graph without moving any other control.
use super::*;
use muz_proto::{ControlChange, ParamImpact, ParamScope};
use muz_types::ParamIdx;

type Controls<'a> = BTreeMap<(&'a str, &'a str), (&'a str, ParamIdx, f32)>;

fn controls(topology: &SessionTopology) -> Controls<'_> {
    let mut values = BTreeMap::new();
    for track in &topology.tracks {
        let id = track.track_id.as_str();
        values.insert((id, "gain_db"), ("track", ParamIdx(0), track.send_gain_db));
        values.insert((id, "pan"), ("track", ParamIdx(1), track.pan));
    }
    for bus in &topology.buses {
        let id = bus.bus_id.as_str();
        values.insert((id, "gain_db"), ("bus", ParamIdx(0), bus.gain_db));
        values.insert((id, "pan"), ("bus", ParamIdx(1), bus.pan));
    }
    for device in &topology.devices {
        let path = device.path.as_str();
        // The graph implements a strip with a stereo device. Count its
        // fader once, under the same path as a Desk or CLI gesture.
        if device.spec.type_id == "bus.stereo"
            && (values.contains_key(&(path, "gain_db"))
                || path
                    .strip_suffix(".out")
                    .is_some_and(|id| values.contains_key(&(id, "gain_db"))))
        {
            continue;
        }
        for p in &device.spec.params {
            let value = device
                .param_values
                .iter()
                .find(|(i, _)| *i == p.index)
                .map_or(p.default_value, |(_, v)| *v);
            values.insert(
                (path, p.id.as_str()),
                (device.spec.type_id.as_str(), p.index, value),
            );
        }
    }
    values
}

/// Apply only after readback proves that the requested control moved to the
/// requested value. A bare binding or patch default has no implicit consumers.
pub fn verify_param_scope(
    before: &SessionTopology,
    after: &SessionTopology,
    file: &Path,
    source: &str,
    written: &str,
    op: &ParamOverrideOp,
    acknowledged: &[String],
) -> Result<(), LensEditError> {
    let old = controls(before);
    let new = controls(after);
    if old.len() != new.len() {
        return Err(LensEditError::ChangedControlSet);
    }
    let mut changes = Vec::new();
    for ((node, id), (kind, index, from)) in old {
        let Some(&(next_kind, next_index, to)) = new.get(&(node, id)) else {
            return Err(LensEditError::ChangedControlSet);
        };
        if kind != next_kind || index != next_index {
            return Err(LensEditError::ChangedControlSet);
        }
        if from != to {
            changes.push(ControlChange {
                node_path: node.into(),
                param_id: id.into(),
                param: index,
                device_type: kind.into(),
                from_value: from,
                to_value: to,
            });
        }
    }
    let root = op.node_path.split('.').next().unwrap_or("");
    let strip = before.tracks.iter().any(|t| t.track_id == root)
        || before.buses.iter().any(|b| b.bus_id == root);
    let linked = match changes.as_slice() {
        [] => false,
        [only] if strip => {
            // Readback above has resolved aliases. A change on another
            // strip or to a different value still requires explicit review.
            only.node_path.split('.').next() != Some(root)
                || !close(only.from_value, op.from_value)
                || !close(only.to_value, op.to_value)
        }
        _ => true,
    };
    if !linked && !matches!(op.scope, Some(ParamScope::Linked(_))) {
        return Ok(());
    }
    let line = source
        .lines()
        .zip(written.lines())
        .find(|(a, b)| a != b)
        .map_or("", |(a, _)| a.trim());
    let impact = Box::new(ParamImpact {
        file: file.to_string_lossy().replace('\\', "/"),
        source: line.into(),
        controls: changes,
    });
    match &op.scope {
        Some(ParamScope::Linked(approved)) if approved == &impact => (),
        Some(_) => return Err(LensEditError::ScopeChanged(impact)),
        None => return Err(LensEditError::ScopeRequired(impact)),
    }
    for c in &impact.controls {
        let root = c.node_path.split('.').next().unwrap_or("");
        if before.buses.iter().any(|b| b.bus_id == root)
            && let ControlOwner::SharedBus {
                bus_id,
                fed_by_parts,
            } = bus_owner(before, root)
            && !acknowledged.contains(&bus_id)
        {
            return Err(LensEditError::Guard(LensError::SharedOwnerConflict {
                bus_id,
                affected_parts: fed_by_parts,
            }));
        }
    }
    Ok(())
}
