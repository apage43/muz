//! Change-record lifecycle operations the desk needs on top of stage/apply/rebase:
//! replacing a pending record with a newer one, withdrawing a pending record, and
//! listing what is still pending. Record files stay immutable; only `state.toml` moves.

use super::*;

impl CollaborationStore {
    /// Records that are neither applied nor superseded, oldest first.
    pub fn list_pending_changes(&self) -> Result<Vec<ChangeRecord>> {
        let _lock = self.lock()?;
        let state = self.state()?;
        Ok(self
            .list::<ChangeRecord>("changes")?
            .into_iter()
            .filter(|c| !state.applied.contains(&c.ulid) && !state.superseded.contains_key(&c.ulid))
            .collect())
    }

    /// Stages `replacement` and marks the pending record `old_id` superseded by it in one
    /// journaled commit. Fails with `store.applied` or `store.superseded` when `old_id` is
    /// no longer pending, and with `store.collision` when `replacement.ulid` already exists
    /// with different contents.
    pub fn replace_staged_change(&self, old_id: &str, replacement: &ChangeRecord) -> Result<()> {
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let _: ChangeRecord = read(&self.record_path("changes", old_id)?)?;
        ensure!(valid(&replacement.ulid), "store.ulid");
        ensure!(replacement.ulid != old_id, "store.collision");
        ensure!(!state.applied.contains(old_id), "store.applied");
        ensure!(!state.superseded.contains_key(old_id), "store.superseded");
        state
            .superseded
            .insert(old_id.to_owned(), replacement.ulid.clone());
        let updates = vec![Update {
            path: Path::new(".muzdesk/changes").join(format!("{}.toml", replacement.ulid)),
            contents: toml::to_string(replacement)?,
        }];
        self.commit(&state, updates, &digest(&tree(&self.root)?))
    }

    /// Marks the pending record `id` superseded with no replacement (an empty replacement
    /// id), so it can no longer be applied or rebased and is not listed as pending.
    /// Withdrawing an already superseded record is a no-op; an applied record fails with
    /// `store.applied`.
    pub fn withdraw_staged_change(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let _: ChangeRecord = read(&self.record_path("changes", id)?)?;
        ensure!(!state.applied.contains(id), "store.applied");
        if state.superseded.contains_key(id) {
            return Ok(());
        }
        state.superseded.insert(id.to_owned(), String::new());
        self.commit(&state, Vec::new(), &digest(&tree(&self.root)?))
    }

    /// The source files `changes` would produce, applied in order to an in-memory copy of
    /// the current tree through the same anchor resolution `apply_staged_change` uses.
    /// Nothing is written and the revision does not move. A record that cannot be applied
    /// leaves the copy as it was and is listed in `failures` with its store error; later
    /// records still apply. Base revision and digest are not checked: a preview always
    /// runs against the tree as it is now.
    pub fn preview_changes(&self, changes: &[ChangeRecord]) -> Result<ChangePreview> {
        let mut files = {
            let _lock = self.lock()?;
            tree(&self.root)?
        };
        let mut changed = BTreeSet::new();
        let mut failures = Vec::new();
        for change in changes {
            match self.resolve(&files, change) {
                Ok(updates) => {
                    for Update { path, contents } in updates {
                        if let Some(entry) = files.iter_mut().find(|(p, _)| *p == path) {
                            entry.1 = contents.into_bytes();
                        }
                        changed.insert(path);
                    }
                }
                Err(e) => failures.push((change.ulid.clone(), e.to_string())),
            }
        }
        let files = files
            .into_iter()
            .filter(|(p, _)| changed.contains(p))
            .map(|(p, data)| Ok((p, String::from_utf8(data)?)))
            .collect::<Result<_>>()?;
        Ok(ChangePreview { files, failures })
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
                node_path: "level".into(),
                param: ParamIdx(0),
                param_id: "level".into(),
                from_value: 0.25,
                to_value,
            })],
        }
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

        assert_eq!(store.list_pending_changes()?, [second.clone()]);
        assert_eq!(store.list_changes()?.len(), 2, "record files are immutable");
        assert_eq!(store.load_change(&first.ulid)?, first);
        assert_eq!(
            store
                .apply_staged_change(&first.ulid, 1, None)
                .unwrap_err()
                .to_string(),
            "store.superseded"
        );
        // A superseded record cannot be replaced a second time.
        assert_eq!(
            store
                .replace_staged_change(&first.ulid, &record(root, 0.9))
                .unwrap_err()
                .to_string(),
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
        assert_eq!(store.list_pending_changes()?, [kept.clone()]);
        assert!(
            root.join(".muzdesk/changes")
                .join(format!("{}.toml", dropped.ulid))
                .is_file()
        );
        assert_eq!(
            store
                .apply_staged_change(&dropped.ulid, 1, None)
                .unwrap_err()
                .to_string(),
            "store.superseded"
        );
        assert_eq!(store.apply_staged_change(&kept.ulid, 1, None)?, 1);
        assert_eq!(
            store
                .withdraw_staged_change(&kept.ulid)
                .unwrap_err()
                .to_string(),
            "store.applied"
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
            node_path: "nowhere".into(),
            param: ParamIdx(0),
            param_id: "nowhere".into(),
            from_value: 0.0,
            to_value: 1.0,
        })];
        let mut other = record(root, 0.3);
        other.mutations = vec![ChangeMutation::Param(ParamOverrideOp {
            node_path: "other".into(),
            param: ParamIdx(0),
            param_id: "other".into(),
            from_value: 0.1,
            to_value: 0.3,
        })];
        // A later record on the same anchor sees the earlier record's edit.
        let second = record(root, 0.75);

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
        assert_eq!(
            preview.failures,
            vec![(missing.ulid.clone(), "store.missing_anchor".to_owned())]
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
