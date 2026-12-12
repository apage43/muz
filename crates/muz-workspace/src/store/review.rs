//! Persist what a pending edit was allowed to touch, independently of file
//! offsets. The digest fences publication. This comparison fences re-targeting.
use super::*;
use muz_score::ScoreEvent;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Reviewed {
    proposal: String,
    source: String,
    affected: Vec<String>,
}

impl Reviewed {
    pub(super) fn capture(
        ws: &CompiledWorkspace,
        mutation: &ChangeMutation,
        reference: Option<String>,
    ) -> Self {
        match mutation {
            ChangeMutation::Param(op) => {
                let nodes = match &op.scope {
                    Some(ParamScope::Linked(impact)) => impact
                        .controls
                        .iter()
                        .map(|c| (c.node_path.as_str(), c.param_id.as_str()))
                        .collect(),
                    _ => vec![(op.node_path.as_str(), op.param_id.as_str())],
                };
                let mut affected = Vec::new();
                let t = &ws.topology;
                for (path, id) in nodes {
                    let root = path.split('.').next().unwrap_or(path);
                    let device = t
                        .devices
                        .iter()
                        .find(|d| d.path == path)
                        .map_or("control", |d| d.spec.type_id.as_str());
                    affected.push(format!("{path}.{id} ({device})"));
                    if t.buses.iter().any(|b| b.bus_id == root) {
                        for (track, part) in muz_score::lens::bus_inputs(t, root) {
                            affected.push(format!("{track} ({part}) → {root}"));
                        }
                    } else if let Some(track) = t.tracks.iter().find(|tr| tr.track_id == root)
                        && let Some(part) = &track.part_id
                    {
                        affected.push(format!("{root} plays {part}"));
                    }
                }
                Self {
                    proposal: format!(
                        "{}.{} {} → {}",
                        op.node_path, op.param_id, op.from_value, op.to_value
                    ),
                    source: reference
                        .map_or_else(|| "direct value".into(), |r| format!("reference {r}")),
                    affected,
                }
            }
            ChangeMutation::Score(op) => {
                let mut affected = Vec::new();
                let mut incoming = 0;
                let mut outgoing = 0;
                if let Some(part) = ws.parts.get(&op.part_id) {
                    let events = &part.score.events;
                    // Use musical values, not definition IDs. Moving a part to
                    // another file leaves the same passage and boundary intact.
                    let ties: BTreeSet<_> = events
                        .iter()
                        .flat_map(|ScoreEvent::Voicing { tones, .. }| {
                            tones
                                .iter()
                                .filter_map(|t| t.tie_from.map(|tie| tie.prev_tone.0))
                        })
                        .collect();
                    for ScoreEvent::Voicing {
                        at,
                        dur,
                        tones,
                        gate,
                        ..
                    } in events
                    {
                        let end = at.0 + dur.0;
                        if at.0 > op.span.end.0 || end < op.span.start.0 {
                            continue;
                        }
                        for t in tones {
                            let tied = ties.contains(&t.id.0);
                            let crosses =
                                |line: i64| at.0 < line && (end > line || (end == line && tied));
                            let entering = crosses(op.span.start.0);
                            let leaving = crosses(op.span.end.0);
                            if entering {
                                incoming += 1;
                            }
                            if leaving {
                                outgoing += 1;
                            }
                            if entering || leaving || (op.span.start <= *at && *at < op.span.end) {
                                affected.push(format!(
                                    "{}+{} {:?} velocity {} gate {gate} ties {} → {tied}",
                                    at.0,
                                    dur.0,
                                    t.pitch,
                                    t.velocity,
                                    t.tie_from.is_some()
                                ));
                            }
                        }
                    }
                }
                Self {
                    proposal: format!(
                        "{} · {}..{} · {} notes",
                        op.part_id,
                        op.span.start.0,
                        op.span.end.0,
                        op.notes.len()
                    ),
                    source: format!("{incoming} incoming, {outgoing} outgoing holds"),
                    affected,
                }
            }
        }
    }

    fn describe(&self) -> String {
        let mut text = self.source.clone();
        for item in self.affected.iter().take(8) {
            text.push_str(" · ");
            text.push_str(item);
        }
        if self.affected.len() > 8 {
            text.push_str(&format!(" · {} more", self.affected.len() - 8));
        }
        text
    }
}

pub(super) struct Resolution {
    pub writes: Vec<Update>,
    pub reviewed: Vec<Reviewed>,
}

impl State {
    pub(super) fn compare(
        &self,
        change: &ChangeRecord,
        current: &[Reviewed],
        stale: bool,
    ) -> Result<()> {
        let Some(previous) = self.reviewed.get(&change.ulid) else {
            ensure!(
                !stale || current.is_empty(),
                "No stored preview for this source. Preview the edit again before staging it on a different source."
            );
            return Ok(());
        };
        ensure!(
            previous.len() == current.len(),
            "The edit list changed. Preview the new proposal."
        );
        for (old, new) in previous.iter().zip(current) {
            if old != new {
                let detail = (8..old.affected.len().max(new.affected.len()))
                    .find(|&i| old.affected.get(i) != new.affected.get(i))
                    .map(|i| {
                        let before = old.affected.get(i).map_or("absent", String::as_str);
                        let after = new.affected.get(i).map_or("absent", String::as_str);
                        format!("\nChanged · {before} → {after}")
                    })
                    .unwrap_or_default();
                anyhow::bail!(
                    "Proposed · {}\nReviewed · {}\nCurrent · {}{detail}\nPreview the current source and stage a new edit.",
                    old.proposal,
                    old.describe(),
                    new.describe()
                );
            }
        }
        Ok(())
    }
}
