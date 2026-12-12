//! Resolve the audio needed by the same rules the report will evaluate.
use super::*;
use std::collections::BTreeSet;

#[derive(Default, Debug, PartialEq, Eq)]
pub struct AcousticCapture {
    pub tracks: BTreeSet<String>,
    pub buses: BTreeSet<String>,
    /// Reference WAVs are keyed by the written target, even for a part.
    pub references: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Signal<'a> {
    Master,
    Track(&'a str),
    Bus(&'a str),
}

impl<'a> Signal<'a> {
    pub(super) fn resolve(
        topology: &'a SessionTopology,
        target: &'a str,
    ) -> Result<Self, GateUnevaluated> {
        if target == "master" {
            return Ok(Self::Master);
        }
        if topology.buses.iter().any(|b| b.bus_id == target) {
            return Ok(Self::Bus(target));
        }
        match target_tracks(topology, target).as_slice() {
            [only] => Ok(Self::Track(&only.track_id)),
            [] => Err(GateUnevaluated::NotRendered),
            _ => Err(GateUnevaluated::PartNotOnOneTrack),
        }
    }
}

impl AcousticCapture {
    /// Pass a resolved occurrence ID or None for the whole piece. Master is
    /// always available. Leave unresolved declarations for the report.
    pub fn for_render(topology: &SessionTopology, section: Option<&str>) -> Self {
        let mut capture = Self::default();
        for decl in &topology.gates {
            let Ok(signal) = Signal::resolve(topology, &decl.target) else {
                continue;
            };
            for rule in decl.rules.iter().filter(|r| in_scope(r, section)) {
                match signal {
                    Signal::Track(id) => {
                        capture.tracks.insert(id.to_owned());
                    }
                    Signal::Bus(id) => {
                        capture.buses.insert(id.to_owned());
                    }
                    Signal::Master => {}
                }
                if matches!(rule, GateRule::StemNull { .. }) {
                    capture.references.insert(decl.target.clone());
                }
            }
        }
        capture
    }
}

pub(super) fn in_scope(rule: &GateRule, section: Option<&str>) -> bool {
    rule.scope().is_some_and(|scope| scope.applies_to(section))
}
