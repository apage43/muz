//! The one renderable topology every render path uses.

use crate::RenderError;
use muz_score::CompiledWorkspace;
use muz_types::{
    AudioEdge, BusBinding, DeviceInstanceSpec, FormSpine, NodeId, SessionTopology, TrackBinding,
    VoiceMode, builtin_device_spec,
};

/// The compiled topology made renderable. A piece that declares parts but no
/// tracks plays every part on `synth.studio` into the master bus (the render
/// reports this as [`crate::RenderWarning::AutoInstrumented`]); part names
/// never choose an instrument. Track sends and bus pans are already in the
/// compiled topology (send devices and the bus fader's pan).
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
                solo: false,
                extra_sends: Vec::new(),
            });
        }
    }
    topo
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
