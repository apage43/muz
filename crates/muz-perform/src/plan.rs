//! One plan per compiled score and resolved topology. Tracks share performance
//! decisions, never device state, sample clocks or scheduled events.
use crate::{
    PerformError, PerformedPart, StringFamilyId, StringPlanTarget, VoicePolicy,
    string_target_for_device,
};
use muz_score::{CompiledWorkspace, compiler::CompiledPart};
use muz_types::{FormSpine, SessionTopology};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

/// A performance has a score identity and a playing technique. Targets
/// with the same fingering and voice policy share it regardless of timbre.
#[derive(Clone, Copy)]
pub struct Realization<'a> {
    version: &'a Version<'a>,
    spine: &'a FormSpine,
    markings: &'a OnceLock<crate::string_plan::Markings>,
}

struct Version<'a> {
    written: &'a CompiledPart,
    target: Option<PerformanceTarget>,
    result: OnceLock<Result<PerformedPart, PerformError>>,
}

impl<'a> Realization<'a> {
    pub fn written(&self) -> &'a CompiledPart {
        self.version.written
    }
    pub fn policy(&self) -> VoicePolicy {
        match self.version.target {
            // The bore rings on between notes, but a released note no longer
            // owns an independently sounding voice or expression lanes.
            Some(PerformanceTarget::Woodwind) => VoicePolicy {
                max_voices: 1,
                release_tail: muz_types::Seconds(0.),
            },
            _ => VoicePolicy::default(),
        }
    }
    pub fn target(&self) -> Option<PerformanceTarget> {
        self.version.target
    }
    pub fn name(&self) -> String {
        let part = &self.version.written.score.part_id;
        match self.version.target {
            None => format!("{part}/generic"),
            Some(PerformanceTarget::Woodwind) => format!("{part}/woodwind"),
            Some(PerformanceTarget::Strings(t)) => {
                let family = match t.family {
                    StringFamilyId::Violin => "violin",
                    StringFamilyId::Viola => "viola",
                    StringFamilyId::Cello => "cello",
                    StringFamilyId::Contrabass => "contrabass",
                };
                let extension = if t.low_extension { "/extended" } else { "" };
                format!("{part}/{family}/{}{extension}", t.players)
            }
        }
    }
    /// A failed physical plan is shared just like a successful one.
    pub fn performed(self) -> Result<&'a PerformedPart, &'a PerformError> {
        self.version
            .result
            .get_or_init(|| {
                crate::realize(
                    &self.version.written.score,
                    Some(&self.version.written.performance),
                    self.spine,
                    match self.version.target {
                        Some(PerformanceTarget::Strings(t)) => Some(t),
                        _ => None,
                    },
                    self.policy(),
                    self.markings,
                )
            })
            .as_ref()
    }
}

/// Instrument-specific performance decisions, independent of device state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PerformanceTarget {
    Strings(StringPlanTarget),
    Woodwind,
}

struct PartPlan<'a> {
    versions: BTreeMap<Option<PerformanceTarget>, Version<'a>>,
    generic_track: bool,
    markings: OnceLock<crate::string_plan::Markings>,
}

/// Stable track bindings and lazy projections. Borrowing the inputs prevents
/// stale performances after a score edit or a change of instrument.
#[derive(Clone)]
pub struct PerformancePlan<'a> {
    workspace: &'a CompiledWorkspace,
    topology: Cow<'a, SessionTopology>,
    parts: Arc<BTreeMap<&'a str, PartPlan<'a>>>,
    bindings: Arc<BTreeMap<String, (&'a str, Option<PerformanceTarget>)>>,
}

impl<'a> PerformancePlan<'a> {
    pub fn new(ws: &'a CompiledWorkspace, topology: &'a SessionTopology) -> Self {
        Self::build(ws, Cow::Borrowed(topology))
    }

    pub fn owned(ws: &'a CompiledWorkspace, topology: SessionTopology) -> Self {
        Self::build(ws, Cow::Owned(topology))
    }

    fn build(ws: &'a CompiledWorkspace, topology: Cow<'a, SessionTopology>) -> Self {
        let realization = |written, target| Version {
            written,
            target,
            result: OnceLock::new(),
        };
        let mut parts: BTreeMap<_, _> = ws
            .parts
            .iter()
            .map(|(id, part)| {
                (
                    id.as_str(),
                    PartPlan {
                        versions: BTreeMap::from([(None, realization(part.as_ref(), None))]),
                        generic_track: false,
                        markings: OnceLock::new(),
                    },
                )
            })
            .collect();
        let targets: BTreeMap<_, _> = topology
            .devices
            .iter()
            .filter_map(|d| {
                let target = if d.spec.type_id == muz_types::devices::param::synth_woodwind::TYPE_ID
                {
                    PerformanceTarget::Woodwind
                } else {
                    PerformanceTarget::Strings(string_target_for_device(d)?)
                };
                Some((d.node_id, target))
            })
            .collect();
        let mut bindings = BTreeMap::new();
        for track in &topology.tracks {
            let Some(id) = track.part_id.as_deref() else {
                continue;
            };
            let Some((key, written)) = ws.parts.get_key_value(id) else {
                continue;
            };
            let target = track
                .instrument_node
                .and_then(|node| targets.get(&node).copied());
            let part = parts.get_mut(id).expect("compiled part");
            part.generic_track |= target.is_none();
            part.versions
                .entry(target)
                .or_insert_with(|| realization(written, target));
            bindings.insert(track.track_id.clone(), (key.as_str(), target));
        }
        Self {
            workspace: ws,
            topology,
            parts: Arc::new(parts),
            bindings: Arc::new(bindings),
        }
    }

    pub fn workspace(&self) -> &'a CompiledWorkspace {
        self.workspace
    }
    pub fn topology(&self) -> &SessionTopology {
        &self.topology
    }
    pub fn into_topology(self) -> SessionTopology {
        self.topology.into_owned()
    }
    fn view<'p>(&'p self, part: &'p PartPlan<'a>, version: &'p Version<'a>) -> Realization<'p> {
        Realization {
            version,
            spine: &self.topology.spine,
            markings: &part.markings,
        }
    }

    pub fn generic(&self, part: &str) -> Option<Realization<'_>> {
        let p = self.parts.get(part)?;
        Some(self.view(p, &p.versions[&None]))
    }

    pub fn track(&self, track: &str) -> Option<Realization<'_>> {
        let &(id, target) = self.bindings.get(track)?;
        let p = &self.parts[id];
        Some(self.view(p, &p.versions[&target]))
    }

    /// Distinct versions heard on tracks, in stable technique order. An
    /// unrouted part is still checkable as a generic performance.
    pub fn audio(&self, part: &str) -> impl Iterator<Item = Realization<'_>> {
        self.parts.get(part).into_iter().flat_map(move |p| {
            p.versions
                .values()
                .filter(move |r| r.target.is_some() || p.generic_track || p.versions.len() == 1)
                .map(move |v| self.view(p, v))
        })
    }

    pub fn lowering_count(&self) -> usize {
        self.parts
            .values()
            .flat_map(|p| p.versions.values())
            .filter(|r| r.result.get().is_some())
            .count()
    }
}
