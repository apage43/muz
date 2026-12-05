//! Verification probes for the store: multi-file (spine-first) projects, directory targets,
//! and the shared-bus guard when the bus is declared in a different file from its feeders.

use crate::store::StoreError;
use crate::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use anyhow::Result;
use muz_proto::*;
use muz_score::LensEditError;
use muz_types::{LensError, ParamIdx};
use std::{fs, path::Path};
use tempfile::tempdir;

fn param(node: &str, id: &str, from: f32, to: f32) -> ChangeMutation {
    ChangeMutation::Param(ParamOverrideOp {
        node_path: node.into(),
        param: ParamIdx(0),
        param_id: id.into(),
        from_value: from,
        to_value: to,
    })
}

fn record(
    root: &Path,
    store: &CollaborationStore,
    mutations: Vec<ChangeMutation>,
) -> Result<ChangeRecord> {
    Ok(ChangeRecord::new(
        generate_ulid(),
        store.revision()?,
        compute_mz_tree_digest(root)?,
        "test",
        mutations,
    ))
}

fn store_error(err: &anyhow::Error) -> &StoreError {
    err.downcast_ref::<StoreError>()
        .unwrap_or_else(|| panic!("not a StoreError: {err:#}"))
}

/// A copy of the shipped multi-file example: `spine.mz` declares `band_bus`, which tracks in
/// `bass.mz`, `drums.mz` and `lead.mz` feed.
fn spine_project(root: &Path) -> Result<()> {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/polyrhythm_etude");
    for entry in fs::read_dir(example)? {
        let entry = entry?;
        fs::copy(entry.path(), root.join(entry.file_name()))?;
    }
    Ok(())
}

#[test]
fn track_edits_in_a_module_file_of_a_spine_project_apply() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    spine_project(root)?;
    let store = CollaborationStore::open(root)?;
    let change = record(
        root,
        &store,
        vec![param("bass_trk", "gain_db", -3.5, -4.25)],
    )?;
    store.stage_change(&change)?;
    assert_eq!(store.apply_staged_change(&change.ulid, 1, None)?, 1);
    assert!(fs::read_to_string(root.join("bass.mz"))?.contains("-> band_bus @ -4.25dB\n"));
    Ok(())
}

#[test]
fn a_spine_bus_fed_from_other_files_is_shared_whatever_file_the_record_targets() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    spine_project(root)?;
    let store = CollaborationStore::open(root)?;
    // A record staged against one part file still sees the whole spine-first piece.
    for target in [None, Some("bass.mz"), Some("spine.mz")] {
        let mut plain = record(root, &store, vec![param("band_bus", "gain_db", -1.0, -2.0)])?;
        plain.target_file = target.map(str::to_owned);
        store.stage_change(&plain)?;
        let err = store.apply_staged_change(&plain.ulid, 1, None).unwrap_err();
        assert!(
            matches!(
                store_error(&err),
                StoreError::Param {
                    source: LensEditError::Guard(LensError::SharedOwnerConflict { .. }),
                    ..
                }
            ),
            "{target:?}: {err:#}"
        );
        store.discard_staged_change(&plain.ulid)?;
    }
    let plain = record(root, &store, vec![param("band_bus", "gain_db", -1.0, -2.0)])?;
    store.stage_change(&plain)?;
    let mut acked = record(root, &store, vec![param("band_bus", "gain_db", -1.0, -2.0)])?;
    acked.acknowledged_shared_buses = vec!["band_bus".into()];
    store.replace_staged_change(&plain.ulid, &acked)?;
    store.apply_staged_change(&acked.ulid, 1, None)?;
    assert!(fs::read_to_string(root.join("spine.mz"))?.contains("-> master @ -2dB\n"));
    Ok(())
}

#[test]
fn a_directory_project_can_be_named_as_the_target() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::create_dir(root.join("etude"))?;
    spine_project(&root.join("etude"))?;
    let store = CollaborationStore::open(root)?;
    for target in ["etude", "etude/"] {
        let mut change = record(root, &store, vec![param("band_bus", "gain_db", -1.0, -2.0)])?;
        change.target_file = Some(target.into());
        let err = store
            .stage_change(&change)
            .and_then(|()| store.apply_staged_change(&change.ulid, 1, None).map(|_| ()));
        // Fed by three tracks in other files: the guard must see them.
        let err = err.unwrap_err();
        assert!(
            matches!(
                store_error(&err),
                StoreError::Param {
                    source: LensEditError::Guard(LensError::SharedOwnerConflict { .. }),
                    ..
                }
            ),
            "{target}: {err:#}"
        );
        store.discard_staged_change(&change.ulid)?;
    }
    let mut change = record(root, &store, vec![param("bass_trk", "gain_db", -3.5, -4.0)])?;
    change.target_file = Some("etude".into());
    store.stage_change(&change)?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    assert!(fs::read_to_string(root.join("etude/bass.mz"))?.contains("@ -4dB\n"));
    let mut root_target = record(root, &store, vec![])?;
    root_target.target_file = Some(".".into());
    // The root holds no piece of its own here, but naming it is well-formed.
    store.stage_change(&root_target)?;
    let mut outside = record(root, &store, vec![])?;
    outside.target_file = Some("../elsewhere".into());
    assert!(matches!(
        store_error(&store.stage_change(&outside).unwrap_err()),
        StoreError::TargetFile { .. }
    ));
    let mut hidden = record(root, &store, vec![])?;
    hidden.target_file = Some(".muzdesk".into());
    assert!(matches!(
        store_error(&store.stage_change(&hidden).unwrap_err()),
        StoreError::TargetFile { .. }
    ));
    Ok(())
}
