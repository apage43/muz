//! The one renderable topology every render path uses.

use crate::RenderError;
use muz_score::CompiledWorkspace;
use muz_types::{
    AudioEdge, BusBinding, DeviceInstanceSpec, FormSpine, NodeId, ParamIdx, SessionTopology,
    TrackBinding, VoiceMode, builtin_device_spec,
};
use std::collections::BTreeMap;

/// The compiled topology made renderable. A piece that declares parts but no
/// tracks plays every part on `synth.studio` into the master bus (the render
/// reports this as [`crate::RenderWarning::AutoInstrumented`]); part names
/// never choose an instrument. Track sends and bus pans are applied.
pub fn ensure_renderable_topology(ws: &CompiledWorkspace) -> SessionTopology {
    let mut topo = ws.topology.clone();
    if topo.tracks.is_empty() && !ws.parts.is_empty() {
        let spec = |type_id: &str| {
            builtin_device_spec(type_id)
                .unwrap_or_else(|| panic!("`{type_id}` is missing from the device catalogue"))
        };
        let mut next_id = topo
            .devices
            .iter()
            .map(|d| d.node_id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let master_node = if let Some(b) = topo.buses.iter().find(|b| b.bus_id == "master") {
            b.node_id
        } else {
            let id = NodeId(next_id);
            next_id += 1;
            topo.devices.push(DeviceInstanceSpec {
                node_id: id,
                path: "master".to_owned(),
                spec: spec("bus.stereo"),
                param_values: Vec::new(),
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            topo.buses.push(BusBinding {
                bus_id: "master".to_owned(),
                node_id: id,
                insert_nodes: Vec::new(),
                output_bus: None,
                gain_db: 0.0,
                pan: 0.0,
            });
            id
        };
        for part_id in ws.parts.keys() {
            let inst_id = NodeId(next_id);
            next_id += 1;
            topo.devices.push(DeviceInstanceSpec {
                node_id: inst_id,
                path: format!("{part_id}.inst"),
                spec: spec("synth.studio"),
                param_values: Vec::new(),
                voice_mode: ws
                    .part_voice_modes
                    .get(part_id)
                    .cloned()
                    .unwrap_or(VoiceMode::Poly),
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            topo.edges.push(AudioEdge {
                from: inst_id,
                to: master_node,
                gain_db: -3.0,
                is_sidechain: false,
            });
            topo.tracks.push(TrackBinding {
                track_id: part_id.clone(),
                part_id: Some(part_id.clone()),
                instrument_node: Some(inst_id),
                insert_nodes: Vec::new(),
                output_bus: "master".to_owned(),
                send_gain_db: -3.0,
                pan: 0.0,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            });
        }
    }
    apply_extra_sends_and_bus_pan(&mut topo);
    topo
}

/// Routes each `TrackBinding::extra_sends` entry not yet present as an edge,
/// and writes each bus's pan onto its output fader. Idempotent.
pub fn apply_extra_sends_and_bus_pan(topo: &mut SessionTopology) {
    let bus_nodes: BTreeMap<String, NodeId> = topo
        .buses
        .iter()
        .map(|b| (b.bus_id.clone(), b.node_id))
        .collect();
    for tr in &topo.tracks {
        let Some(from_node) = tr.insert_nodes.last().copied().or(tr.instrument_node) else {
            continue;
        };
        for send in &tr.extra_sends {
            let Some(&target_bus_node) = bus_nodes.get(&send.bus_id) else {
                continue;
            };
            let send_dev_path = format!("{}.send.{}", tr.track_id, send.bus_id);
            let already_present = topo
                .edges
                .iter()
                .any(|e| !e.is_sidechain && e.from == from_node && e.to == target_bus_node)
                || topo.devices.iter().any(|d| d.path == send_dev_path);
            if !already_present {
                let effective_gain_db = if send.pre_fader {
                    send.gain_db
                } else {
                    send.gain_db + tr.send_gain_db
                };
                topo.edges.push(AudioEdge {
                    from: from_node,
                    to: target_bus_node,
                    gain_db: effective_gain_db,
                    is_sidechain: false,
                });
            }
        }
    }
    for bus in &topo.buses {
        let pan_node = bus_output_node(bus);
        if bus.pan.is_finite()
            && bus.pan.abs() > 1e-6
            && let Some(dev) = topo.devices.iter_mut().find(|d| d.node_id == pan_node)
            && dev.spec.type_id == "bus.stereo"
        {
            let clamped = bus.pan.clamp(-1.0, 1.0);
            if let Some((_, val)) = dev
                .param_values
                .iter_mut()
                .find(|(idx, _)| *idx == ParamIdx(1))
            {
                *val = clamped;
            } else {
                dev.param_values.push((ParamIdx(1), clamped));
            }
        }
    }
}

/// The node whose output is the bus's output: its last insert, or the bus
/// node itself.
pub fn bus_output_node(bus: &BusBinding) -> NodeId {
    bus.insert_nodes.last().copied().unwrap_or(bus.node_id)
}

/// Buses (other than master) that an acoustic check rule measures, so a
/// check render captures them.
pub fn acoustic_bus_targets(topo: &SessionTopology) -> Vec<String> {
    topo.buses
        .iter()
        .filter(|b| {
            b.bus_id != "master"
                && topo
                    .gates
                    .iter()
                    .any(|g| g.target == b.bus_id && g.rules.iter().any(|r| !r.is_static()))
        })
        .map(|b| b.bus_id.clone())
        .collect()
}

/// Resolves a section name: an exact id (`chorus#2`), or a bare name that
/// occurs once (`bridge` for `bridge#1`).
pub fn resolve_section<'a>(spine: &'a FormSpine, query: &str) -> Result<&'a str, RenderError> {
    if let Some(exact) = spine.sections.iter().find(|s| s.id == query) {
        return Ok(exact.id.as_str());
    }
    let matches: Vec<&str> = spine
        .sections
        .iter()
        .filter(|s| s.id.split('#').next() == Some(query))
        .map(|s| s.id.as_str())
        .collect();
    match matches.as_slice() {
        [only] => Ok(only),
        [] => Err(RenderError::UnknownSection {
            query: query.to_owned(),
            available: spine.sections.iter().map(|s| s.id.clone()).collect(),
        }),
        many => Err(RenderError::AmbiguousSection {
            query: query.to_owned(),
            candidates: many.iter().map(|s| (*s).to_owned()).collect(),
        }),
    }
}
