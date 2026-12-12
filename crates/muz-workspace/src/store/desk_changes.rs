//! Change-record helpers the desk uses on top of stage/replace/discard/apply:
//! withdrawing a pending record idempotently, listing what is still pending, and
//! previewing what a list of records would write without writing it.

use super::*;

impl CollaborationStore {
    /// Records that are neither applied, superseded nor discarded, oldest first (the same
    /// list as [`Self::list_changes`], kept for the desk's callers).
    pub fn list_pending_changes(&self) -> Result<Vec<ChangeRecord>> {
        self.list_changes()
    }

    /// Withdraws the pending record `id` without applying it, through
    /// [`Self::discard_staged_change`]. Withdrawing a record that is already superseded or
    /// discarded is a no-op; an applied record fails with `store.not_staged`.
    pub fn withdraw_staged_change(&self, id: &str) -> Result<()> {
        match self.change_status(id)? {
            ChangeStatus::Superseded { .. } | ChangeStatus::Discarded => Ok(()),
            ChangeStatus::Applied => Err(StoreError::NotStaged { id: id.to_owned() }.into()),
            ChangeStatus::Staged => self.discard_staged_change(id),
        }
    }

    /// Resolve a gesture before staging. Unapproved multi-control changes
    /// return their exact proposed scope so a caller can offer a choice.
    pub fn review_param(&self, change: &ChangeRecord) -> Result<Option<Box<ParamImpact>>> {
        let _lock = self.lock()?;
        let target = self.check_target_file(change)?;
        let files = self.source_files(target.as_deref(), false)?;
        match self.resolve(&files, change) {
            Ok(_) => Ok(None),
            Err(error) => match error.downcast_ref::<StoreError>() {
                Some(StoreError::Param {
                    source: LensEditError::ScopeRequired(impact),
                    ..
                }) => Ok(Some(impact.clone())),
                _ => Err(error),
            },
        }
    }

    /// The source files `changes` would produce, applied in order to an in-memory copy of
    /// the current tree through the same anchor resolution `apply_staged_change` uses.
    /// Nothing is written and the revision does not move. A record that cannot be applied
    /// leaves the copy as it was and is listed in `failures` with its store error; later
    /// records still apply. A preview uses the current tree. A changed digest is
    /// acceptable when the stored reference, control scope and passage still agree.
    pub fn preview_changes(&self, changes: &[ChangeRecord]) -> Result<ChangePreview> {
        let _lock = self.lock()?;
        let state = self.state()?;
        let mut snapshots = BTreeMap::new();
        // Edits so far, resolved on top of the tree as it is on disk so every record compiles
        // against the sources the earlier records produced.
        let mut edits: BTreeMap<PathBuf, String> = BTreeMap::new();
        let mut failures = Vec::new();
        for change in changes {
            let mut resolve = || -> Result<_> {
                let target = self.check_target_file(change)?;
                let snapshot = match snapshots.entry(target) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let files = self.source_files(entry.key().as_deref(), false)?;
                        entry.insert(files)
                    }
                };
                let resolved = self.resolve_over(snapshot, change, edits.clone())?;
                state.compare(
                    change,
                    &resolved.reviewed,
                    digest(snapshot) != change.base_tree_digest,
                )?;
                Ok(resolved.writes)
            };
            match resolve() {
                Ok(updates) => {
                    edits = updates
                        .into_iter()
                        .filter(|u| !u.remove)
                        .map(|u| (u.path, u.contents))
                        .collect();
                }
                Err(e) => failures.push((change.ulid.clone(), e.to_string())),
            }
        }
        Ok(ChangePreview {
            files: edits.into_iter().collect(),
            failures,
        })
    }
}

/// What [`CollaborationStore::preview_changes`] computed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangePreview {
    /// Every `.mz` file the applied records changed, relative to the project root, with
    /// its new contents.
    pub files: Vec<(PathBuf, String)>,
    /// `(record ulid, store error)` for each record that could not be applied, in order.
    pub failures: Vec<(String, String)>,
}

#[cfg(test)]
#[allow(non_snake_case)]
mod D_desk_store_tests {
    use super::*;
    use muz_types::ParamIdx;

    fn record(root: &Path, to_value: f32) -> ChangeRecord {
        ChangeRecord {
            ulid: generate_ulid(),
            base_revision: 0,
            base_tree_digest: crate::compute_mz_tree_digest(root).unwrap(),
            summary: String::new(),
            mutations: vec![ChangeMutation::Param(ParamOverrideOp {
                scope: None,
                node_path: "level".into(),
                param: ParamIdx(0),
                param_id: "level".into(),
                from_value: 0.25,
                to_value,
            })],
            target_file: None,
            acknowledged_shared_buses: Vec::new(),
        }
    }

    fn code(err: anyhow::Error) -> &'static str {
        err.downcast_ref::<StoreError>()
            .unwrap_or_else(|| panic!("not a StoreError: {err:#}"))
            .code()
    }

    #[test]
    fn D_desk_replace_supersedes_old_record_and_keeps_both_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("a.mz"), "let level = 25%\n")?;
        let store = CollaborationStore::open(root)?;
        let first = record(root, 0.5);
        store.stage_change(&first)?;
        let second = record(root, 0.75);
        store.replace_staged_change(&first.ulid, &second)?;

        assert_eq!(store.list_pending_changes()?, std::slice::from_ref(&second));
        assert_eq!(store.change_history()?.len(), 2, "record files are kept");
        assert_eq!(store.load_change(&first.ulid)?, first);
        assert_eq!(
            code(store.apply_staged_change(&first.ulid, 1, None).unwrap_err()),
            "store.superseded"
        );
        // A superseded record cannot be replaced a second time.
        assert_eq!(
            code(
                store
                    .replace_staged_change(&first.ulid, &record(root, 0.9))
                    .unwrap_err()
            ),
            "store.superseded"
        );
        assert_eq!(store.apply_staged_change(&second.ulid, 1, None)?, 1);
        assert_eq!(fs::read_to_string(root.join("a.mz"))?, "let level = 75%\n");
        assert!(store.list_pending_changes()?.is_empty());
        Ok(())
    }

    #[test]
    fn D_desk_withdraw_hides_pending_record_and_refuses_applied_ones() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("a.mz"), "let level = 25%\n")?;
        let store = CollaborationStore::open(root)?;
        let dropped = record(root, 0.5);
        let kept = record(root, 0.6);
        store.stage_change(&dropped)?;
        store.stage_change(&kept)?;
        store.withdraw_staged_change(&dropped.ulid)?;
        store.withdraw_staged_change(&dropped.ulid)?;
        assert_eq!(store.list_pending_changes()?, std::slice::from_ref(&kept));
        assert!(
            root.join(".muzdesk/changes/discarded")
                .join(format!("{}.toml", dropped.ulid))
                .is_file()
        );
        assert_eq!(
            code(
                store
                    .apply_staged_change(&dropped.ulid, 1, None)
                    .unwrap_err()
            ),
            "store.discarded"
        );
        assert_eq!(store.apply_staged_change(&kept.ulid, 1, None)?, 1);
        assert_eq!(
            code(store.withdraw_staged_change(&kept.ulid).unwrap_err()),
            "store.not_staged"
        );
        assert_eq!(
            store.revision()?,
            1,
            "withdrawing never advances the revision"
        );
        Ok(())
    }

    #[test]
    fn D_desk_preview_applies_like_apply_across_files_and_writes_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("a.mz"), "let level = 25%\n")?;
        fs::create_dir_all(root.join("parts"))?;
        fs::write(root.join("parts/b.mz"), "let other = 10%\n")?;
        let store = CollaborationStore::open(root)?;
        let first = record(root, 0.5);
        let mut missing = record(root, 0.4);
        missing.mutations = vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "nowhere".into(),
            param: ParamIdx(0),
            param_id: "nowhere".into(),
            from_value: 0.0,
            to_value: 1.0,
        })];
        let mut other = record(root, 0.3);
        other.mutations = vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "other".into(),
            param: ParamIdx(0),
            param_id: "other".into(),
            from_value: 0.1,
            to_value: 0.3,
        })];
        // A later record on the same anchor sees the earlier record's edit (its source value
        // is what the first record wrote).
        let mut second = record(root, 0.75);
        if let ChangeMutation::Param(p) = &mut second.mutations[0] {
            p.from_value = 0.5;
        }

        let preview = store.preview_changes(&[
            first.clone(),
            missing.clone(),
            other.clone(),
            second.clone(),
        ])?;
        assert_eq!(
            preview.files,
            vec![
                (PathBuf::from("a.mz"), "let level = 75%\n".to_owned()),
                (PathBuf::from("parts/b.mz"), "let other = 30%\n".to_owned()),
            ]
        );
        assert_eq!(preview.failures.len(), 1, "{:?}", preview.failures);
        assert_eq!(preview.failures[0].0, missing.ulid);
        assert!(
            preview.failures[0].1.starts_with("store.missing_anchor"),
            "{:?}",
            preview.failures
        );
        assert_eq!(fs::read_to_string(root.join("a.mz"))?, "let level = 25%\n");
        assert_eq!(
            fs::read_to_string(root.join("parts/b.mz"))?,
            "let other = 10%\n"
        );
        assert_eq!(store.revision()?, 0);

        // What apply writes for the same record is what the preview showed.
        store.stage_change(&other)?;
        store.apply_staged_change(&other.ulid, 1, None)?;
        assert_eq!(
            fs::read_to_string(root.join("parts/b.mz"))?,
            "let other = 30%\n"
        );
        Ok(())
    }
}
