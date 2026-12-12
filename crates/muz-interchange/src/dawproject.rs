//! `.dawproject` bundle exporter. Native devices travel as `Muz2.clap`
//! instances. `<State>` references a CLAP preset containing a `DeviceState`
//! chunk. The XML comment carries the raw chunk as base64.

use crate::{
    DeviceState, FidelityReport, InterchangeError, MUZ2_FX_PLUGIN_ID, MUZ2_INSTRUMENT_PLUGIN_ID,
    MUZ2_PITCH_BEND_RANGE_SEMITONES, MUZ2_RESERVED_CONTROLLERS, NATIVE_DEVICE_TYPE_IDS,
    clap_parameter_range,
    device_state::scale_bounds,
    muz2_tuning_is_lane,
    notes::{PartTimeline, PerformedNote, perform_part, tick_at_seconds},
    write_atomic,
};
use muz_perform::lower_to_gestures;
use muz_proto::clap_preset;
use muz_score::{ExpressCurve, expression_lane_slot};
use muz_types::{
    AutomationSegment, CANONICAL_PPQ, DeviceCategory, DeviceExtraSpec, DeviceInstanceSpec,
    FidelitySeverity, GestureKind, Meter, NodeId, ParamScale, ScoreTick, Seconds, SessionTopology,
    TempoCurve, live_param_gesture,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Cursor, Write},
    path::Path,
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

/// `comment` prefix on `<ClapPlugin>` preceding the base64 `DeviceState` chunk.
pub const STATE_COMMENT_PREFIX: &str = "muz2-state:";

const APP_NAME: &str = "mz";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const XML_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";

/// Per-track audio stems: `track id -> (sample rate, left, right)`.
pub type AudioStems = BTreeMap<String, (u32, Vec<f32>, Vec<f32>)>;
type Stems = AudioStems;

/// Sample rate whose frame grid automation breakpoints are rendered on.
const AUTOMATION_RATE: u32 = 48_000;

/// Options for [`export_dawproject`].
#[derive(Clone, Copy, Debug, Default)]
pub struct DawProjectOptions<'a> {
    /// Reject the export, writing nothing, on any non-`Exact` record.
    pub strict: bool,
    /// Rendered stems to embed as muted audio tracks (`track id -> (rate, L, R)`).
    pub audio_stems: Option<&'a AudioStems>,
}

// ----------------------------------------------------------------------------
// Minimal deterministic XML tree
// ----------------------------------------------------------------------------

struct El {
    name: &'static str,
    attrs: Vec<(&'static str, String)>,
    children: Vec<El>,
    text: Option<String>,
}

impl El {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            attrs: Vec::new(),
            children: Vec::new(),
            text: None,
        }
    }

    fn attr(mut self, key: &'static str, value: impl ToString) -> Self {
        self.attrs.push((key, value.to_string()));
        self
    }

    fn child(mut self, child: El) -> Self {
        self.children.push(child);
        self
    }

    /// Renames a typed element to its role-specific tag.
    fn tag(mut self, name: &'static str) -> Self {
        self.name = name;
        self
    }

    fn text(mut self, text: &str) -> Self {
        self.text = Some(text.to_owned());
        self
    }

    fn push(&mut self, child: El) {
        self.children.push(child);
    }

    fn write(&self, out: &mut String, depth: usize) {
        let indent = |out: &mut String| out.extend(std::iter::repeat_n("  ", depth));
        indent(out);
        out.push('<');
        out.push_str(self.name);
        for (key, value) in &self.attrs {
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            escape(out, value);
            out.push('"');
        }
        if self.children.is_empty() && self.text.is_none() {
            out.push_str("/>\n");
            return;
        }
        out.push('>');
        if let Some(text) = &self.text {
            escape(out, text);
        } else {
            out.push('\n');
            for child in &self.children {
                child.write(out, depth + 1);
            }
            indent(out);
        }
        out.push_str("</");
        out.push_str(self.name);
        out.push_str(">\n");
    }

    fn document(&self) -> String {
        let mut out = XML_HEADER.to_owned();
        self.write(&mut out, 0);
        out
    }
}

fn escape(out: &mut String, value: &str) {
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            // Characters XML 1.0 cannot carry at all.
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
}

// ----------------------------------------------------------------------------
// Shared element helpers
// ----------------------------------------------------------------------------

#[derive(Default)]
struct Ids(u32);

impl Ids {
    fn next(&mut self) -> String {
        self.0 += 1;
        format!("id{}", self.0)
    }
}

fn beats(tick: ScoreTick) -> f64 {
    tick.0 as f64 / CANONICAL_PPQ as f64
}

fn real_point(time: f64, value: f64, interpolation: &str) -> El {
    El::new("RealPoint")
        .attr("time", time)
        .attr("value", value)
        .attr("interpolation", interpolation)
}

fn real_parameter(id: &str, name: &str, unit: &str, value: f64, min: f64, max: f64) -> El {
    El::new("RealParameter")
        .attr("id", id)
        .attr("name", name)
        .attr("unit", unit)
        .attr("value", value)
        .attr("min", min.min(value))
        .attr("max", max.max(value))
}

fn bool_parameter(element: &'static str, id: String, name: &str, value: bool) -> El {
    El::new(element)
        .attr("id", id)
        .attr("name", name)
        .attr("value", value)
}

/// Plugin automation travels as a linear fraction of the CLAP range,
/// including for parameters displayed on a logarithmic scale. Hosts may
/// otherwise interpret native point values as fractions and clip them.
fn normalized(value: f32, (min, max): (f64, f64)) -> f64 {
    if min == max {
        return 0.0;
    }
    ((f64::from(value) - min) / (max - min)).clamp(0.0, 1.0)
}

// ----------------------------------------------------------------------------
// Builder
// ----------------------------------------------------------------------------

struct ParamTarget {
    xml_id: String,
    range: (f64, f64),
    value: f32,
    lane: String,
    /// `Muz2.clap` glides a host's change of the parameter (the live
    /// smoothing policy), so host automation of it is not exact.
    host_glides: bool,
}

struct ChannelSpec {
    track_id: String,
    track_name: String,
    channel_id: String,
    content_type: &'static str,
    role: &'static str,
    destination: Option<String>,
    devices: Vec<NodeId>,
    volume_db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    part_id: Option<String>,
    /// `(destination channel id, send volume in dB)`, post-fader.
    sends: Vec<(String, f32)>,
}

struct Builder<'a> {
    topology: &'a SessionTopology,
    report: FidelityReport,
    ids: Ids,
    devices: BTreeMap<NodeId, &'a DeviceInstanceSpec>,
    mapped_edges: Vec<bool>,
    placed: BTreeSet<NodeId>,
    automation: BTreeMap<(NodeId, u16), Vec<&'a AutomationSegment>>,
    params: BTreeMap<(NodeId, u16), ParamTarget>,
    /// Preset files keyed by their path in the ZIP archive.
    states: BTreeMap<String, Vec<u8>>,
    /// Latest sounding position across every exported note.
    content_end: ScoreTick,
}

impl<'a> Builder<'a> {
    fn new(topology: &'a SessionTopology) -> Self {
        let mut automation: BTreeMap<(NodeId, u16), Vec<&AutomationSegment>> = BTreeMap::new();
        for a in &topology.automations {
            automation
                .entry((a.target_node, a.param.0))
                .or_default()
                .push(a);
        }
        Self {
            topology,
            report: FidelityReport::default(),
            ids: Ids::default(),
            devices: topology.devices.iter().map(|d| (d.node_id, d)).collect(),
            mapped_edges: vec![false; topology.edges.len()],
            placed: BTreeSet::new(),
            automation,
            params: BTreeMap::new(),
            states: BTreeMap::new(),
            content_end: topology
                .spine
                .sections
                .last()
                .map_or(ScoreTick::ZERO, |s| s.span.end),
        }
    }

    fn node_path(&self, node: NodeId) -> String {
        self.devices
            .get(&node)
            .map_or_else(|| format!("node{}", node.0), |d| d.path.clone())
    }

    /// Claims the audio edge `from -> to`, returning its gain.
    fn take_edge(&mut self, from: NodeId, to: NodeId) -> Option<f32> {
        let index = self.topology.edges.iter().enumerate().position(|(i, e)| {
            !self.mapped_edges[i] && !e.is_sidechain && e.from == from && e.to == to
        })?;
        self.mapped_edges[index] = true;
        Some(self.topology.edges[index].gain_db)
    }

    /// Pan applied by the last stereo fader device of a chain, if any.
    fn chain_pan(&self, chain: &[NodeId]) -> Option<f32> {
        chain.iter().rev().find_map(|node| {
            let device = self.devices.get(node)?;
            if device.spec.type_id != "bus.stereo" || device.is_external_plugin() {
                return None;
            }
            let param = device.spec.params.iter().find(|p| p.id == "pan")?;
            Some(
                device
                    .param_values
                    .iter()
                    .rev()
                    .find(|(i, _)| *i == param.index)
                    .map_or(param.default_value, |(_, v)| *v),
            )
        })
    }

    /// The channel `Pan` for a binding's pan: centred when a fader device in
    /// the chain (exported as a plugin) already applies it, so it is never
    /// applied twice; otherwise the host's pan law stands in for the engine's.
    fn channel_pan(&mut self, chain: &[NodeId], pan: f32, path: &str) -> f32 {
        if self
            .chain_pan(chain)
            .is_some_and(|applied| (applied - pan).abs() <= 1e-6)
            || pan == 0.0
        {
            return 0.0;
        }
        self.report.approximated("channel.pan_law", path);
        pan
    }

    /// A channel's device list is serial at unity gain; report anything else.
    fn check_chain(&mut self, chain: &[NodeId]) {
        for pair in chain.windows(2) {
            let path = self.node_path(pair[1]);
            match self.take_edge(pair[0], pair[1]) {
                None => self
                    .report
                    .approximated("channel.chain_edge_missing", &path),
                Some(gain) if gain != 0.0 => self.report.approximated("edge.insert_gain", &path),
                Some(_) => {}
            }
        }
    }

    fn plan_channels(&mut self) -> Vec<ChannelSpec> {
        let topology = self.topology;
        let master = topology
            .buses
            .iter()
            .position(|b| b.bus_id == "master")
            .or_else(|| topology.buses.iter().position(|b| b.output_bus.is_none()));
        let bus_channels: Vec<String> = topology.buses.iter().map(|_| self.ids.next()).collect();
        let master_channel = match master {
            Some(i) => bus_channels[i].clone(),
            None => self.ids.next(),
        };
        let bus_index = |name: &str| topology.buses.iter().position(|b| b.bus_id == name);

        let mut channels = Vec::new();
        for track in &topology.tracks {
            let chain: Vec<NodeId> = track
                .instrument_node
                .into_iter()
                .chain(track.insert_nodes.iter().copied())
                .collect();
            self.check_chain(&chain);
            let target = bus_index(&track.output_bus);
            if target.is_none() && track.output_bus != "master" {
                self.report
                    .approximated("channel.unrouted", &track.track_id);
            }
            let mut volume_db = track.send_gain_db;
            if let (Some(&out), Some(bus)) = (chain.last(), target.or(master)) {
                match self.take_edge(out, topology.buses[bus].node_id) {
                    Some(gain) => volume_db = gain,
                    None => self
                        .report
                        .approximated("channel.unrouted", &track.track_id),
                }
            }
            let pan = self.channel_pan(&chain, track.pan, &track.track_id);
            channels.push(ChannelSpec {
                track_id: self.ids.next(),
                track_name: track.track_id.clone(),
                channel_id: self.ids.next(),
                content_type: "notes",
                role: "regular",
                destination: Some(
                    target.map_or_else(|| master_channel.clone(), |i| bus_channels[i].clone()),
                ),
                devices: chain,
                volume_db,
                pan,
                mute: false,
                solo: track.solo,
                part_id: track.part_id.clone(),
                sends: Vec::new(),
            });
        }

        let mut master_spec = None;
        for (i, bus) in topology.buses.iter().enumerate() {
            let chain: Vec<NodeId> = std::iter::once(bus.node_id)
                .chain(bus.insert_nodes.iter().copied())
                .collect();
            self.check_chain(&chain);
            let is_master = master == Some(i);
            let mut volume_db = bus.gain_db;
            let target = bus.output_bus.as_deref().and_then(bus_index);
            let destination = match target {
                Some(t) => {
                    match self.take_edge(chain[chain.len() - 1], topology.buses[t].node_id) {
                        Some(gain) => volume_db = gain,
                        None => self.report.approximated("channel.unrouted", &bus.bus_id),
                    }
                    Some(bus_channels[t].clone())
                }
                None if is_master => {
                    // The engine applies no gain after the terminal bus.
                    if bus.gain_db != 0.0 || bus.output_bus.is_some() {
                        self.report
                            .approximated("channel.terminal_gain", &bus.bus_id);
                    }
                    None
                }
                None => {
                    self.report.approximated("channel.unrouted", &bus.bus_id);
                    Some(master_channel.clone())
                }
            };
            let pan = self.channel_pan(&chain, bus.pan, &bus.bus_id);
            let spec = ChannelSpec {
                track_id: self.ids.next(),
                track_name: bus.bus_id.clone(),
                channel_id: bus_channels[i].clone(),
                content_type: "audio",
                role: if is_master { "master" } else { "submix" },
                destination: if is_master { None } else { destination },
                devices: chain,
                volume_db,
                pan,
                mute: false,
                solo: false,
                part_id: None,
                sends: Vec::new(),
            };
            if is_master {
                master_spec = Some(spec);
            } else {
                channels.push(spec);
            }
        }
        channels.push(master_spec.unwrap_or_else(|| ChannelSpec {
            track_id: self.ids.next(),
            track_name: "master".to_owned(),
            channel_id: master_channel,
            content_type: "audio",
            role: "master",
            destination: None,
            devices: Vec::new(),
            volume_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            part_id: None,
            sends: Vec::new(),
        }));

        // Aux sends: further audio edges from a channel's output into a bus
        // input become post-fader sends, compensated for the channel volume
        // the host applies before the send tap.
        for spec in &mut channels {
            let Some(&out) = spec.devices.last() else {
                continue;
            };
            for (i, edge) in topology.edges.iter().enumerate() {
                if self.mapped_edges[i] || edge.is_sidechain || edge.from != out {
                    continue;
                }
                let Some(bus) = topology.buses.iter().position(|b| b.node_id == edge.to) else {
                    continue;
                };
                if !edge.gain_db.is_finite() || !spec.volume_db.is_finite() {
                    continue;
                }
                self.mapped_edges[i] = true;
                spec.sends
                    .push((bus_channels[bus].clone(), edge.gain_db - spec.volume_db));
            }
        }

        for (i, edge) in topology.edges.iter().enumerate() {
            if !self.mapped_edges[i] {
                let path = format!("{}->{}", self.node_path(edge.from), self.node_path(edge.to));
                let code = if edge.is_sidechain {
                    "edge.sidechain"
                } else {
                    "edge.unmapped"
                };
                self.report.dropped(code, &path);
            }
        }
        channels
    }

    /// Hosts can reuse an extracted preset by filename across separate imports.
    /// Hash the entire member, including the CLAP envelope, and share duplicates.
    fn state_element(&mut self, extension: &str, bytes: Vec<u8>) -> El {
        let path = format!("plugins/{:x}.{extension}", Sha256::digest(&bytes));
        self.states.entry(path.clone()).or_insert(bytes);
        El::new("State").attr("path", path)
    }

    fn device_element(&mut self, node: NodeId, lane: &str) -> Result<Option<El>, InterchangeError> {
        let Some(&instance) = self.devices.get(&node) else {
            self.report
                .dropped("device.missing", &format!("node{}", node.0));
            return Ok(None);
        };
        let path = instance.path.as_str();
        let type_id = instance.spec.type_id.as_str();
        if !self.placed.insert(node) {
            self.report.approximated("device.shared", path);
            return Ok(None);
        }
        if instance.is_external_plugin() {
            return self.external_element(node, instance).map(Some);
        }
        // `Muz2.clap` builds a patch device from the program its state
        // carries, whatever the type id (proven by the full-chain stem null
        // against `mz render` in `muz-clap`).
        if instance.patch.is_none() && !NATIVE_DEVICE_TYPE_IDS.contains(&type_id) {
            self.report.approximated("device.unhosted_kernel", path);
        } else if instance.asset_path.is_some()
            || instance
                .patch
                .as_ref()
                .is_some_and(|p| !p.sample_zones.is_empty())
        {
            self.report.approximated("device.asset_external", path);
        } else if instance.extra.as_deref().is_some_and(carries_kernel_spec) {
            // The `Muz2.clap` state holds the device's parameters, voice
            // mode, patch and asset path, but not the rack branches, kit,
            // zones or procedural impulse response it was built with.
            self.report.approximated("device.unhosted_spec", path);
        } else {
            self.report
                .record("device.muz2_state", path, FidelitySeverity::Exact);
        }
        if instance.param_values.iter().any(|(_, v)| !v.is_finite()) {
            self.report.dropped("device.param_non_finite", path);
        }

        let state = DeviceState::from_instance(instance);
        let is_instrument = matches!(
            instance.spec.category,
            DeviceCategory::Instrument | DeviceCategory::VocalSynth
        );
        let host_spec = state.host_spec(is_instrument);
        let comment = format!("{STATE_COMMENT_PREFIX}{}", state.to_base64()?);
        let device_id = self.ids.next();

        let mut parameters = El::new("Parameters");
        for (index, name, value) in &state.params {
            let xml_id = self.ids.next();
            let key = (node, *index);
            let parameter = if self.automation.contains_key(&key)
                && let Some(spec) = host_spec.params.iter().find(|p| p.index.0 == *index)
            {
                let range = clap_parameter_range(spec, *value);
                let host_glides = matches!(
                    live_param_gesture(Some(spec.scale), spec.index, *value, AUTOMATION_RATE),
                    GestureKind::ParamLinearRamp { .. }
                );
                self.params.insert(
                    key,
                    ParamTarget {
                        xml_id: xml_id.clone(),
                        range,
                        value: *value,
                        lane: lane.to_owned(),
                        host_glides,
                    },
                );
                real_parameter(
                    &xml_id,
                    name,
                    "normalized",
                    normalized(*value, range),
                    0.0,
                    1.0,
                )
            } else {
                let scale = instance
                    .spec
                    .params
                    .iter()
                    .find(|p| p.index.0 == *index)
                    .map(|p| p.scale);
                let (min, max) = scale.map_or((*value, *value), scale_bounds);
                let unit = match scale {
                    Some(ParamScale::LogHz { .. }) => "hertz",
                    Some(ParamScale::Decibel { .. }) => "decibel",
                    _ => "linear",
                };
                real_parameter(
                    &xml_id,
                    name,
                    unit,
                    f64::from(*value),
                    f64::from(min),
                    f64::from(max),
                )
            };
            parameters.push(parameter.attr("parameterID", index));
        }

        let (plugin_id, device_name, role) = if is_instrument {
            (MUZ2_INSTRUMENT_PLUGIN_ID, "Muz2", "instrument")
        } else {
            (MUZ2_FX_PLUGIN_ID, "Muz2 FX", "audioFX")
        };
        let element = El::new("ClapPlugin")
            .attr("id", device_id)
            .attr("name", path)
            .attr("comment", comment)
            .attr("deviceID", plugin_id)
            .attr("deviceName", device_name)
            .attr("deviceRole", role)
            .attr("loaded", true)
            .attr("pluginVersion", APP_VERSION)
            .child(parameters)
            .child(bool_parameter("Enabled", self.ids.next(), "On/Off", true))
            .child(self.state_element(
                "clap-preset",
                clap_preset::encode(plugin_id, &state.to_chunk()?)?,
            ));
        Ok(Some(element))
    }

    /// An external CLAP/VST3 plugin by reference: plugin id (or the bundle
    /// path when no id is known), native parameter values and its saved state.
    fn external_element(
        &mut self,
        node: NodeId,
        instance: &DeviceInstanceSpec,
    ) -> Result<El, InterchangeError> {
        let path = instance.path.as_str();
        let non_empty =
            |s: &Option<String>| s.as_deref().filter(|s| !s.is_empty()).map(str::to_owned);
        let asset = non_empty(&instance.asset_path);
        let bundle = non_empty(&instance.plugin_bundle_id);
        let type_id = instance.spec.type_id.as_str();
        let reference = asset.clone().or_else(|| bundle.clone()).unwrap_or_else(|| {
            type_id
                .strip_prefix("plugin.")
                .unwrap_or(type_id)
                .to_owned()
        });
        // With a path, a separate bundle id selects the plugin inside it.
        let plugin_id = asset
            .as_ref()
            .and_then(|asset| bundle.clone().filter(|b| b != asset));
        let lower = reference.to_ascii_lowercase();
        let is_vst3 = lower.ends_with(".vst3") || type_id.starts_with("vst3");
        let path_like =
            reference.contains(['/', '\\']) || lower.ends_with(".clap") || lower.ends_with(".vst3");
        if plugin_id.is_none() && path_like {
            // The host must resolve the plugin from its bundle.
            self.report
                .approximated("device.external_reference_path", path);
        }
        self.report
            .record("device.external_plugin", path, FidelitySeverity::Exact);
        if !instance.param_values.is_empty() {
            // Engine parameter slots map to native ids only once loaded.
            self.report
                .approximated("device.external_params_unresolved", path);
        }

        let mut parameters = El::new("Parameters");
        let mut state: Option<Vec<u8>> = None;
        if let Some(extra) = &instance.extra {
            for &(id, value) in &extra.clap_param_values {
                parameters.push(
                    real_parameter(
                        &self.ids.next(),
                        &format!("param{id}"),
                        "linear",
                        value,
                        value,
                        value,
                    )
                    .attr("parameterID", id),
                );
            }
            if !extra.plugin_named_params.is_empty() {
                self.report
                    .approximated("device.external_named_params", path);
            }
            if extra.plugin_bend_range.is_some()
                || extra.plugin_keyswitch_mode.is_some()
                || extra.plugin_legato_notes
            {
                self.report
                    .approximated("device.external_host_options", path);
            }
            if let Some(json) = extra
                .plugin_state_nih_json
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                // `nih-plug` CLAP state framing: little-endian u64 length, JSON.
                let mut bytes = (json.len() as u64).to_le_bytes().to_vec();
                bytes.extend_from_slice(json.as_bytes());
                if is_vst3 {
                    self.report
                        .approximated("device.external_state_container", path);
                }
                state = Some(bytes);
            } else if let Some(file) = extra.plugin_state_path.as_deref().filter(|s| !s.is_empty())
            {
                match std::fs::read(file) {
                    Ok(bytes) => {
                        let raw = if is_vst3 {
                            bytes.starts_with(b"VST3")
                        } else {
                            !is_state_container(&bytes)
                        };
                        if !raw {
                            self.report
                                .approximated("device.external_state_container", path);
                        }
                        state = Some(bytes);
                    }
                    Err(_) => self
                        .report
                        .dropped("device.external_state_unreadable", path),
                }
            }
        }

        let mut device_id = plugin_id.as_deref().unwrap_or(&reference).to_owned();
        if !is_vst3 && let Some(bytes) = state.take() {
            state = if bytes.starts_with(clap_preset::MAGIC) {
                match clap_preset::decode(&bytes) {
                    Some((id, _)) if id == device_id || (plugin_id.is_none() && path_like) => {
                        // A bundle path alone did not identify the class.
                        device_id = id.to_owned();
                        Some(bytes)
                    }
                    Some(_) => {
                        self.report
                            .dropped("device.external_state_id_mismatch", path);
                        None
                    }
                    None => {
                        self.report.dropped("device.external_state_malformed", path);
                        None
                    }
                }
            } else {
                Some(clap_preset::encode(&device_id, &bytes)?)
            };
        }
        let device_name = Path::new(&reference)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&reference)
            .to_owned();
        let is_instrument = matches!(
            instance.spec.category,
            DeviceCategory::Instrument | DeviceCategory::VocalSynth
        ) || self
            .topology
            .tracks
            .iter()
            .any(|t| t.instrument_node == Some(node));
        let role = if is_instrument {
            "instrument"
        } else {
            "audioFX"
        };
        let mut element = El::new(if is_vst3 { "Vst3Plugin" } else { "ClapPlugin" })
            .attr("id", self.ids.next())
            .attr("name", path)
            .attr("deviceID", device_id)
            .attr("deviceName", device_name)
            .attr("deviceRole", role)
            .attr("loaded", true)
            .child(parameters)
            .child(bool_parameter("Enabled", self.ids.next(), "On/Off", true));
        if let Some(bytes) = state {
            let ext = if is_vst3 { "vstpreset" } else { "clap-preset" };
            element.push(self.state_element(ext, bytes));
        }
        Ok(element)
    }

    fn track_element(&mut self, spec: &ChannelSpec) -> Result<El, InterchangeError> {
        let mut devices = El::new("Devices");
        for &node in &spec.devices {
            if let Some(element) = self.device_element(node, &spec.track_id)? {
                devices.push(element);
            }
        }
        let mut channel = El::new("Channel")
            .attr("id", &spec.channel_id)
            .attr("role", spec.role)
            .attr("audioChannels", 2)
            .attr("solo", spec.solo);
        if let Some(destination) = &spec.destination {
            channel = channel.attr("destination", destination);
        }
        let mute = bool_parameter("Mute", self.ids.next(), "Mute", spec.mute);
        let pan = real_parameter(
            &self.ids.next(),
            "Pan",
            "normalized",
            f64::from((finite_or_zero(spec.pan).clamp(-1.0, 1.0) + 1.0) * 0.5),
            0.0,
            1.0,
        )
        .tag("Pan");
        let volume = real_parameter(
            &self.ids.next(),
            "Volume",
            "decibel",
            f64::from(finite_or_zero(spec.volume_db)),
            -96.0,
            24.0,
        )
        .tag("Volume");
        channel = channel.child(devices).child(mute).child(pan).child(volume);
        if !spec.sends.is_empty() {
            let mut sends = El::new("Sends");
            for (destination, volume_db) in &spec.sends {
                let volume = real_parameter(
                    &self.ids.next(),
                    "Volume",
                    "decibel",
                    f64::from(*volume_db),
                    -96.0,
                    24.0,
                )
                .tag("Volume");
                sends.push(
                    El::new("Send")
                        .attr("id", self.ids.next())
                        .attr("destination", destination)
                        .attr("type", "post")
                        .child(volume)
                        .child(bool_parameter("Enable", self.ids.next(), "Enable", true)),
                );
            }
            channel.push(sends);
        }
        Ok(El::new("Track")
            .attr("id", &spec.track_id)
            .attr("name", &spec.track_name)
            .attr("contentType", spec.content_type)
            .attr("loaded", true)
            .child(channel))
    }

    /// The clip content of one part: its notes (with per-note pitch, gain and
    /// expression timelines) and its controller and pitch-bend gestures.
    fn clip_content(
        &mut self,
        timeline: &PartTimeline<'_>,
        part_id: &str,
        target: ClipTarget,
    ) -> El {
        let notes = self.note_elements(timeline, part_id, target);
        let gestures = self.gesture_lanes(timeline, part_id, target);
        if gestures.is_empty() {
            return notes;
        }
        let mut lanes = El::new("Lanes").attr("id", self.ids.next());
        lanes.push(notes);
        lanes.children.extend(gestures);
        lanes
    }

    fn note_elements(
        &mut self,
        timeline: &PartTimeline<'_>,
        part_id: &str,
        target: ClipTarget,
    ) -> El {
        let spine = &self.topology.spine;
        let mut list = El::new("Notes").attr("id", self.ids.next());
        for note in &timeline.notes {
            let start = note.start();
            let first = note.segments[0];
            let rounded = first.pitch_midi.round();
            let key = rounded.clamp(0.0, 127.0);
            if key != rounded {
                self.report.approximated("note.pitch_out_of_range", part_id);
            }
            if note
                .segments
                .iter()
                .any(|s| !(0.0..=1.0).contains(&s.velocity))
            {
                self.report
                    .approximated("note.velocity_out_of_range", part_id);
            }
            self.content_end = self.content_end.max(note.end());
            let mut element = El::new("Note")
                .attr("time", beats(start))
                .attr("duration", beats(ScoreTick(note.end().0 - start.0)))
                .attr("channel", 0)
                .attr("key", key as u8)
                .attr("vel", finite_or_zero(first.velocity).clamp(0.0, 1.0));

            // `(DAWProject expression, unit, owning lane, points)`.
            let mut expressions: Vec<(&'static str, &'static str, Option<&str>, Vec<El>)> =
                Vec::new();
            if note.segments.len() > 1 || first.pitch_midi != key {
                expressions.push(("transpose", "semitones", None, pitch_curve(note, key)));
                // `Muz2.clap` turns each tuning value into an instant glide,
                // or into the tuning lane of a device that consumes one. The
                // renderer starts a note on its exact pitch and glides over
                // time, so only instant changes from a whole key are exact.
                let glides = note.segments[1..].iter().any(|s| s.glide_end > s.onset);
                if target.native() && (target.tuning_lane || glides || first.pitch_midi != key) {
                    self.report.approximated("note.glide_mapped", part_id);
                }
            }
            if note.segments.iter().any(|s| s.velocity != first.velocity) {
                self.report.approximated("note.tie_velocity_gain", part_id);
                let base = f64::from(first.velocity.max(f32::MIN_POSITIVE));
                let gain = note
                    .segments
                    .iter()
                    .map(|s| {
                        real_point(
                            beats(ScoreTick(s.onset.0 - start.0)),
                            f64::from(s.velocity) / base,
                            "hold",
                        )
                    })
                    .collect();
                expressions.push(("gain", "linear", None, gain));
            }

            // Per-note expression lanes, segment by segment; each curve stops
            // where the next tone takes over the voice, as in the renderer.
            for (index, segment) in note.segments.iter().enumerate() {
                let Some(meta) = timeline.tone_meta.get(&segment.tone_id) else {
                    continue;
                };
                let next_onset = note.segments.get(index + 1).map(|s| s.onset);
                let duration_s = (segment.release_s.0 - segment.onset_s.0).max(0.0);
                for (lane, curve) in &meta.express {
                    let Some(slot) = expression_lane_slot(lane) else {
                        // The renderer ignores lanes it does not know.
                        continue;
                    };
                    let Some((expression, unit)) = dawproject_expression(lane) else {
                        self.report.dropped("note.expression_unmapped", part_id);
                        continue;
                    };
                    if target.native() {
                        match expression {
                            // A device without a tuning lane ignores it in the
                            // renderer; `Muz2.clap` would glide the note.
                            "transpose" if !target.tuning_lane => continue,
                            // `level` shares the gain timeline with `volume`,
                            // which is the lane `Muz2.clap` feeds from it.
                            "gain" if lane != "volume" => {
                                self.report.approximated("note.expression_mapped", part_id);
                            }
                            _ => {}
                        }
                    }
                    let pan = expression == "pan";
                    let piecewise = matches!(curve, ExpressCurve::Piecewise(_));
                    let samples: Vec<(f32, f32)> = match curve {
                        ExpressCurve::Scalar(v) => vec![(0.0, *v)],
                        ExpressCurve::Piecewise(points) if points.is_empty() => continue,
                        ExpressCurve::Piecewise(points) => {
                            let mut samples = Vec::with_capacity(points.len() + 1);
                            if points[0].0 > 0.0 {
                                samples.push((0.0, points[0].1));
                            }
                            samples.extend(points.iter().map(|&(t, v)| (t.clamp(0.0, 1.0), v)));
                            samples
                        }
                    };
                    if target.consumes(slot) && samples.windows(2).any(|w| w[0].1 != w[1].1) {
                        // The renderer steps a curve every 15 ms or so; a host
                        // ramps between the points, so the device hears other
                        // values.
                        self.report.approximated("note.expression_ramped", part_id);
                    }
                    let mut points = Vec::with_capacity(samples.len());
                    for (i, &(t, value)) in samples.iter().enumerate() {
                        let tick = if t == 0.0 {
                            segment.onset
                        } else {
                            let at = Seconds(segment.onset_s.0 + duration_s * f64::from(t));
                            tick_at_seconds(spine, at)
                        };
                        if next_onset.is_some_and(|next| tick >= next) {
                            break;
                        }
                        let ramps = piecewise && i + 1 < samples.len();
                        let mut value = f64::from(value);
                        if pan {
                            // The lane runs from -1 to 1; DAWProject and CLAP
                            // pan from 0 to 1, centred on 0.5.
                            if !(-1.0..=1.0).contains(&value) {
                                self.report.approximated("note.pan_out_of_range", part_id);
                            }
                            let centred = if value.is_finite() { value } else { 0.0 };
                            value = (centred.clamp(-1.0, 1.0) + 1.0) / 2.0;
                        }
                        points.push(real_point(
                            beats(ScoreTick(tick.0 - start.0)),
                            value,
                            if ramps { "linear" } else { "hold" },
                        ));
                    }
                    match expressions.iter_mut().find(|e| e.0 == expression) {
                        Some(existing) if existing.2 == Some(lane.as_str()) => {
                            existing.3.extend(points)
                        }
                        Some(_) => {
                            // A glide, tie gain or other lane owns this timeline.
                            self.report
                                .approximated("note.expression_conflict", part_id);
                        }
                        None => expressions.push((expression, unit, Some(lane.as_str()), points)),
                    }
                }
            }

            let mut timelines: Vec<El> = expressions
                .into_iter()
                .map(|(target, unit, _, points)| self.expression(target, unit, points))
                .collect();
            // `<Note>` admits a single child timeline.
            if timelines.len() > 1 {
                let mut lanes = El::new("Lanes").attr("id", self.ids.next());
                lanes.children = std::mem::take(&mut timelines);
                element.push(lanes);
            } else {
                element.children = timelines;
            }
            list.push(element);
        }
        list
    }

    /// Controller and pitch-bend gestures as channel expression timelines.
    /// A host delivers them as MIDI, so for a native device hosted in
    /// `Muz2.clap` a controller value between 7-bit steps, a controller that
    /// carries `Muz2.clap`'s RPN protocol and a bend beyond its default
    /// pitch-wheel range are reported. An external plugin receives them as the
    /// renderer sends them.
    fn gesture_lanes(
        &mut self,
        timeline: &PartTimeline<'_>,
        part_id: &str,
        target: ClipTarget,
    ) -> Vec<El> {
        // `(controller, or None for pitch bend) -> points`.
        let mut lanes: BTreeMap<Option<u8>, Vec<El>> = BTreeMap::new();
        for gesture in &timeline.gestures {
            let (lane, value) = match gesture.kind {
                GestureKind::ControlChange { cc, value } => {
                    if cc > 127 {
                        self.report.dropped("gesture.cc_invalid", part_id);
                        continue;
                    }
                    if !(0.0..=1.0).contains(&value) {
                        self.report.approximated("gesture.cc_out_of_range", part_id);
                    }
                    let value = finite_or_zero(value).clamp(0.0, 1.0);
                    if target.native() {
                        if MUZ2_RESERVED_CONTROLLERS.contains(&cc) {
                            self.report.approximated("gesture.cc_reserved", part_id);
                        }
                        // A host sends the nearest 7-bit step, which
                        // `Muz2.clap` reads back as `step / 127`.
                        let step = (f64::from(value) * 127.0).round();
                        if (step / 127.0) as f32 != value {
                            self.report.approximated("gesture.cc_quantized", part_id);
                        }
                    }
                    (Some(cc), value)
                }
                GestureKind::PitchBend { semitones } => {
                    if !semitones.is_finite() {
                        self.report.dropped("gesture.pitch_bend_invalid", part_id);
                        continue;
                    }
                    if target.native() && semitones.abs() > MUZ2_PITCH_BEND_RANGE_SEMITONES {
                        self.report
                            .approximated("gesture.pitch_bend_out_of_range", part_id);
                    }
                    (None, semitones)
                }
                GestureKind::Keyswitch { .. } => {
                    // No DAWProject element switches articulation without a note.
                    self.report.dropped("gesture.keyswitch", part_id);
                    continue;
                }
                _ => {
                    self.report.dropped("gesture.unsupported", part_id);
                    continue;
                }
            };
            self.content_end = self.content_end.max(gesture.at);
            lanes.entry(lane).or_default().push(real_point(
                beats(gesture.at),
                f64::from(value),
                "hold",
            ));
        }
        lanes
            .into_iter()
            .map(|(lane, points)| {
                let (target, unit) = match lane {
                    Some(cc) => (
                        El::new("Target")
                            .attr("expression", "channelController")
                            .attr("channel", 0)
                            .attr("controller", cc),
                        "normalized",
                    ),
                    None => (
                        El::new("Target")
                            .attr("expression", "pitchBend")
                            .attr("channel", 0),
                        "semitones",
                    ),
                };
                let mut element = El::new("Points")
                    .attr("id", self.ids.next())
                    .attr("unit", unit)
                    .child(target);
                element.children.extend(points);
                element
            })
            .collect()
    }

    fn expression(&mut self, target: &str, unit: &str, points: Vec<El>) -> El {
        let mut element = El::new("Points")
            .attr("id", self.ids.next())
            .attr("unit", unit)
            .child(El::new("Target").attr("expression", target));
        element.children.extend(points);
        element
    }

    /// Parameter automation as the renderer plays it: the breakpoint stream is
    /// produced by the engine's own lowering (holds, linear ramps, smoothstep
    /// subdivisions, multi-point waypoints) and written back on the timeline,
    /// keeping exact score positions for every written breakpoint.
    fn automation_lanes(&mut self) -> BTreeMap<String, Vec<El>> {
        let topology = self.topology;
        let spine = &topology.spine;
        let rate = f64::from(AUTOMATION_RATE);
        let frame_of = |tick: ScoreTick| (spine.ticks_to_seconds(tick).0 * rate).round() as u64;
        let mut lanes: BTreeMap<String, Vec<El>> = BTreeMap::new();
        for (key, mut segments) in std::mem::take(&mut self.automation) {
            let path = segments[0].node_path.clone();
            let Some(ParamTarget {
                xml_id,
                range,
                value: initial,
                lane,
                host_glides,
            }) = self.params.remove(&key)
            else {
                self.report.dropped("automation.unmapped_param", &path);
                continue;
            };
            segments.sort_by_key(|a| a.span.start);
            let mut valid: Vec<AutomationSegment> = Vec::new();
            let mut previous_end = ScoreTick(i64::MIN);
            for a in segments {
                if !a.from_value.is_finite()
                    || !a.to_value.is_finite()
                    || a.waypoints.iter().any(|w| !w.1.is_finite())
                {
                    self.report.dropped("automation.non_finite", &path);
                    continue;
                }
                if a.span.start < previous_end {
                    self.report.approximated("automation.overlap", &path);
                }
                previous_end = previous_end.max(a.span.end);
                valid.push(a.clone());
            }
            if valid.is_empty() {
                continue;
            }

            let mut exact: BTreeMap<u64, ScoreTick> = BTreeMap::new();
            for a in &valid {
                for tick in [a.span.start, a.span.end]
                    .into_iter()
                    .chain(a.waypoints.iter().map(|w| w.0))
                {
                    exact.entry(frame_of(tick)).or_insert(tick);
                }
            }
            let events =
                lower_to_gestures(&[], &[], &valid, None, spine, AUTOMATION_RATE, 0, u32::MAX);
            // `(frame, value, ramps to the next point)`.
            let mut breakpoints: Vec<(u64, f32, bool)> = Vec::new();
            if events.first().is_some_and(|e| e.sample_offset > 0) {
                breakpoints.push((0, initial, false));
            }
            for event in &events {
                let frame = u64::from(event.sample_offset);
                match event.kind {
                    GestureKind::ParamSet { value, .. } => {
                        // A set inside a pending ramp interrupts it.
                        while breakpoints.last().is_some_and(|p| p.0 > frame) {
                            breakpoints.pop();
                        }
                        match breakpoints.last_mut() {
                            Some(last) if last.0 == frame => *last = (frame, value, false),
                            _ => breakpoints.push((frame, value, false)),
                        }
                    }
                    GestureKind::ParamLinearRamp {
                        target,
                        duration_frames,
                        ..
                    } => {
                        if let Some(last) = breakpoints.last_mut() {
                            last.2 = true;
                        }
                        breakpoints.push((frame + u64::from(duration_frames), target, false));
                    }
                    _ => {}
                }
            }

            // The host sends each automated value as a parameter change, which
            // `Muz2.clap` glides (the live policy) where the render applies
            // automation exactly. Only a lane that holds the exported state's
            // value throughout arrives as it is: a host plays from wherever the
            // plugin's stream already is, so even a first value that differs
            // from the state glides there.
            if host_glides
                && breakpoints
                    .iter()
                    .scan(initial, |previous, p| {
                        Some(std::mem::replace(previous, p.1) != p.1)
                    })
                    .any(|changed| changed)
            {
                self.report.approximated("automation.host_smoothed", &path);
            }
            if breakpoints
                .iter()
                .any(|p| !(range.0..=range.1).contains(&f64::from(p.1)))
            {
                self.report.approximated("automation.out_of_range", &path);
            }
            let mut points = El::new("Points")
                .attr("id", self.ids.next())
                .attr("unit", "normalized")
                .child(El::new("Target").attr("parameter", &xml_id));
            for (frame, value, ramps) in breakpoints {
                let tick = exact
                    .get(&frame)
                    .copied()
                    .unwrap_or_else(|| tick_at_seconds(spine, Seconds(frame as f64 / rate)));
                points.push(real_point(
                    beats(tick),
                    normalized(value, range),
                    if ramps { "linear" } else { "hold" },
                ));
            }
            lanes.entry(lane).or_default().push(points);
        }
        lanes
    }

    /// Returns `(transport, markers, tempo automation, time signature automation)`.
    fn transport(&mut self) -> (El, Option<El>, El, El) {
        let spine = &self.topology.spine;
        let tempo_id = self.ids.next();
        let signature_id = self.ids.next();
        let mut tempo = El::new("TempoAutomation")
            .attr("id", self.ids.next())
            .attr("unit", "bpm")
            .child(El::new("Target").attr("parameter", &tempo_id));
        let mut signatures = El::new("TimeSignatureAutomation")
            .attr("id", self.ids.next())
            .child(El::new("Target").attr("parameter", &signature_id));
        let mut markers = El::new("Markers").attr("id", self.ids.next());

        let mut initial_bpm = None;
        let mut initial_meter = None;
        let mut meter_now = None;
        for section in &spine.sections {
            let (start, end) = (beats(section.span.start), beats(section.span.end));
            markers.push(
                El::new("Marker")
                    .attr("time", start)
                    .attr("name", &section.id),
            );
            match &section.tempo {
                TempoCurve::ConstantBpm(bpm) => {
                    if bpm.is_finite() && *bpm > 0.0 {
                        initial_bpm.get_or_insert(*bpm);
                        tempo.push(real_point(start, *bpm, "hold"));
                    } else {
                        self.report.dropped("transport.tempo_invalid", &section.id);
                    }
                }
                TempoCurve::LinearRamp { start_bpm, end_bpm } => {
                    if [start_bpm, end_bpm]
                        .iter()
                        .all(|b| b.is_finite() && **b > 0.0)
                    {
                        initial_bpm.get_or_insert(*start_bpm);
                        if start_bpm == end_bpm {
                            tempo.push(real_point(start, *start_bpm, "hold"));
                        } else {
                            // Host ramp integration differs from the engine's tempo map.
                            self.report
                                .approximated("transport.tempo_ramp", &section.id);
                            tempo.push(real_point(start, *start_bpm, "linear"));
                            tempo.push(real_point(end, *end_bpm, "hold"));
                        }
                    } else {
                        self.report.dropped("transport.tempo_invalid", &section.id);
                    }
                }
                TempoCurve::PiecewisePoints(pts) => {
                    if pts.is_empty() || !pts.iter().all(|(_, b, _)| b.is_finite() && *b > 0.0) {
                        self.report.dropped("transport.tempo_invalid", &section.id);
                    } else {
                        initial_bpm.get_or_insert(pts[0].1);
                        if pts.iter().any(|(_, _, smooth)| *smooth) {
                            self.report
                                .approximated("transport.tempo_ramp", &section.id);
                        }
                        for &(tick, bpm, smooth) in pts {
                            let interp = if smooth { "linear" } else { "hold" };
                            tempo.push(real_point(beats(tick), bpm, interp));
                        }
                    }
                }
            }
            initial_meter.get_or_insert(section.meter);
            if meter_now != Some(section.meter) {
                meter_now = Some(section.meter);
                signatures.push(
                    El::new("TimeSignaturePoint")
                        .attr("time", start)
                        .attr("numerator", section.meter.beats)
                        .attr("denominator", section.meter.unit),
                );
            }
        }
        for ((section, part), scope) in &spine.part_overrides {
            if scope.local_meter.is_some() {
                self.report
                    .approximated("transport.local_meter", &format!("{section}/{part}"));
            }
        }

        let bpm = initial_bpm.unwrap_or(120.0);
        let meter = initial_meter.unwrap_or(Meter { beats: 4, unit: 4 });
        let transport = El::new("Transport")
            .child(real_parameter(&tempo_id, "Tempo", "bpm", bpm, 20.0, 666.0).tag("Tempo"))
            .child(
                El::new("TimeSignature")
                    .attr("id", &signature_id)
                    .attr("numerator", meter.beats)
                    .attr("denominator", meter.unit),
            );
        let markers = (!spine.sections.is_empty()).then_some(markers);
        (transport, markers, tempo, signatures)
    }

    /// Timeline position of an absolute time, extrapolating past the form end.
    fn beats_at_seconds(&self, seconds: f64) -> f64 {
        beats(tick_at_seconds(&self.topology.spine, Seconds(seconds)))
    }
}

/// DAWProject per-note expression for an engine lane, matching the CLAP note
/// expression each lane lowers to for plugins (`level` drives CLAP volume, as
/// `volume` does); `None` where DAWProject has no equivalent (`expression`,
/// `vibrato`).
fn dawproject_expression(lane: &str) -> Option<(&'static str, &'static str)> {
    match lane {
        "volume" | "level" => Some(("gain", "linear")),
        "pan" => Some(("pan", "normalized")),
        "tuning" | "pitch" => Some(("transpose", "semitones")),
        "brightness" | "timbre" => Some(("timbre", "normalized")),
        "pressure" | "aftertouch" => Some(("pressure", "normalized")),
        _ => None,
    }
}

/// What plays a clip: a native device hosted in `Muz2.clap`, which turns
/// what the host sends back into engine gestures, or an external plugin (or
/// nothing), which receives notes, expression and controllers from the host
/// as the renderer sends them.
#[derive(Clone, Copy)]
struct ClipTarget {
    muz2: bool,
    /// The native device reads CLAP tuning as its `tuning` lane.
    tuning_lane: bool,
    /// Bit `n` set: the native device responds to expression lane `n`.
    lanes: u8,
}

impl ClipTarget {
    fn of(instrument: Option<&DeviceInstanceSpec>) -> Self {
        let native = instrument.filter(|d| !d.is_external_plugin());
        Self {
            muz2: native.is_some(),
            tuning_lane: native
                .is_some_and(|d| muz2_tuning_is_lane(&d.spec.type_id, d.patch.as_ref())),
            lanes: native.map_or(0, |d| {
                let mask = |lanes: &[u16]| {
                    lanes
                        .iter()
                        .filter(|&&lane| lane < 8)
                        .fold(0, |mask, &lane| mask | 1 << lane)
                };
                match &d.patch {
                    Some(program) => mask(&muz_kernels::patch_expression_lanes(program)),
                    // A type the catalogue does not list may read any lane.
                    None => muz_kernels::consumed_expression_lanes(&d.spec.type_id)
                        .map_or(u8::MAX, mask),
                }
            }),
        }
    }

    fn native(self) -> bool {
        self.muz2
    }

    /// The native device responds to expression lane `slot`.
    fn consumes(self, slot: u16) -> bool {
        self.muz2 && slot < 8 && self.lanes & (1 << slot) != 0
    }
}

/// Whether `extra` holds data a built-in kernel is built from, which the
/// `Muz2.clap` device state does not carry.
fn carries_kernel_spec(extra: &DeviceExtraSpec) -> bool {
    !extra.zones.is_empty()
        || extra.procedural_ir.is_some()
        || extra.sfz_options.is_some()
        || extra.rack.is_some()
        || extra.kit.is_some()
}

/// A state file wrapped in one of mz's own containers (the `MZV3` frame or
/// the JSON base64 envelope) rather than the plugin's raw bytes.
fn is_state_container(bytes: &[u8]) -> bool {
    const ENVELOPE_KEYS: [&str; 9] = [
        "format",
        "version",
        "plugin_id",
        "class",
        "component",
        "controller",
        "state",
        "state_base64",
        "controller_base64",
    ];
    if bytes.starts_with(b"MZV3") {
        return true;
    }
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(serde_json::Value::Object(map)) => {
            !map.is_empty() && map.keys().all(|k| ENVELOPE_KEYS.contains(&k.as_str()))
        }
        _ => false,
    }
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

/// Per-note pitch relative to `key`: holds, with linear ramps across tie glides.
fn pitch_curve(note: &PerformedNote, key: f64) -> Vec<El> {
    let start = note.start().0;
    let rel = |tick: i64| beats(ScoreTick(tick - start));
    // `(time, offset, ramps to the following point)`.
    let first = note.segments[0].pitch_midi - key;
    let mut points: Vec<(i64, f64, bool)> = vec![(start, first, false)];
    // The glide most recently started: `(from time, from, to time, to)`.
    let mut glide = (start, first, start, first);
    for segment in &note.segments[1..] {
        let target = segment.pitch_midi - key;
        let (onset, end) = (segment.onset.0, segment.glide_end.0);
        let (from_time, from, to_time, to) = glide;
        let interrupted = onset < to_time;
        let current = if interrupted {
            // Replace the unreached endpoint with the position at `onset`.
            points.pop();
            from + (to - from) * (onset - from_time) as f64 / (to_time - from_time) as f64
        } else {
            to
        };
        let glides = end > onset;
        if interrupted || glides {
            points.push((onset, current, glides));
        }
        if glides {
            points.push((end, target, false));
        } else {
            points.push((onset, target, false));
        }
        glide = (onset, current, end.max(onset), target);
    }
    points
        .into_iter()
        .map(|(time, value, ramp)| {
            real_point(rel(time), value, if ramp { "linear" } else { "hold" })
        })
        .collect()
}

// ----------------------------------------------------------------------------
// Export
// ----------------------------------------------------------------------------

struct Bundle<'a> {
    metadata_xml: String,
    project_xml: String,
    states: BTreeMap<String, Vec<u8>>,
    stems: Vec<(String, &'a str)>,
    report: FidelityReport,
}

fn stem_file_name(track_id: &str, used: &mut BTreeSet<String>) -> String {
    let safe: String = track_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '#') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut path = format!("audio/{safe}.wav");
    let mut n = 1;
    // Case-insensitive uniqueness keeps extraction safe on every filesystem.
    while !used.insert(path.to_ascii_lowercase()) {
        n += 1;
        path = format!("audio/{safe}-{n}.wav");
    }
    path
}

fn build<'a>(
    plan: &muz_perform::PerformancePlan<'_>,
    audio_stems: &'a Stems,
) -> Result<Bundle<'a>, InterchangeError> {
    let topology = plan.topology();
    let parts = &plan.workspace().parts;
    let mut builder = Builder::new(topology);
    let channels = builder.plan_channels();

    let mut structure = El::new("Structure");
    for spec in &channels {
        let element = builder.track_element(spec)?;
        structure.push(element);
    }
    for device in &topology.devices {
        if !builder.placed.contains(&device.node_id)
            && !channels.iter().any(|c| c.devices.contains(&device.node_id))
        {
            builder.report.dropped("device.unrouted", &device.path);
        }
    }

    // Notes per track.
    let mut track_notes: BTreeMap<&str, El> = BTreeMap::new();
    let mut bound: BTreeSet<&str> = BTreeSet::new();
    for spec in &channels {
        let Some(part_id) = &spec.part_id else {
            continue;
        };
        let Some(part) = parts.get(part_id) else {
            builder
                .report
                .dropped("track.part_missing", &spec.track_name);
            continue;
        };
        bound.insert(part_id);
        if !part.score.syllables.is_empty() {
            builder.report.dropped("note.lyrics", part_id);
        }
        let timeline = perform_part(plan, part_id)?;
        if !timeline.notes.is_empty() || !timeline.gestures.is_empty() {
            let instrument = spec.devices.first().and_then(|n| builder.devices.get(n));
            let target = ClipTarget::of(instrument.copied());
            let element = builder.clip_content(&timeline, part_id, target);
            track_notes.insert(&spec.track_id, element);
        }
    }
    for (part_id, part) in parts {
        if !bound.contains(part_id.as_str()) && !part.score.events.is_empty() {
            builder.report.dropped("part.unbound", part_id);
        }
    }

    let mut automation = builder.automation_lanes();
    let (transport, markers, tempo, signatures) = builder.transport();

    let mut root_lanes = El::new("Lanes")
        .attr("id", builder.ids.next())
        .attr("timeUnit", "beats");
    let length = beats(builder.content_end);
    for spec in &channels {
        let notes = track_notes.remove(spec.track_id.as_str());
        let points = automation.remove(&spec.track_id).unwrap_or_default();
        if notes.is_none() && points.is_empty() {
            continue;
        }
        let mut lanes = El::new("Lanes")
            .attr("id", builder.ids.next())
            .attr("track", &spec.track_id);
        if let Some(notes) = notes {
            let clip = El::new("Clip")
                .attr("time", 0)
                .attr("duration", length)
                .attr("playStart", 0)
                .child(notes);
            lanes.push(El::new("Clips").attr("id", builder.ids.next()).child(clip));
        }
        lanes.children.extend(points);
        root_lanes.push(lanes);
    }

    // Rendered stems ride along on muted audio tracks so they never double the
    // live instruments.
    let master_channel = channels[channels.len() - 1].channel_id.clone();
    let mut used = BTreeSet::new();
    let mut stems = Vec::new();
    for (track_id, (rate, left, right)) in audio_stems {
        let data_bytes = (left.len() as u64).saturating_mul(8);
        if *rate == 0
            || *rate > u32::MAX / 8
            || left.len() != right.len()
            || data_bytes > u64::from(u32::MAX) - 128
        {
            return Err(InterchangeError::InvalidStem {
                track_id: track_id.clone(),
            });
        }
        let file = stem_file_name(track_id, &mut used);
        let seconds = left.len() as f64 / f64::from(*rate);
        let xml_track = builder.ids.next();
        let channel = El::new("Channel")
            .attr("id", builder.ids.next())
            .attr("role", "regular")
            .attr("audioChannels", 2)
            .attr("solo", false)
            .attr("destination", &master_channel)
            .child(bool_parameter("Mute", builder.ids.next(), "Mute", true));
        // The master track stays last.
        let position = structure.children.len() - 1;
        structure.children.insert(
            position,
            El::new("Track")
                .attr("id", &xml_track)
                .attr("name", format!("{track_id}.stem"))
                .attr("contentType", "audio")
                .attr("loaded", true)
                .child(channel),
        );
        let audio = El::new("Audio")
            .attr("id", builder.ids.next())
            .attr("timeUnit", "seconds")
            .attr("channels", 2)
            .attr("sampleRate", rate)
            .attr("duration", seconds)
            .child(El::new("File").attr("path", &file));
        let clip = El::new("Clip")
            .attr("time", 0)
            .attr("duration", builder.beats_at_seconds(seconds))
            .attr("contentTimeUnit", "seconds")
            .attr("playStart", 0)
            .child(audio);
        root_lanes.push(
            El::new("Lanes")
                .attr("id", builder.ids.next())
                .attr("track", &xml_track)
                .child(El::new("Clips").attr("id", builder.ids.next()).child(clip)),
        );
        stems.push((file, track_id.as_str()));
    }

    let mut arrangement = El::new("Arrangement")
        .attr("id", builder.ids.next())
        .child(root_lanes);
    if let Some(markers) = markers {
        arrangement.push(markers);
    }
    arrangement.push(tempo);
    arrangement.push(signatures);

    let application = || {
        El::new("Application")
            .attr("name", APP_NAME)
            .attr("version", APP_VERSION)
    };
    let project = El::new("Project")
        .attr("version", "1.0")
        .child(application())
        .child(transport)
        .child(structure)
        .child(arrangement);
    let metadata = El::new("MetaData")
        .child(El::new("Title").text(&topology.piece_name))
        .child(application());

    Ok(Bundle {
        metadata_xml: metadata.document(),
        project_xml: project.document(),
        states: builder.states,
        stems,
        report: builder.report,
    })
}

fn stem_wav(rate: u32, left: &[f32], right: &[f32]) -> Result<Vec<u8>, InterchangeError> {
    let mut bytes = Cursor::new(Vec::with_capacity(left.len() * 8 + 128));
    let mut writer = hound::WavWriter::new(
        &mut bytes,
        hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )?;
    for (&l, &r) in left.iter().zip(right) {
        writer.write_sample(l)?;
        writer.write_sample(r)?;
    }
    writer.finalize()?;
    Ok(bytes.into_inner())
}

/// Exports the performed session as a `.dawproject` archive. With
/// `options.strict`, any non-`Exact` fidelity record rejects the export before
/// anything is written.
pub fn export_dawproject(
    plan: &muz_perform::PerformancePlan<'_>,
    options: &DawProjectOptions<'_>,
    out_zip_path: &Path,
) -> Result<FidelityReport, InterchangeError> {
    let no_stems = AudioStems::new();
    let audio_stems = options.audio_stems.unwrap_or(&no_stems);
    let bundle = build(plan, audio_stems)?;
    if options.strict && !bundle.report.passes_strict() {
        return Err(InterchangeError::StrictFidelityRejected(bundle.report));
    }
    write_atomic(out_zip_path, |file| {
        // Default options carry a fixed timestamp, so output is reproducible.
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let mut zip = ZipWriter::new(file);
        zip.start_file("metadata.xml", deflated)?;
        zip.write_all(bundle.metadata_xml.as_bytes())?;
        zip.start_file("project.xml", deflated)?;
        zip.write_all(bundle.project_xml.as_bytes())?;
        for (path, chunk) in &bundle.states {
            zip.start_file(path.as_str(), deflated)?;
            zip.write_all(chunk)?;
        }
        for (path, track_id) in &bundle.stems {
            let (rate, left, right) = &audio_stems[*track_id];
            let wav = stem_wav(*rate, left, right)?;
            let options = deflated.large_file(wav.len() as u64 >= u64::from(u32::MAX));
            zip.start_file(path.as_str(), options)?;
            zip.write_all(&wav)?;
        }
        zip.finish()?;
        Ok(())
    })?;
    Ok(bundle.report)
}
