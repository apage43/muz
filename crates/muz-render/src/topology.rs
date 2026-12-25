//! The one renderable topology every render path uses.

use crate::RenderError;
use muz_score::CompiledWorkspace;
use muz_types::{
    AudioEdge, BusBinding, DeviceInstanceSpec, FormSpine, NodeId, SessionTopology, TrackBinding,
    VoiceMode, builtin_device_spec,
};
use std::collections::BTreeSet;

/// The compiled topology made renderable. A piece that declares parts but no
/// tracks plays every part on `synth.studio` into the master bus (the render
/// reports this as [`crate::RenderWarning::AutoInstrumented`]); part names
/// never choose an instrument. Track sends and bus pans are already in the
/// compiled topology (send devices and the bus fader's pan).
pub fn ensure_renderable_topology(ws: &CompiledWorkspace) -> SessionTopology {
    let mut topo = (*ws.topology).clone();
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
        for (part_id, part) in &ws.parts {
            let inst_id = NodeId(next_id);
            next_id += 1;
            topo.devices.push(DeviceInstanceSpec {
                node_id: inst_id,
                path: format!("{part_id}.inst"),
                spec: spec("synth.studio"),
                param_values: Vec::new(),
                voice_mode: part.voice_mode.clone(),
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

fn track_nodes(track: &TrackBinding) -> impl Iterator<Item = NodeId> + '_ {
    track
        .instrument_node
        .into_iter()
        .chain(track.insert_nodes.iter().copied())
}

fn bus_nodes(bus: &BusBinding) -> impl Iterator<Item = NodeId> + '_ {
    std::iter::once(bus.node_id).chain(bus.insert_nodes.iter().copied())
}

/// Adds to `nodes` everything the `(from, to)` links lead to.
fn spread<I: Iterator<Item = (NodeId, NodeId)>>(
    nodes: &mut BTreeSet<NodeId>,
    links: impl Fn() -> I,
) {
    loop {
        let before = nodes.len();
        for (from, to) in links() {
            if nodes.contains(&from) {
                nodes.insert(to);
            }
        }
        if nodes.len() == before {
            break;
        }
    }
}

/// Reduces `topo` to the mix of `tracks`: those tracks, every bus and send
/// they reach, the master, and whatever keys a sidechain on that path. A
/// sidechain source keeps its own inputs but is not heard, unless it is a bus
/// the tracks pass through, which then holds the selected tracks only.
pub(crate) fn keep_mix(topo: &mut SessionTopology, tracks: &BTreeSet<String>) {
    let mut heard: BTreeSet<NodeId> = topo
        .tracks
        .iter()
        .filter(|t| tracks.contains(&t.track_id))
        .flat_map(track_nodes)
        .collect();
    let audio = || topo.edges.iter().filter(|e| !e.is_sidechain);
    // A kit track is fed by its pads, which are tracks of their own.
    spread(&mut heard, || audio().map(|e| (e.to, e.from)));
    let master = topo.buses.iter().filter(|b| b.bus_id == "master");
    heard.extend(master.flat_map(bus_nodes));
    spread(&mut heard, || audio().map(|e| (e.from, e.to)));
    topo.edges
        .retain(|e| e.is_sidechain || !heard.contains(&e.to) || heard.contains(&e.from));
    keep_upstream(topo, heard);
}

/// Reduces `topo` to `needed` and everything that feeds it, sidechains
/// included, so the outputs of `needed` do not change. Tracks and buses stay
/// whole.
pub(crate) fn keep_upstream(topo: &mut SessionTopology, mut needed: BTreeSet<NodeId>) {
    loop {
        let before = needed.len();
        spread(&mut needed, || topo.edges.iter().map(|e| (e.to, e.from)));
        for track in &topo.tracks {
            if track_nodes(track).any(|n| needed.contains(&n)) {
                needed.extend(track_nodes(track));
            }
        }
        for bus in &topo.buses {
            if bus_nodes(bus).any(|n| needed.contains(&n)) {
                needed.extend(bus_nodes(bus));
            }
        }
        if needed.len() == before {
            break;
        }
    }
    topo.devices.retain(|d| needed.contains(&d.node_id));
    topo.edges
        .retain(|e| needed.contains(&e.from) && needed.contains(&e.to));
    topo.tracks
        .retain(|t| track_nodes(t).any(|n| needed.contains(&n)));
    topo.buses.retain(|b| needed.contains(&b.node_id));
    topo.automations.retain(|a| needed.contains(&a.target_node));
}

/// The nodes whose outputs are the stems of `tracks` and the outputs of
/// `buses`.
pub(crate) fn capture_nodes(
    topo: &SessionTopology,
    tracks: &[String],
    buses: &[String],
) -> BTreeSet<NodeId> {
    topo.tracks
        .iter()
        .filter(|t| tracks.contains(&t.track_id))
        .filter_map(|t| track_nodes(t).last())
        .chain(
            topo.buses
                .iter()
                .filter(|b| buses.contains(&b.bus_id))
                .map(bus_output_node),
        )
        .collect()
}

/// The node whose output is the bus's output: its last insert, or the bus
/// node itself.
pub fn bus_output_node(bus: &BusBinding) -> NodeId {
    bus.insert_nodes.last().copied().unwrap_or(bus.node_id)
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
