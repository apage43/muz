//! Bus-aware mute/solo routing over `SessionTopology` and `ParamScale`
//! normalization/formatting helpers for interactive mixer controls.

use crate::state::StripInfo;
use muz_graph::LiveMixOverride;
use muz_types::{NodeId, ParamScale, SessionTopology};
use std::collections::{BTreeMap, BTreeSet};

/// Compute effective per-node [`LiveMixOverride`]s respecting both track and bus
/// mute/solo semantics plus live gain_db and pan adjustments.
pub fn compute_live_mix_overrides(
    topo: &SessionTopology,
    strips: &[StripInfo],
) -> BTreeMap<NodeId, LiveMixOverride> {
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

    // Precompute bus parent map so track -> bus -> master routing checks work for multi-level buses
    let bus_parent: BTreeMap<&str, Option<&str>> = topo
        .buses
        .iter()
        .map(|b| (b.bus_id.as_str(), b.output_bus.as_deref()))
        .collect();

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

    // Track output nodes
    for tr in &topo.tracks {
        let Some(out_node) = tr.insert_nodes.last().copied().or(tr.instrument_node) else {
            continue;
        };
        let strip = strips.iter().find(|s| !s.is_bus && s.id == tr.track_id);
        let gain_db = strip.map_or(tr.send_gain_db, |s| s.gain_db);
        let pan = strip.map_or(tr.pan, |s| s.pan);
        let is_solo = track_soloed.contains(tr.track_id.as_str());
        let is_mute = track_muted.contains(tr.track_id.as_str());

        let audible = if blocked_by_muted_bus(&tr.output_bus) {
            false
        } else if any_solo {
            is_solo || (reaches_soloed_bus(&tr.output_bus) && !is_mute)
        } else {
            !is_mute
        };

        let delta_db = gain_db - tr.send_gain_db;
        overrides.insert(
            out_node,
            LiveMixOverride::from_db_delta(delta_db, pan, audible),
        );
    }

    // Bus output nodes
    for bus in &topo.buses {
        let out_node = bus.insert_nodes.last().copied().unwrap_or(bus.node_id);
        let strip = strips.iter().find(|s| s.is_bus && s.id == bus.bus_id);
        let gain_db = strip.map_or(bus.gain_db, |s| s.gain_db);
        let pan = strip.map_or(0.0, |s| s.pan);
        let is_mute = bus_muted.contains(bus.bus_id.as_str()) && !bus_soloed.contains(bus.bus_id.as_str());
        let delta_db = gain_db - bus.gain_db;
        overrides.insert(
            out_node,
            LiveMixOverride::from_db_delta(delta_db, pan, !is_mute),
        );
    }

    overrides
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
            let lo = min_hz.max(1.0).ln();
            let hi = max_hz.max(min_hz + 1.0).ln();
            let v = value.clamp(min_hz.max(1.0), max_hz.max(min_hz + 1.0)).ln();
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
        ParamScale::Boolean => if value >= 0.5 { 1.0 } else { 0.0 },
    }
}

/// Map a normalized `0.0..=1.0` slider position back into the parameter's physical unit.
pub fn norm_to_param(norm: f32, scale: ParamScale) -> f32 {
    let t = norm.clamp(0.0, 1.0);
    match scale {
        ParamScale::Linear { min, max } => min + (max - min) * t,
        ParamScale::LogHz { min_hz, max_hz } => {
            let lo = min_hz.max(1.0).ln();
            let hi = max_hz.max(min_hz + 1.0).ln();
            (lo + (hi - lo) * t).exp()
        }
        ParamScale::Decibel { min_db, max_db } => min_db + (max_db - min_db) * t,
        ParamScale::Stepped { steps } => {
            let max_step = steps.saturating_sub(1) as f32;
            (t * max_step).round()
        }
        ParamScale::Boolean => if t >= 0.5 { 1.0 } else { 0.0 },
    }
}

/// Format a parameter value concisely for strip cards and inspectors.
pub fn format_param_value(value: f32, scale: ParamScale) -> String {
    match scale {
        ParamScale::LogHz { .. } => {
            if value >= 1000.0 {
                format!("{:.1}kHz", value / 1000.0)
            } else {
                format!("{:.0}Hz", value)
            }
        }
        ParamScale::Decibel { .. } => format!("{value:+.1}dB"),
        ParamScale::Linear { min, max } if (min - 0.0).abs() < 1e-4 && (max - 1.0).abs() < 1e-4 => {
            format!("{:.0}%", value * 100.0)
        }
        ParamScale::Linear { .. } => format!("{value:.2}"),
        ParamScale::Stepped { .. } => format!("{}", value.round() as i32),
        ParamScale::Boolean => if value >= 0.5 { "ON".into() } else { "OFF".into() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
