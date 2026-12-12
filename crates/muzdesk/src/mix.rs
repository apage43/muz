//! Console-grade bus-aware mute/solo routing (including Aux/FX Return Solo,
//! Solo-Safe returns, and dry-bleed edge muting) over `SessionTopology`, plus
//! `ParamScale` normalization/formatting helpers for interactive mixer controls.

use crate::state::StripInfo;
use muz_graph::LiveMixOverride;
use muz_types::{NodeId, ParamScale, SessionTopology};
use std::collections::{BTreeMap, BTreeSet};

/// Complete live mix state pushed to [`muz_graph::GraphExecutor`]:
/// per-node gain/pan/audible overrides plus directed `(from, to)` muted edges
/// (used to silence dry-to-master bleed when soloing an Aux/FX return bus).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveMixState {
    pub overrides: BTreeMap<NodeId, LiveMixOverride>,
    pub muted_edges: BTreeSet<(NodeId, NodeId)>,
}

/// Compute console-grade per-node [`LiveMixOverride`]s and directed `muted_edges`
/// respecting track, stem-bus, and Aux/FX return-bus mute/solo semantics plus
/// live `gain_db` and `pan` deltas.
pub fn compute_live_mix_state(topo: &SessionTopology, strips: &[StripInfo]) -> LiveMixState {
    let mut track_soloed: BTreeSet<&str> = BTreeSet::new();
    let mut track_muted: BTreeSet<&str> = BTreeSet::new();
    let mut bus_soloed: BTreeSet<&str> = BTreeSet::new();
    let mut bus_muted: BTreeSet<&str> = BTreeSet::new();

    for st in strips {
        if st.is_bus {
            if st.solo {
                bus_soloed.insert(st.id.as_str());
            }
            if st.mute {
                bus_muted.insert(st.id.as_str());
            }
        } else {
            if st.solo {
                track_soloed.insert(st.id.as_str());
            }
            if st.mute {
                track_muted.insert(st.id.as_str());
            }
        }
    }

    let any_solo = !track_soloed.is_empty() || !bus_soloed.is_empty();
    let mut overrides = BTreeMap::new();
    let mut muted_edges: BTreeSet<(NodeId, NodeId)> = BTreeSet::new();

    // Bus topology maps
    let mut bus_in_node: BTreeMap<&str, NodeId> = BTreeMap::new();
    let mut bus_out_node: BTreeMap<&str, NodeId> = BTreeMap::new();
    let mut bus_parent: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    let mut in_node_to_bus: BTreeMap<NodeId, &str> = BTreeMap::new();
    let mut direct_child_buses: BTreeMap<&str, usize> = BTreeMap::new();

    for b in &topo.buses {
        let bid = b.bus_id.as_str();
        bus_in_node.insert(bid, b.node_id);
        let out_nid = b.insert_nodes.last().copied().unwrap_or(b.node_id);
        bus_out_node.insert(bid, out_nid);
        bus_parent.insert(bid, b.output_bus.as_deref());
        in_node_to_bus.insert(b.node_id, bid);
        if let Some(parent) = b.output_bus.as_deref() {
            *direct_child_buses.entry(parent).or_default() += 1;
        }
    }

    // Non-sidechain outgoing adjacency for detecting both direct and automated `{src}.send.{bus}` sends
    let mut non_sc_out: BTreeMap<NodeId, Vec<NodeId>> = BTreeMap::new();
    for edge in &topo.edges {
        if !edge.is_sidechain {
            non_sc_out.entry(edge.from).or_default().push(edge.to);
        }
    }

    let resolve_target_bus = |target: NodeId| -> Option<&str> {
        if let Some(&bid) = in_node_to_bus.get(&target) {
            return Some(bid);
        }
        // Automated send gain node (`{src}.send.{aux}`) -> single outgoing edge into `aux.node_id`
        if let Some(nexts) = non_sc_out.get(&target)
            && nexts.len() == 1
        {
            return in_node_to_bus.get(&nexts[0]).copied();
        }
        None
    };

    // Collect direct child track counts & send targets per track and per bus
    let mut direct_child_tracks: BTreeMap<&str, usize> = BTreeMap::new();
    let mut track_send_buses: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut targeted_by_send: BTreeSet<&str> = BTreeSet::new();

    for tr in &topo.tracks {
        *direct_child_tracks
            .entry(tr.output_bus.as_str())
            .or_default() += 1;
        let sends = track_send_buses.entry(tr.track_id.as_str()).or_default();
        for sr in &tr.extra_sends {
            if sr.bus_id != tr.output_bus {
                sends.insert(sr.bus_id.as_str());
                targeted_by_send.insert(sr.bus_id.as_str());
            }
        }
        for nid in tr
            .instrument_node
            .into_iter()
            .chain(tr.insert_nodes.iter().copied())
        {
            if let Some(outs) = non_sc_out.get(&nid) {
                for &dst in outs {
                    if let Some(bid) = resolve_target_bus(dst)
                        && bid != tr.output_bus
                    {
                        sends.insert(bid);
                        targeted_by_send.insert(bid);
                    }
                }
            }
        }
    }

    let mut bus_send_buses: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for b in &topo.buses {
        let bid = b.bus_id.as_str();
        if bid == "master" {
            continue;
        }
        let sends = bus_send_buses.entry(bid).or_default();
        let out_nid = bus_out_node[bid];
        for nid in [b.node_id, out_nid] {
            if let Some(outs) = non_sc_out.get(&nid) {
                for &dst in outs {
                    if let Some(target_bid) = resolve_target_bus(dst)
                        && target_bid != bid
                        && Some(target_bid) != b.output_bus.as_deref()
                    {
                        sends.insert(target_bid);
                        targeted_by_send.insert(target_bid);
                    }
                }
            }
        }
    }

    // Identify Aux/FX Return Buses: non-master buses targeted by sends OR having zero direct child tracks/buses
    let mut aux_buses: BTreeSet<&str> = BTreeSet::new();
    for b in &topo.buses {
        let bid = b.bus_id.as_str();
        if bid == "master" {
            continue;
        }
        let no_children = direct_child_tracks.get(bid).copied().unwrap_or(0) == 0
            && direct_child_buses.get(bid).copied().unwrap_or(0) == 0;
        if targeted_by_send.contains(bid) || no_children {
            aux_buses.insert(bid);
        }
    }

    let any_aux_bus_soloed = bus_soloed.iter().any(|b| aux_buses.contains(b));

    let reaches_soloed_bus = |start_bus: &str| -> bool {
        let mut cur = Some(start_bus);
        for _ in 0..8 {
            let Some(b) = cur else { break };
            if bus_soloed.contains(b) {
                return true;
            }
            cur = bus_parent.get(b).copied().flatten();
        }
        false
    };

    let blocked_by_muted_bus = |start_bus: &str| -> bool {
        let mut cur = Some(start_bus);
        for _ in 0..8 {
            let Some(b) = cur else { break };
            if bus_muted.contains(b) && !bus_soloed.contains(b) {
                return true;
            }
            cur = bus_parent.get(b).copied().flatten();
        }
        false
    };

    let bus_is_ancestor_of = |ancestor: &str, start: &str| -> bool {
        let mut cur = Some(start);
        for _ in 0..8 {
            let Some(b) = cur else { break };
            if b == ancestor {
                return true;
            }
            cur = bus_parent.get(b).copied().flatten();
        }
        false
    };

    let bus_has_soloed_descendant = |bus_id: &str| -> bool {
        for tr in &topo.tracks {
            if track_soloed.contains(tr.track_id.as_str())
                && bus_is_ancestor_of(bus_id, tr.output_bus.as_str())
            {
                return true;
            }
        }
        for &sb in &bus_soloed {
            if sb != bus_id && bus_is_ancestor_of(bus_id, sb) {
                return true;
            }
        }
        false
    };

    // True if `start_bus` or any unmuted ancestor along its main-output chain sends to a soloed aux bus.
    let bus_chain_feeds_soloed_aux = |start_bus: &str| -> bool {
        let mut cur = Some(start_bus);
        for _ in 0..8 {
            let Some(b) = cur else { break };
            if bus_muted.contains(b) && !bus_soloed.contains(b) {
                return false;
            }
            if bus_send_buses
                .get(b)
                .is_some_and(|sends| sends.iter().any(|&aux| reaches_soloed_bus(aux)))
            {
                return true;
            }
            cur = bus_parent.get(b).copied().flatten();
        }
        false
    };

    // ---- 1. Track output nodes & dry-bleed edge muting ----
    for tr in &topo.tracks {
        let Some(out_node) = tr.insert_nodes.last().copied().or(tr.instrument_node) else {
            continue;
        };
        let strip = strips.iter().find(|s| !s.is_bus && s.id == tr.track_id);
        let gain_db = strip.map_or(tr.send_gain_db, |s| s.gain_db);
        let pan = strip.map_or(tr.pan, |s| s.pan);
        let is_solo = track_soloed.contains(tr.track_id.as_str());
        let is_mute = track_muted.contains(tr.track_id.as_str());
        let blocked_main = blocked_by_muted_bus(&tr.output_bus);

        let directly_selected =
            is_solo || (reaches_soloed_bus(&tr.output_bus) && !is_mute && !blocked_main);
        let direct_sends_to_soloed_aux = !is_mute
            && track_send_buses
                .get(tr.track_id.as_str())
                .is_some_and(|sends| sends.iter().any(|&aux| reaches_soloed_bus(aux)));
        let feeds_aux_via_output_bus =
            !is_mute && !blocked_main && bus_chain_feeds_soloed_aux(&tr.output_bus);
        let feeds_aux_only =
            !directly_selected && (direct_sends_to_soloed_aux || feeds_aux_via_output_bus);

        let audible = if any_solo {
            directly_selected || feeds_aux_only
        } else {
            !is_mute && !blocked_main
        };

        // Prevent dry bleed when a track is kept alive ONLY to feed a soloed Aux/FX bus directly!
        if any_solo
            && feeds_aux_only
            && !feeds_aux_via_output_bus
            && let Some(&dst_bus_in) = bus_in_node.get(tr.output_bus.as_str())
        {
            muted_edges.insert((out_node, dst_bus_in));
        }

        let delta_db = gain_db - tr.send_gain_db;
        let delta_pan = (pan - tr.pan).clamp(-1.0, 1.0);
        overrides.insert(
            out_node,
            LiveMixOverride::from_db_delta(delta_db, delta_pan, audible),
        );
    }

    // ---- 2. Bus output nodes (Stem Solo, Aux/FX Return Solo, Solo-Safe, & dry-bleed muting) ----
    for bus in &topo.buses {
        let bid = bus.bus_id.as_str();
        let out_node = bus_out_node[bid];
        let strip = strips.iter().find(|s| s.is_bus && s.id == bid);
        let gain_db = strip.map_or(bus.gain_db, |s| s.gain_db);
        let pan = strip.map_or(bus.pan, |s| s.pan);
        let is_direct_solo = bus_soloed.contains(bid);
        let is_mute = bus_muted.contains(bid) && !is_direct_solo;

        let audible = if bid == "master" {
            !is_mute
        } else if !any_solo {
            !is_mute && !blocked_by_muted_bus(bid)
        } else if is_mute {
            false
        } else {
            let has_solo_desc = bus_has_soloed_descendant(bid);
            let reaches_solo = reaches_soloed_bus(bid);
            // Solo-safe Aux/FX return: stays open when a track/stem is soloed (so you still hear
            // that track's reverb!), UNLESS an Aux/FX return bus itself is explicitly soloed.
            let is_solo_safe_aux = aux_buses.contains(bid) && !any_aux_bus_soloed;
            let direct_active = is_direct_solo || has_solo_desc || reaches_solo || is_solo_safe_aux;
            if direct_active {
                true
            } else if bus_chain_feeds_soloed_aux(bid) {
                // Bus stays active only to feed a soloed aux bus via a bus send; mute its dry
                // edge to parent unless its parent also needs it for a higher-level aux send.
                let parent_needs_it = bus
                    .output_bus
                    .as_deref()
                    .is_some_and(bus_chain_feeds_soloed_aux);
                if !parent_needs_it
                    && let Some(parent) = bus.output_bus.as_deref()
                    && let Some(&parent_in) = bus_in_node.get(parent)
                {
                    muted_edges.insert((out_node, parent_in));
                }
                true
            } else {
                false
            }
        };

        let delta_db = gain_db - bus.gain_db;
        let delta_pan = (pan - bus.pan).clamp(-1.0, 1.0);
        overrides.insert(
            out_node,
            LiveMixOverride::from_db_delta(delta_db, delta_pan, audible),
        );
    }

    LiveMixState {
        overrides,
        muted_edges,
    }
}

/// Map a real parameter value onto `0.0..=1.0` according to its `ParamScale`.
pub fn param_to_norm(value: f32, scale: ParamScale) -> f32 {
    match scale {
        ParamScale::Linear { min, max } => {
            if (max - min).abs() < 1e-9 {
                0.0
            } else {
                ((value - min) / (max - min)).clamp(0.0, 1.0)
            }
        }
        ParamScale::LogHz { min_hz, max_hz } => {
            let lo = min_hz.max(f32::MIN_POSITIVE).ln();
            let hi = max_hz.max(min_hz + f32::EPSILON).ln();
            let v = value
                .clamp(
                    min_hz.max(f32::MIN_POSITIVE),
                    max_hz.max(min_hz + f32::EPSILON),
                )
                .ln();
            ((v - lo) / (hi - lo)).clamp(0.0, 1.0)
        }
        ParamScale::Decibel { min_db, max_db } => {
            if (max_db - min_db).abs() < 1e-9 {
                0.0
            } else {
                ((value - min_db) / (max_db - min_db)).clamp(0.0, 1.0)
            }
        }
        ParamScale::Stepped { steps } => {
            let max_step = steps.saturating_sub(1).max(1) as f32;
            (value / max_step).clamp(0.0, 1.0)
        }
        ParamScale::Boolean => {
            if value >= 0.5 {
                1.0
            } else {
                0.0
            }
        }
    }
}

/// Map a normalized `0.0..=1.0` slider position back into the parameter's physical unit.
pub fn norm_to_param(norm: f32, scale: ParamScale) -> f32 {
    let t = norm.clamp(0.0, 1.0);
    match scale {
        ParamScale::Linear { min, max } => min + (max - min) * t,
        ParamScale::LogHz { min_hz, max_hz } => {
            let lo = min_hz.max(f32::MIN_POSITIVE).ln();
            let hi = max_hz.max(min_hz + f32::EPSILON).ln();
            (lo + (hi - lo) * t).exp()
        }
        ParamScale::Decibel { min_db, max_db } => min_db + (max_db - min_db) * t,
        ParamScale::Stepped { steps } => {
            let max_step = steps.saturating_sub(1) as f32;
            (t * max_step).round()
        }
        ParamScale::Boolean => {
            if t >= 0.5 {
                1.0
            } else {
                0.0
            }
        }
    }
}

/// Format a parameter value concisely for strip cards and inspectors.
pub fn format_param_value(value: f32, scale: ParamScale, domain: muz_types::ParamDomain) -> String {
    use muz_types::ParamUnit;
    if let Some(label) = domain.labels.name(value) {
        return label.to_owned();
    }
    match scale {
        ParamScale::Boolean => return if value >= 0.5 { "ON" } else { "OFF" }.into(),
        ParamScale::Stepped { .. } => return format!("{}", value.round() as i32),
        _ => {}
    }
    let unit = if domain.display == ParamUnit::Hz && value >= 1000.0 {
        ParamUnit::KHz
    } else {
        domain.display
    };
    let n = domain
        .from_storage(f64::from(value), Some(unit), None)
        .unwrap_or(f64::from(value));
    match unit {
        ParamUnit::Db => format!("{n:+.1}dB"),
        ParamUnit::Scalar => format!("{n:.2}"),
        _ => {
            let places = match unit {
                ParamUnit::Seconds | ParamUnit::KHz => 5,
                ParamUnit::Percent => 1,
                _ => 3,
            };
            let text = format!("{n:.places$}");
            format!(
                "{}{}",
                text.trim_end_matches('0').trim_end_matches('.'),
                unit.suffix()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_graph::GraphExecutor;
    use muz_perform::TempoMap;
    use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
    use muz_types::{
        AudioEdge, BusBinding, DeviceCategory, DeviceInstanceSpec, DeviceSpec, FormSpine,
        GestureEvent, Meter, RenderHorizon, ScoreTick, SectionSpine, SendRoute, TempoCurve,
        TickSpan, TrackBinding, TransportSlice, VoiceMode,
    };

    #[test]
    fn param_scale_roundtrips() {
        let log = ParamScale::LogHz {
            min_hz: 20.0,
            max_hz: 20_000.0,
        };
        let n = param_to_norm(1800.0, log);
        let back = norm_to_param(n, log);
        assert!((back - 1800.0).abs() < 1.0);

        let db = ParamScale::Decibel {
            min_db: -60.0,
            max_db: 6.0,
        };
        let dn = param_to_norm(-12.0, db);
        assert!((norm_to_param(dn, db) - (-12.0)).abs() < 1e-3);
    }

    struct ConstSource {
        id: NodeId,
        l: f32,
        r: f32,
    }
    impl SnapshotBlob for ConstSource {
        fn snapshot_byte_len(&self) -> usize {
            0
        }
        fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
            Ok(0)
        }
        fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
            Ok(())
        }
    }
    impl AudioKernel for ConstSource {
        fn node_id(&self) -> NodeId {
            self.id
        }
        fn horizon(&self) -> RenderHorizon {
            RenderHorizon::ExactFiniteHistory { frames: 0 }
        }
        fn process(
            &mut self,
            _: TransportSlice,
            _: &[GestureEvent],
            b: &mut AudioBlock<'_>,
        ) -> muz_rt::ProcessStatus {
            b.outputs[0][..b.frames].fill(self.l);
            b.outputs[1][..b.frames].fill(self.r);
            muz_rt::ProcessStatus::SOUNDING
        }
        fn reset(&mut self, _: u32) {}
    }

    struct PassThrough {
        id: NodeId,
        scale: f32,
    }
    impl SnapshotBlob for PassThrough {
        fn snapshot_byte_len(&self) -> usize {
            0
        }
        fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
            Ok(0)
        }
        fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
            Ok(())
        }
    }
    impl AudioKernel for PassThrough {
        fn node_id(&self) -> NodeId {
            self.id
        }
        fn horizon(&self) -> RenderHorizon {
            RenderHorizon::ExactFiniteHistory { frames: 0 }
        }
        fn process(
            &mut self,
            _: TransportSlice,
            _: &[GestureEvent],
            b: &mut AudioBlock<'_>,
        ) -> muz_rt::ProcessStatus {
            for ch in 0..2 {
                for i in 0..b.frames {
                    b.outputs[ch][i] = b.inputs[ch][i] * self.scale;
                }
            }
            muz_rt::ProcessStatus::SOUNDING
        }
        fn reset(&mut self, _: u32) {}
    }

    fn dev_spec(id: NodeId, path: &str, cat: DeviceCategory) -> DeviceInstanceSpec {
        let is_inst = matches!(cat, DeviceCategory::Instrument);
        DeviceInstanceSpec {
            node_id: id,
            path: path.into(),
            spec: DeviceSpec {
                type_id: path.into(),
                category: cat,
                audio_in_channels: if is_inst { 0 } else { 2 },
                audio_out_channels: 2,
                sidechain_in_channels: 0,
                params: Vec::new(),
                supports_exact_checkpoint: true,
            },
            param_values: Vec::new(),
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        }
    }

    fn strip_for(id: &str, node_id: NodeId, is_bus: bool, out: &str, pan: f32) -> StripInfo {
        StripInfo {
            short_name: id.into(),
            id: id.into(),
            node_id,
            chain_nodes: vec![node_id],
            device_label: id.into(),
            is_bus,
            output_target: out.into(),
            horizon: RenderHorizon::ExactFiniteHistory { frames: 0 },
            gain_db: 0.0,
            default_gain_db: 0.0,
            pan,
            default_pan: pan,
            mute: false,
            solo: false,
            telemetry_index: None,
            params: Vec::new(),
        }
    }

    #[test]
    fn soloing_fx_return_bus_outputs_pure_wet_with_zero_dry_bleed_and_track_solo_keeps_fx_return() {
        // Topology:
        // - `gtr` (Node 1, dry L=0.5, R=0.5) -> `gtr_bus` (Node 10) -> `master` (Node 30)
        //   AND send `gtr` -> `room_fx` (Node 20, wet scale 0.25) -> `master`
        // - `cello` (Node 2, dry L=0.4, R=0.4) -> `master` (direct!)
        //   AND send `cello` -> `room_fx` (Node 20) -> `master`
        // - `dry_only` (Node 3, dry L=0.3, R=0.3) -> `master` (no send!)
        let spine = FormSpine {
            key: None,
            sections: vec![SectionSpine {
                id: "s1".into(),
                span: TickSpan {
                    start: ScoreTick::ZERO,
                    end: ScoreTick(muz_types::CANONICAL_PPQ * 4),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.0),
                harmony: Vec::new(),
                meter_changes: Vec::new(),
            }],
            part_overrides: BTreeMap::new(),
            section_keys: BTreeMap::new(),
            pickup_ticks: ScoreTick::ZERO,
            tail_s: None,
        };
        let topo = SessionTopology {
            piece_name: "aux_solo_test".into(),
            spine: spine.clone(),
            devices: vec![
                dev_spec(NodeId(1), "gtr", DeviceCategory::Instrument),
                dev_spec(NodeId(2), "cello", DeviceCategory::Instrument),
                dev_spec(NodeId(3), "dry_only", DeviceCategory::Instrument),
                dev_spec(NodeId(10), "gtr_bus", DeviceCategory::BusFx),
                dev_spec(NodeId(20), "room_fx", DeviceCategory::BusFx),
                dev_spec(NodeId(30), "master", DeviceCategory::BusFx),
            ],
            edges: vec![
                AudioEdge {
                    from: NodeId(1),
                    to: NodeId(10),
                    gain_db: 0.0,
                    is_sidechain: false,
                },
                AudioEdge {
                    from: NodeId(1),
                    to: NodeId(20),
                    gain_db: 0.0,
                    is_sidechain: false,
                },
                AudioEdge {
                    from: NodeId(2),
                    to: NodeId(30),
                    gain_db: 0.0,
                    is_sidechain: false,
                },
                AudioEdge {
                    from: NodeId(2),
                    to: NodeId(20),
                    gain_db: 0.0,
                    is_sidechain: false,
                },
                AudioEdge {
                    from: NodeId(3),
                    to: NodeId(30),
                    gain_db: 0.0,
                    is_sidechain: false,
                },
                AudioEdge {
                    from: NodeId(10),
                    to: NodeId(30),
                    gain_db: 0.0,
                    is_sidechain: false,
                },
                AudioEdge {
                    from: NodeId(20),
                    to: NodeId(30),
                    gain_db: 0.0,
                    is_sidechain: false,
                },
            ],
            tracks: vec![
                TrackBinding {
                    track_id: "gtr".into(),
                    part_id: None,
                    instrument_node: Some(NodeId(1)),
                    insert_nodes: Vec::new(),
                    output_bus: "gtr_bus".into(),
                    send_gain_db: 0.0,
                    pan: -0.6, // Verify compiled pan is NOT double-attenuated!
                    solo: false,
                    extra_sends: vec![SendRoute {
                        bus_id: "room_fx".into(),
                        gain_db: 0.0,
                        pre_fader: false,
                    }],
                },
                TrackBinding {
                    track_id: "cello".into(),
                    part_id: None,
                    instrument_node: Some(NodeId(2)),
                    insert_nodes: Vec::new(),
                    output_bus: "master".into(),
                    send_gain_db: 0.0,
                    pan: 0.0,
                    solo: false,
                    extra_sends: vec![SendRoute {
                        bus_id: "room_fx".into(),
                        gain_db: 0.0,
                        pre_fader: false,
                    }],
                },
                TrackBinding {
                    track_id: "dry_only".into(),
                    part_id: None,
                    instrument_node: Some(NodeId(3)),
                    insert_nodes: Vec::new(),
                    output_bus: "master".into(),
                    send_gain_db: 0.0,
                    pan: 0.0,
                    solo: false,
                    extra_sends: Vec::new(),
                },
            ],
            buses: vec![
                BusBinding {
                    bus_id: "gtr_bus".into(),
                    node_id: NodeId(10),
                    insert_nodes: Vec::new(),
                    output_bus: Some("master".into()),
                    gain_db: 0.0,
                    pan: 0.0,
                },
                BusBinding {
                    bus_id: "room_fx".into(),
                    node_id: NodeId(20),
                    insert_nodes: Vec::new(),
                    output_bus: Some("master".into()),
                    gain_db: 0.0,
                    pan: 0.0,
                },
                BusBinding {
                    bus_id: "master".into(),
                    node_id: NodeId(30),
                    insert_nodes: Vec::new(),
                    output_bus: None,
                    gain_db: 0.0,
                    pan: 0.0,
                },
            ],
            automations: Vec::new(),
            gates: Vec::new(),
        };

        let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
        kernels.insert(
            NodeId(1),
            Box::new(ConstSource {
                id: NodeId(1),
                l: 0.5,
                r: 0.5,
            }),
        );
        kernels.insert(
            NodeId(2),
            Box::new(ConstSource {
                id: NodeId(2),
                l: 0.4,
                r: 0.4,
            }),
        );
        kernels.insert(
            NodeId(3),
            Box::new(ConstSource {
                id: NodeId(3),
                l: 0.3,
                r: 0.3,
            }),
        );
        kernels.insert(
            NodeId(10),
            Box::new(PassThrough {
                id: NodeId(10),
                scale: 1.0,
            }),
        );
        kernels.insert(
            NodeId(20),
            Box::new(PassThrough {
                id: NodeId(20),
                scale: 0.25,
            }),
        );
        kernels.insert(
            NodeId(30),
            Box::new(PassThrough {
                id: NodeId(30),
                scale: 1.0,
            }),
        );

        let mut exec = GraphExecutor::new(&topo, kernels).unwrap();
        let tempo_map = TempoMap::new(&spine);
        let mut out_l = [0.0f32; 64];
        let mut out_r = [0.0f32; 64];
        let mut pl = [0.0f32; 6];
        let mut pr = [0.0f32; 6];
        let strip_nodes = [
            NodeId(1),
            NodeId(2),
            NodeId(3),
            NodeId(10),
            NodeId(20),
            NodeId(30),
        ];

        // Case A: Solo `room_fx` (Aux/FX return bus)
        let mut strips = vec![
            strip_for("gtr", NodeId(1), false, "gtr_bus", -0.6),
            strip_for("cello", NodeId(2), false, "master", 0.0),
            strip_for("dry_only", NodeId(3), false, "master", 0.0),
            strip_for("gtr_bus", NodeId(10), true, "master", 0.0),
            strip_for("room_fx", NodeId(20), true, "master", 0.0),
            strip_for("master", NodeId(30), true, "out", 0.0),
        ];
        strips[4].solo = true; // Solo room_fx!

        let mix = compute_live_mix_state(&topo, &strips);
        assert!(mix.overrides[&NodeId(1)].audible, "gtr feeds room_fx");
        assert!(mix.overrides[&NodeId(2)].audible, "cello feeds room_fx");
        assert!(
            !mix.overrides[&NodeId(3)].audible,
            "dry_only does NOT feed room_fx"
        );
        assert!(
            !mix.overrides[&NodeId(10)].audible,
            "gtr_bus silenced while room_fx soloed"
        );
        assert!(mix.overrides[&NodeId(20)].audible, "room_fx soloed");
        assert!(
            mix.muted_edges.contains(&(NodeId(2), NodeId(30))),
            "cello dry edge to master MUST be muted to prevent dry bleed!"
        );
        assert!(
            (mix.overrides[&NodeId(1)].pan - 0.0).abs() < 1e-6,
            "unchanged compiled pan (-0.6) must produce 0.0 delta pan (no double attenuation)"
        );

        exec.set_muted_edges(&mix.muted_edges);
        let (peak_l, peak_r) = exec
            .try_render_block_live(
                &tempo_map,
                48_000,
                0,
                64,
                |_, _, _| {},
                &mix.overrides,
                &strip_nodes,
                &mut out_l,
                &mut out_r,
                &mut pl,
                &mut pr,
            )
            .expect("live block");
        // Expected pure wet output: (gtr 0.5 + cello 0.4) * 0.25 = 0.225 (ZERO dry bleed!)
        let expected_wet = (0.5 + 0.4) * 0.25;
        assert!(
            (peak_l - expected_wet).abs() < 1e-4 && (peak_r - expected_wet).abs() < 1e-4,
            "soloing room_fx must output PURE wet {expected_wet:.4} (got L={peak_l:.4}, R={peak_r:.4})"
        );

        // Case B: Solo single source track `gtr` -> hear dry gtr (0.5) + gtr's wet room_fx (0.125) = 0.625,
        // while `cello` and `dry_only` are completely silent!
        strips[4].solo = false;
        strips[0].solo = true;
        let mix_b = compute_live_mix_state(&topo, &strips);
        assert!(mix_b.overrides[&NodeId(1)].audible);
        assert!(!mix_b.overrides[&NodeId(2)].audible);
        assert!(!mix_b.overrides[&NodeId(3)].audible);
        assert!(
            mix_b.overrides[&NodeId(10)].audible,
            "gtr_bus passes soloed gtr"
        );
        assert!(
            mix_b.overrides[&NodeId(20)].audible,
            "room_fx stays solo-safe for soloed gtr"
        );
        assert!(mix_b.muted_edges.is_empty());

        exec.set_muted_edges(&mix_b.muted_edges);
        let (peak_l_b, peak_r_b) = exec
            .try_render_block_live(
                &tempo_map,
                48_000,
                0,
                64,
                |_, _, _| {},
                &mix_b.overrides,
                &strip_nodes,
                &mut out_l,
                &mut out_r,
                &mut pl,
                &mut pr,
            )
            .expect("live block");
        let expected_gtr = 0.5 + 0.5 * 0.25;
        assert!(
            (peak_l_b - expected_gtr).abs() < 1e-4 && (peak_r_b - expected_gtr).abs() < 1e-4,
            "soloing gtr must output dry + wet {expected_gtr:.4} (got L={peak_l_b:.4}, R={peak_r_b:.4})"
        );
    }
}

#[cfg(test)]
mod readout_tests {
    use super::*;

    #[test]
    fn strip_input_round_trips_native_values_and_displays_the_declared_unit() {
        for (device, param, value, expected) in [
            ("fx.pitch_shift", "cents", 20.0, "20c"),
            ("fx.pitch_shift", "semitones", 0.2, "0.2st"),
            ("fx.comp", "attack_ms", 20.0, "20ms"),
            ("fx.delay", "time_s", 0.5, "0.5s"),
            ("fx.delay", "mix", 0.25, "25%"),
            ("synth.studio", "waveform", 2.0, "sine"),
            ("synth.studio", "waveform", 4.0, "formant"),
            ("synth.waveguide", "excitation", 1.0, "friction"),
        ] {
            let (_, p) = muz_types::builtin_device(device)
                .unwrap()
                .param(param)
                .unwrap();
            let native = norm_to_param(param_to_norm(value, p.scale), p.scale);
            assert!((native - value).abs() < 1e-4);
            assert_eq!(format_param_value(native, p.scale, p.domain), expected);
        }
    }
}
