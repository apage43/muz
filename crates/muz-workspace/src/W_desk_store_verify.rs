//! Verification of the store-identity and apply-narrowing work on inputs its first tests did
//! not cover: symlink chains, a symlink to a hard-linked file, and spine-first pieces whose part
//! files refer to names declared in other part files (valid under a whole-piece compile).

use crate::store::StoreError;
use crate::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use anyhow::Result;
use muz_proto::*;
use muz_types::ParamIdx;
use std::os::unix::fs::{MetadataExt, symlink};
use std::{fs, path::Path};
use tempfile::tempdir;

const PIECE: &str = "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:w | } }\n\
track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> master @ -2dB\n";

fn fader(
    root: &Path,
    target: Option<&str>,
    node: &str,
    from: f32,
    to: f32,
) -> Result<ChangeRecord> {
    let store = CollaborationStore::open(root)?;
    let mut change = ChangeRecord::new(
        generate_ulid(),
        store.revision()?,
        compute_mz_tree_digest(root)?,
        "test",
        vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: node.into(),
            param: ParamIdx(0),
            param_id: "gain_db".into(),
            from_value: from,
            to_value: to,
        })],
    );
    change.target_file = target.map(str::to_owned);
    Ok(change)
}

fn stage_and_apply(root: &Path, change: &ChangeRecord) -> Result<u64> {
    let store = CollaborationStore::open(root)?;
    store.stage_change(change)?;
    store.apply_staged_change(&change.ulid, 1, None)
}

#[test]
fn W_desk_apply_writes_through_a_chain_of_symlinks_and_keeps_every_link() -> Result<()> {
    let dir = tempdir()?;
    let elsewhere = tempdir()?;
    let root = dir.path();
    let real = elsewhere.path().join("real.mz");
    fs::write(&real, PIECE)?;
    let middle = elsewhere.path().join("middle.mz");
    symlink(&real, &middle)?;
    let link = root.join("piece.mz");
    symlink(&middle, &link)?;
    stage_and_apply(root, &fader(root, None, "lead_trk", -2.0, -4.0)?)?;
    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert!(fs::symlink_metadata(&middle)?.file_type().is_symlink());
    assert_eq!(fs::read_link(&link)?, middle);
    assert!(fs::read_to_string(&real)?.contains("-> master @ -4dB\n"));
    Ok(())
}

#[test]
fn W_desk_apply_refuses_a_symlink_to_a_hard_linked_file() -> Result<()> {
    let dir = tempdir()?;
    let elsewhere = tempdir()?;
    let root = dir.path();
    let real = elsewhere.path().join("real.mz");
    fs::write(&real, PIECE)?;
    fs::hard_link(&real, elsewhere.path().join("alias.mz"))?;
    symlink(&real, root.join("piece.mz"))?;
    let err = stage_and_apply(root, &fader(root, None, "lead_trk", -2.0, -4.0)?).unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<StoreError>(),
            Some(StoreError::HardLinked { links: 2, .. })
        ),
        "{err:#}"
    );
    assert_eq!(fs::read_to_string(&real)?, PIECE);
    assert_eq!(fs::metadata(&real)?.nlink(), 2);
    Ok(())
}

const SPINE: &str = "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n";

/// A spine-first piece in which `lead.mz` routes its track to a bus declared in `buses.mz` and
/// plays a part declared in `parts.mz`: valid when the piece compiles as a whole, but neither
/// name is visible to `lead.mz` compiled alone with its spine.
fn cross_file_piece(root: &Path) -> Result<()> {
    fs::write(root.join("spine.mz"), SPINE)?;
    fs::write(
        root.join("buses.mz"),
        "bus band_bus = [comp(ratio = 2)] -> master @ -1dB\n",
    )?;
    fs::write(
        root.join("parts.mz"),
        "part lead in a : Poly { score { | c4:w | } }\n",
    )?;
    fs::write(
        root.join("lead.mz"),
        "track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> band_bus @ -2dB\n",
    )?;
    muz_score::compile_target(root).map_err(|d| anyhow::anyhow!("{d:?}"))?;
    Ok(())
}

#[test]
fn W_desk_a_track_edit_in_a_file_that_uses_other_part_files_still_applies() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    cross_file_piece(root)?;
    stage_and_apply(root, &fader(root, Some("."), "lead_trk", -2.0, -4.0)?)?;
    assert!(fs::read_to_string(root.join("lead.mz"))?.contains("-> band_bus @ -4dB\n"));
    // The stale-value check still holds on that path.
    let stale = fader(root, Some("."), "lead_trk", -2.0, -6.0)?;
    let err = stage_and_apply(root, &stale).unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<StoreError>(),
            Some(StoreError::Param { .. })
        ),
        "{err:#}"
    );
    assert!(fs::read_to_string(root.join("lead.mz"))?.contains("-> band_bus @ -4dB\n"));
    Ok(())
}

#[test]
fn W_desk_a_track_declared_in_the_spine_with_its_part_elsewhere_still_applies() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("spine.mz"),
        format!("{SPINE}track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> master @ -2dB\n"),
    )?;
    fs::write(
        root.join("lead.mz"),
        "part lead in a : Poly { score { | c4:w | } }\n",
    )?;
    muz_score::compile_target(root).map_err(|d| anyhow::anyhow!("{d:?}"))?;
    stage_and_apply(root, &fader(root, Some("."), "lead_trk", -2.0, -4.0)?)?;
    assert!(fs::read_to_string(root.join("spine.mz"))?.contains("-> master @ -4dB\n"));
    Ok(())
}

#[test]
fn W_desk_a_track_edit_whose_chain_uses_a_spine_let_still_applies() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    cross_file_piece(root)?;
    fs::write(
        root.join("spine.mz"),
        format!("{SPINE}let lead_cut = 1.8kHz\n"),
    )?;
    fs::write(
        root.join("lead.mz"),
        "track lead_trk = lead -> synth.studio(cutoff = lead_cut) -> band_bus @ -2dB\n",
    )?;
    muz_score::compile_target(root).map_err(|d| anyhow::anyhow!("{d:?}"))?;
    stage_and_apply(root, &fader(root, Some("."), "lead_trk", -2.0, -4.0)?)?;
    assert!(fs::read_to_string(root.join("lead.mz"))?.contains("-> band_bus @ -4dB\n"));
    Ok(())
}

#[test]
fn W_desk_a_dangling_source_symlink_is_reported_by_name() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    symlink(root.join("gone.mz"), root.join("stale.mz"))?;
    let err = compute_mz_tree_digest(root).unwrap_err();
    assert!(err.to_string().contains("stale.mz"), "{err}");
    fs::remove_file(root.join("stale.mz"))?;
    fs::create_dir(root.join("dir.mz"))?;
    symlink(root.join("dir.mz"), root.join("linked.mz"))?;
    let err = compute_mz_tree_digest(root).unwrap_err();
    assert!(err.to_string().contains("linked.mz"), "{err}");
    Ok(())
}
