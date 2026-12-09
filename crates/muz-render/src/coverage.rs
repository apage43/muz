//! Whether each track's instrument does something with what its part sends
//! it: per-note expression lanes it does not read, keyswitches that select
//! none of its articulations, and keys no zone, region or pad answers. Read
//! from the instrument's definition ([`muz_kernels::instrument_profile`]) and
//! the performed events, so `mz check` can warn before anything renders and a
//! render can name the keyswitch behind notes that went silent.

use muz_kernels::{EXPRESSION_LANES, InstrumentProfile, instrument_profile};
use muz_perform::{
    PerformedPart, lower_part_performed_for, lower_performed_to_gestures, string_target_for_device,
};
use muz_score::CompiledWorkspace;
use muz_types::DiagCode;
use muz_types::{FormSpine, GestureKind, NodeId, SessionTopology};
use std::collections::{BTreeMap, BTreeSet};

/// Something a track's part asks for that its instrument does not do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageIssue {
    pub track: String,
    pub part: String,
    /// The instrument's node and device path (`track.instrument`).
    pub node: NodeId,
    pub device: String,
    /// The instrument's device type (`synth.studio`, `sampler.sfz`, ...).
    pub type_id: String,
    pub kind: CoverageKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoverageKind {
    /// Per-note expression lanes (`EXPRESSION_LANES` indices) the part sends
    /// and the instrument ignores, ascending (W0351).
    UnconsumedLanes { lanes: Vec<u16> },
    /// Keyswitches the part sends that select none of the instrument's
    /// articulations (`articulations`, empty when it has none), ascending
    /// (W0352). On a keyswitched SFZ program (`silences`) no keyswitched
    /// region answers the `notes` struck after such a keyswitch; elsewhere the
    /// keyswitch changes nothing.
    UnselectedKeyswitch {
        switches: Vec<u8>,
        articulations: Vec<u8>,
        silences: bool,
        notes: usize,
    },
    /// Notes no zone, region or pad of the instrument answers at the key and
    /// velocity played: `notes` of them, on MIDI `keys` (W0353).
    UnansweredKeys { keys: Vec<u8>, notes: usize },
}

impl CoverageIssue {
    pub fn code(&self) -> DiagCode {
        match self.kind {
            CoverageKind::UnconsumedLanes { .. } => DiagCode::W0351,
            CoverageKind::UnselectedKeyswitch { .. } => DiagCode::W0352,
            CoverageKind::UnansweredKeys { .. } => DiagCode::W0353,
        }
    }
}

fn join<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    items
        .into_iter()
        .map(|item| item.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

impl std::fmt::Display for CoverageIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            part,
            device,
            type_id,
            ..
        } = self;
        match &self.kind {
            CoverageKind::UnconsumedLanes { lanes } => write!(
                f,
                "`{device}` (`{type_id}`) does not use the per-note {} expression lane{} from part `{part}`, so {} nothing",
                join(lanes.iter().map(|&lane| format!("`{}`", lane_name(lane)))),
                plural(lanes.len()),
                if lanes.len() == 1 {
                    "it changes"
                } else {
                    "they change"
                },
            ),
            CoverageKind::UnselectedKeyswitch {
                switches,
                articulations,
                silences,
                notes,
            } => {
                let sent = format!(
                    "keyswitch{} {} sent by part `{part}` to `{device}` (`{type_id}`)",
                    plural(switches.len()),
                    join(switches)
                );
                if articulations.is_empty() {
                    write!(
                        f,
                        "{sent} {} nothing: the instrument has no keyswitched articulations",
                        if switches.len() == 1 {
                            "changes"
                        } else {
                            "change"
                        }
                    )
                } else if *silences {
                    write!(
                        f,
                        "{sent} {} no articulation of its program (its keyswitches are {}), so no keyswitched region answers the {notes} note{} struck after {}",
                        if switches.len() == 1 {
                            "selects"
                        } else {
                            "select"
                        },
                        join(articulations),
                        plural(*notes),
                        if switches.len() == 1 { "it" } else { "them" },
                    )
                } else {
                    write!(
                        f,
                        "{sent} {} no articulation (its keyswitches are {}), so {} nothing",
                        if switches.len() == 1 {
                            "selects"
                        } else {
                            "select"
                        },
                        join(articulations),
                        if switches.len() == 1 {
                            "it changes"
                        } else {
                            "they change"
                        },
                    )
                }
            }
            CoverageKind::UnansweredKeys { keys, notes } => write!(
                f,
                "`{device}` (`{type_id}`) has no zone, region, or pad for {notes} note{} in part `{part}`, so {} silent (MIDI {})",
                plural(*notes),
                if *notes == 1 { "it is" } else { "they are" },
                join(keys)
            ),
        }
    }
}

fn lane_name(lane: u16) -> &'static str {
    EXPRESSION_LANES
        .get(usize::from(lane))
        .copied()
        .unwrap_or("unknown")
}

/// The keys of one instrument's notes struck after a keyswitch that selects
/// none of its articulations, with those keyswitches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SwitchedKeys {
    pub(crate) keys: BTreeMap<u8, BTreeSet<u8>>,
    pub(crate) articulations: Vec<u8>,
}

/// Instrument coverage of the tracks of `topology` that play parts.
#[derive(Debug, Default)]
pub(crate) struct Coverage {
    pub(crate) issues: Vec<CoverageIssue>,
    /// By instrument device path.
    pub(crate) switched: BTreeMap<String, SwitchedKeys>,
}

/// What every track's instrument of `topology` (a topology from
/// [`crate::ensure_renderable_topology`]) does not do with what its part
/// sends it, in track order. A part that cannot be performed and an
/// instrument whose definition cannot be read are left out: performing and
/// instantiating report those.
pub fn instrument_coverage(
    ws: &CompiledWorkspace,
    topology: &SessionTopology,
) -> Vec<CoverageIssue> {
    let performed: BTreeMap<NodeId, PerformedPart> = topology
        .tracks
        .iter()
        .filter_map(|track| {
            let part = ws.parts.get(track.part_id.as_deref()?)?;
            let node = track.instrument_node?;
            let string_target = topology
                .devices
                .iter()
                .find(|d| d.node_id == node)
                .and_then(string_target_for_device);
            let performed = lower_part_performed_for(
                part,
                ws.part_performance.get(&part.part_id),
                &topology.spine,
                string_target,
            )
            .ok()?;
            Some((node, performed))
        })
        .collect();
    coverage(ws, topology, &performed).issues
}

pub(crate) fn coverage(
    ws: &CompiledWorkspace,
    topology: &SessionTopology,
    performed: &BTreeMap<NodeId, PerformedPart>,
) -> Coverage {
    let mut out = Coverage::default();
    for track in &topology.tracks {
        let (Some(part), Some(node)) = (track.part_id.as_deref(), track.instrument_node) else {
            continue;
        };
        let (Some(performed), Some(dev)) = (
            performed.get(&node),
            topology.devices.iter().find(|d| d.node_id == node),
        ) else {
            continue;
        };
        let resolved = muz_score::resolve_device_paths(dev, &ws.root_dir);
        let Ok(profile) = instrument_profile(&resolved) else {
            continue;
        };
        let issue = |kind| CoverageIssue {
            track: track.track_id.clone(),
            part: part.to_owned(),
            node,
            device: dev.path.clone(),
            type_id: dev.spec.type_id.clone(),
            kind,
        };
        let found = analyse(&profile, performed, &topology.spine);
        if !found.lanes.is_empty() {
            out.issues
                .push(issue(CoverageKind::UnconsumedLanes { lanes: found.lanes }));
        }
        let articulations = profile.keyswitches.clone().unwrap_or_default();
        if !found.switches.is_empty() {
            out.issues.push(issue(CoverageKind::UnselectedKeyswitch {
                switches: found.switches.into_iter().collect(),
                silences: !articulations.is_empty() && profile.coverage.is_some(),
                articulations: articulations.clone(),
                notes: found.switched_notes,
            }));
        }
        if !found.unanswered.is_empty() {
            out.issues.push(issue(CoverageKind::UnansweredKeys {
                keys: found.unanswered.into_iter().collect(),
                notes: found.unanswered_notes,
            }));
        }
        if !found.switched.is_empty() {
            out.switched.insert(
                dev.path.clone(),
                SwitchedKeys {
                    keys: found.switched,
                    articulations,
                },
            );
        }
    }
    out
}

#[derive(Default)]
struct Found {
    lanes: Vec<u16>,
    switches: BTreeSet<u8>,
    switched_notes: usize,
    switched: BTreeMap<u8, BTreeSet<u8>>,
    unanswered: BTreeSet<u8>,
    unanswered_notes: usize,
}

/// Reads one performed part's events against its instrument's profile.
fn analyse(profile: &InstrumentProfile, performed: &PerformedPart, spine: &FormSpine) -> Found {
    // The rate only places events in time; their order is what matters here.
    let events = lower_performed_to_gestures(
        performed,
        &[],
        None,
        spine,
        crate::DEFAULT_SAMPLE_RATE,
        0,
        u32::MAX,
    );
    let mut found = Found::default();
    let mut used = BTreeSet::new();
    let mut switch = None;
    for event in events {
        match event.kind {
            GestureKind::VoiceExpression { param, .. }
            | GestureKind::VoiceExpressionRamp { param, .. }
            | GestureKind::StringLaneRamp {
                target: muz_types::StringLaneTarget::ToneExpression(_),
                param,
                ..
            } => {
                used.insert(param.0);
            }
            GestureKind::Keyswitch { key } => {
                let selects = profile.keyswitch_selects(key);
                switch = (!selects).then_some(key);
                if !selects {
                    found.switches.insert(key);
                }
            }
            GestureKind::NoteOn {
                pitch_midi,
                velocity,
                ..
            } => {
                let key = pitch_midi.round().clamp(0., 127.) as u8;
                if profile
                    .coverage
                    .as_ref()
                    .is_some_and(|coverage| !coverage.answers(pitch_midi, velocity))
                {
                    found.unanswered.insert(key);
                    found.unanswered_notes += 1;
                } else if let Some(switch) = switch {
                    found.switched_notes += 1;
                    found.switched.entry(key).or_default().insert(switch);
                }
            }
            _ => {}
        }
    }
    found.lanes = profile.unconsumed_lanes(used);
    found
}
