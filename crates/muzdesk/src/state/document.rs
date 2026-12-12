//! The installed score and pending work have separate lifetimes. Replacing
//! source advances the generation. Committing a store edit advances revision.
use super::*;

#[derive(Clone, Debug)]
pub struct DeskDocument {
    pub workspace: CompiledWorkspace,
    pub topology: SessionTopology,
    pub project_root: Option<PathBuf>,
    pub compile_target_path: Option<PathBuf>,
    pub revision: u64,
    /// Bumped whenever the source workspace is replaced, so audition evaluations of an older
    /// source are recognised as stale.
    pub source_generation: u64,
    pub bars: muz_types::BarMap,
    pub(super) active_spine: Option<PathBuf>,
    /// A recompiled source waiting for the user to switch to it (auto-follow off).
    pub pending_workspace: Option<Box<PreparedSource>>,
}

#[derive(Clone, Debug, Default)]
pub struct PendingEdits {
    pub changes: Vec<ChangeCard>,
    pub(crate) rebase_conflicts: std::collections::BTreeMap<String, String>,
    /// Live audition of the pending records (see [`crate::audition`]).
    pub audition: LiveAudition,
    pub(crate) scope_reviews: std::collections::VecDeque<crate::desk_worker::ScopeReview>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StoreDelta {
    pub applied_elsewhere: bool,
    pub pending_changed: bool,
}

impl DeskDocument {
    pub(super) fn install(
        &mut self,
        workspace: CompiledWorkspace,
        topology: SessionTopology,
        spine: Option<PathBuf>,
    ) {
        self.bars = topology.spine.bar_map(None);
        self.active_spine = spine;
        self.topology = topology;
        self.workspace = workspace;
        self.pending_workspace = None;
        self.source_generation = self.source_generation.wrapping_add(1);
    }

    pub(super) fn applied(
        &mut self,
        edits: &mut PendingEdits,
        out: &crate::desk_worker::ApplyOutcome,
    ) {
        if out.in_memory {
            self.revision += out.applied.len() as u64;
            edits
                .changes
                .retain(|c| !out.applied.iter().any(|(id, _, _)| *id == c.record.ulid));
        } else if let Some((_, _, rev)) = out.applied.last() {
            self.revision = self.revision.max(*rev);
        }
    }

    /// A read begun before our own successful apply cannot roll back either
    /// revision or pending work. The scanner separately fences same-revision edits.
    pub(super) fn reconcile(
        &mut self,
        edits: &mut PendingEdits,
        view: crate::collab::StoreView,
    ) -> StoreDelta {
        if view.revision < self.revision {
            return StoreDelta::default();
        }
        let applied_elsewhere = view.revision > self.revision;
        self.revision = view.revision;
        let next = view
            .pending_changes
            .into_iter()
            .map(ChangeCard::from_record)
            .collect::<Vec<_>>();
        let pending_changed = next != edits.changes;
        if pending_changed {
            edits
                .rebase_conflicts
                .retain(|id, _| next.iter().any(|ch| &ch.record.ulid == id));
            edits.changes = next;
        }
        StoreDelta {
            applied_elsewhere,
            pending_changed,
        }
    }
}

impl PendingEdits {
    /// Replace a superseded record in place, returning the controls to restore.
    pub(super) fn stage(&mut self, card: ChangeCard, replaced: Option<&str>) -> Option<ChangeCard> {
        let control = single_param_control(&card.record);
        let slot = self.changes.iter_mut().find(|c| {
            replaced == Some(c.record.ulid.as_str())
                || (control.is_some() && single_param_control(&c.record) == control)
        });
        if let Some(slot) = slot {
            return Some(std::mem::replace(slot, card));
        }
        self.changes.push(card);
        None
    }

    /// A reset clears the control even if its old record was rebased.
    pub(super) fn withdraw(
        &mut self,
        ulids: &[String],
        reset: Option<&ControlKey>,
    ) -> Vec<ChangeCard> {
        let (removed, kept) = std::mem::take(&mut self.changes)
            .into_iter()
            .partition(|c| {
                ulids.contains(&c.record.ulid)
                    || (reset.is_some() && single_param_control(&c.record).as_ref() == reset)
            });
        self.changes = kept;
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collab::StoreView;

    fn source(name: &str) -> CompiledWorkspace {
        muz_score::compile_source_str(
            "piece.mz",
            &format!("piece {name}\nmeter 4/4\ntempo 120bpm\nform a:1\n"),
        )
        .unwrap()
    }

    #[test]
    fn rapid_source_refresh_and_stale_store_reads_have_independent_clocks() {
        let ws = source("before");
        let mut doc = DeskDocument {
            topology: (*ws.topology).clone(),
            bars: ws.topology.spine.bar_map(None),
            workspace: ws,
            project_root: None,
            compile_target_path: None,
            revision: 2,
            source_generation: 3,
            active_spine: None,
            pending_workspace: None,
        };
        let mut edits = PendingEdits::default();
        let change = ChangeRecord {
            ulid: "one".into(),
            base_revision: 2,
            base_tree_digest: "tree".into(),
            summary: String::new(),
            target_file: None,
            acknowledged_shared_buses: vec![],
            mutations: vec![],
        };
        edits.stage(ChangeCard::from_record(change.clone()), None);
        for name in ["middle", "after"] {
            let ws = source(name);
            let topology = (*ws.topology).clone();
            doc.install(ws, topology, None);
        }
        assert_eq!(doc.source_generation, 5);
        assert_eq!(doc.topology.piece_name, "after");
        assert_eq!(doc.revision, 2);
        assert_eq!(
            doc.reconcile(
                &mut edits,
                StoreView {
                    revision: 1,
                    pending_changes: vec![]
                }
            ),
            StoreDelta::default()
        );
        assert_eq!(edits.changes[0].record, change);
        let delta = doc.reconcile(
            &mut edits,
            StoreView {
                revision: 3,
                pending_changes: vec![],
            },
        );
        assert!(delta.applied_elsewhere && delta.pending_changed);
        assert_eq!(doc.revision, 3);
        assert!(edits.changes.is_empty());
        doc.reconcile(
            &mut edits,
            StoreView {
                revision: 2,
                pending_changes: vec![change],
            },
        );
        assert!(edits.changes.is_empty());
        assert_eq!(doc.revision, 3);
        assert_eq!(doc.source_generation, 5);
    }
}
