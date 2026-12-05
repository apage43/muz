//! `.dawproject` bundle exporter. Native devices travel as `Muz2.clap`
//! instances: `<State>` references the binary `DeviceState` chunk the plugin
//! loads, and the element's `comment` carries the same chunk as base64.

use crate::{
    DeviceState, FidelityReport, InterchangeError, MUZ2_FX_PLUGIN_ID, MUZ2_INSTRUMENT_PLUGIN_ID,
    NATIVE_DEVICE_TYPE_IDS,
    notes::{PerformedNote, perform_part},
    write_atomic,
};
use muz_perform::seconds_to_tick;
use muz_score::PartScore;
use muz_types::{
    AutomationSegment, CANONICAL_PPQ, DeviceCategory, DeviceInstanceSpec, FidelitySeverity, Meter,
    NodeId, ParamScale, ScoreTick, Seconds, SessionTopology, TempoCurve,
};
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
type Stems = BTreeMap<String, (u32, Vec<f32>, Vec<f32>)>;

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

/// `(unit, min, max)` of a device parameter scale.
fn scale_range(scale: ParamScale) -> (&'static str, f32, f32) {
    match scale {
        ParamScale::Linear { min, max } => ("linear", min, max),
        ParamScale::LogHz { min_hz, max_hz } => ("hertz", min_hz, max_hz),
        ParamScale::Decibel { min_db, max_db } => ("decibel", min_db, max_db),
        ParamScale::Stepped { steps } => ("linear", 0.0, f32::from(steps.saturating_sub(1))),
        ParamScale::Boolean => ("linear", 0.0, 1.0),
    }
}

// ----------------------------------------------------------------------------
// Builder
// ----------------------------------------------------------------------------

struct ParamTarget {
    xml_id: String,
    unit: &'static str,
    value: f32,
    lane: String,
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
}

struct Builder<'a> {
    topology: &'a SessionTopology,
    report: FidelityReport,
    ids: Ids,
    devices: BTreeMap<NodeId, &'a DeviceInstanceSpec>,
    mapped_edges: Vec<bool>,
    placed: BTreeSet<NodeId>,
    params: BTreeMap<(NodeId, u16), ParamTarget>,
    /// `(zip path, DeviceState chunk)`.
    states: Vec<(String, Vec<u8>)>,
    /// Latest sounding position across every exported note.
    content_end: ScoreTick,
}

impl<'a> Builder<'a> {
    fn new(topology: &'a SessionTopology) -> Self {
        Self {
            topology,
            report: FidelityReport::default(),
            ids: Ids::default(),
            devices: topology.devices.iter().map(|d| (d.node_id, d)).collect(),
            mapped_edges: vec![false; topology.edges.len()],
            placed: BTreeSet::new(),
            params: BTreeMap::new(),
            states: Vec::new(),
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
            if track.pan != 0.0 {
                self.report.approximated("channel.pan_law", &track.track_id);
            }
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
                pan: track.pan,
                mute: track.mute,
                solo: track.solo,
                part_id: track.part_id.clone(),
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
            let spec = ChannelSpec {
                track_id: self.ids.next(),
                track_name: bus.bus_id.clone(),
                channel_id: bus_channels[i].clone(),
                content_type: "audio",
                role: if is_master { "master" } else { "submix" },
                destination: if is_master { None } else { destination },
                devices: chain,
                volume_db,
                pan: 0.0,
                mute: false,
                solo: false,
                part_id: None,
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
        }));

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

    fn device_element(&mut self, node: NodeId, lane: &str) -> Result<Option<El>, InterchangeError> {
        let Some(&instance) = self.devices.get(&node) else {
            self.report
                .dropped("device.missing", &format!("node{}", node.0));
            return Ok(None);
        };
        let path = instance.path.as_str();
        let type_id = instance.spec.type_id.as_str();
        if instance.spec.category == DeviceCategory::ExternalPlugin
            || instance.plugin_bundle_id.is_some()
            || type_id.starts_with("vst3")
        {
            self.report.dropped("device.external_unhosted", path);
            return Ok(None);
        }
        if !self.placed.insert(node) {
            self.report.approximated("device.shared", path);
            return Ok(None);
        }
        if !NATIVE_DEVICE_TYPE_IDS.contains(&type_id) {
            self.report.approximated("device.unhosted_kernel", path);
        } else if instance.patch.is_some() {
            self.report.approximated("device.unhosted_patch", path);
        } else if instance.asset_path.is_some() {
            self.report.approximated("device.asset_external", path);
        } else {
            self.report
                .record("device.muz2_state", path, FidelitySeverity::Exact);
        }
        if instance.param_values.iter().any(|(_, v)| !v.is_finite()) {
            self.report.dropped("device.param_non_finite", path);
        }

        let state = DeviceState::from_instance(instance);
        let state_path = format!("plugins/node{}.clap-preset", node.0);
        let comment = format!("{STATE_COMMENT_PREFIX}{}", state.to_base64()?);
        let device_id = self.ids.next();

        let mut parameters = El::new("Parameters");
        for (index, name, value) in &state.params {
            let (unit, min, max) = instance
                .spec
                .params
                .iter()
                .find(|p| p.index.0 == *index)
                .map_or(("linear", *value, *value), |p| scale_range(p.scale));
            let xml_id = self.ids.next();
            parameters.push(
                real_parameter(
                    &xml_id,
                    name,
                    unit,
                    f64::from(*value),
                    f64::from(min),
                    f64::from(max),
                )
                .attr("parameterID", index),
            );
            self.params.insert(
                (node, *index),
                ParamTarget {
                    xml_id,
                    unit,
                    value: *value,
                    lane: lane.to_owned(),
                },
            );
        }

        let is_instrument = matches!(
            instance.spec.category,
            DeviceCategory::Instrument | DeviceCategory::VocalSynth
        );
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
            .child(El::new("State").attr("path", &state_path));
        self.states.push((state_path, state.to_chunk()?));
        Ok(Some(element))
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
        Ok(El::new("Track")
            .attr("id", &spec.track_id)
            .attr("name", &spec.track_name)
            .attr("contentType", spec.content_type)
            .attr("loaded", true)
            .child(channel))
    }

    fn note_elements(&mut self, notes: &[PerformedNote], part_id: &str) -> El {
        let mut list = El::new("Notes").attr("id", self.ids.next());
        for note in notes {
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

            let mut expressions = Vec::new();
            if note.segments.len() > 1 || first.pitch_midi != key {
                expressions.push(self.expression("transpose", "semitones", pitch_curve(note, key)));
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
                expressions.push(self.expression("gain", "linear", gain));
            }
            // `<Note>` admits a single child timeline.
            if expressions.len() > 1 {
                let mut lanes = El::new("Lanes").attr("id", self.ids.next());
                lanes.children = expressions;
                element.push(lanes);
            } else {
                element.children = expressions;
            }
            list.push(element);
        }
        list
    }

    fn expression(&mut self, target: &str, unit: &str, points: Vec<El>) -> El {
        let mut element = El::new("Points")
            .attr("id", self.ids.next())
            .attr("unit", unit)
            .child(El::new("Target").attr("expression", target));
        element.children.extend(points);
        element
    }

    fn automation_lanes(&mut self) -> BTreeMap<String, Vec<El>> {
        let topology = self.topology;
        let mut grouped: BTreeMap<(NodeId, u16), Vec<&AutomationSegment>> = BTreeMap::new();
        for a in &topology.automations {
            grouped
                .entry((a.target_node, a.param.0))
                .or_default()
                .push(a);
        }
        let mut lanes: BTreeMap<String, Vec<El>> = BTreeMap::new();
        for (key, mut segments) in grouped {
            let path = segments[0].node_path.clone();
            let Some(target) = self.params.get(&key) else {
                self.report.dropped("automation.unmapped_param", &path);
                continue;
            };
            segments.sort_by_key(|a| a.span.start);
            let mut points = El::new("Points")
                .attr("id", self.ids.next())
                .attr("unit", target.unit)
                .child(El::new("Target").attr("parameter", &target.xml_id));
            if segments[0].span.start > ScoreTick::ZERO {
                points.push(real_point(0.0, f64::from(target.value), "hold"));
            }
            let mut previous_end = ScoreTick(i64::MIN);
            for a in segments {
                if !a.from_value.is_finite() || !a.to_value.is_finite() {
                    self.report.dropped("automation.non_finite", &path);
                    continue;
                }
                if a.span.start < previous_end {
                    self.report.approximated("automation.overlap", &path);
                }
                previous_end = a.span.end;
                let ramp = a.ramps() && a.span.end > a.span.start;
                points.push(real_point(
                    beats(a.span.start),
                    f64::from(a.from_value),
                    if ramp { "linear" } else { "hold" },
                ));
                points.push(real_point(beats(a.span.end), f64::from(a.to_value), "hold"));
            }
            lanes.entry(target.lane.clone()).or_default().push(points);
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
                    if [start_bpm, end_bpm].iter().all(|b| b.is_finite() && **b > 0.0) {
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
        let spine = &self.topology.spine;
        let Some(last) = spine.sections.last() else {
            return seconds * 2.0;
        };
        let total = spine.ticks_to_seconds(last.span.end).0;
        if seconds <= total {
            return beats(seconds_to_tick(spine, Seconds(seconds)));
        }
        let bpm = match &last.tempo {
            TempoCurve::ConstantBpm(bpm) => *bpm,
            TempoCurve::LinearRamp { end_bpm, .. } => *end_bpm,
            TempoCurve::PiecewisePoints(pts) => pts.last().map(|p| p.1).unwrap_or(120.0),
        };
        beats(last.span.end) + (seconds - total) * bpm / 60.0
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
    states: Vec<(String, Vec<u8>)>,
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
    topology: &SessionTopology,
    parts: &BTreeMap<String, PartScore>,
    audio_stems: &'a Stems,
) -> Result<Bundle<'a>, InterchangeError> {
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
        if !part.syllables.is_empty() {
            builder.report.dropped("note.lyrics", part_id);
        }
        let notes = perform_part(part, &topology.spine)?;
        if !notes.is_empty() {
            let element = builder.note_elements(&notes, part_id);
            track_notes.insert(&spec.track_id, element);
        }
    }
    for (part_id, part) in parts {
        if !bound.contains(part_id.as_str()) && !part.events.is_empty() {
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

/// Exports a session as a `.dawproject` archive. With `strict`, any
/// non-`Exact` fidelity record rejects the export before anything is written.
pub fn export_dawproject(
    topology: &SessionTopology,
    parts: &BTreeMap<String, PartScore>,
    audio_stems: &BTreeMap<String, (u32, Vec<f32>, Vec<f32>)>,
    out_zip_path: &Path,
    strict: bool,
) -> Result<FidelityReport, InterchangeError> {
    let bundle = build(topology, parts, audio_stems)?;
    if strict && !bundle.report.passes_strict() {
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
