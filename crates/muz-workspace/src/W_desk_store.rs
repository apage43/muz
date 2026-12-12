//! Store writes keep the identity of the file they replace (DESIGN 23): mode, group (and owner
//! where permitted) and extended attributes survive the atomic rename, writes go through a
//! symlink to its target, and a hard-linked target is refused with a typed error.

use crate::store::StoreError;
use crate::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use anyhow::Result;
use muz_proto::*;
use muz_types::ParamIdx;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{fs, path::Path};
use tempfile::tempdir;

const PIECE: &str = "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:w | } }\n\
track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> master @ -2dB\n";

/// Stage and apply a fader move on `lead_trk` from -2 dB to -4 dB.
fn apply_fader(root: &Path) -> Result<(CollaborationStore, ChangeRecord, Result<u64>)> {
    let store = CollaborationStore::open(root)?;
    let change = ChangeRecord::new(
        generate_ulid(),
        store.revision()?,
        compute_mz_tree_digest(root)?,
        "test",
        vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "lead_trk".into(),
            param: ParamIdx(0),
            param_id: "gain_db".into(),
            from_value: -2.0,
            to_value: -4.0,
        })],
    );
    store.stage_change(&change)?;
    let applied = store.apply_staged_change(&change.ulid, 1, None);
    Ok((store, change, applied))
}

fn applied_text(path: &Path) -> Result<bool> {
    Ok(fs::read_to_string(path)?.contains("-> master @ -4dB\n"))
}

fn set_xattr(path: &Path, name: &str, value: &[u8]) -> std::io::Result<()> {
    let p = CString::new(path.as_os_str().as_bytes()).unwrap();
    let n = CString::new(name).unwrap();
    let r = unsafe {
        libc::setxattr(
            p.as_ptr(),
            n.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn get_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    let p = CString::new(path.as_os_str().as_bytes()).unwrap();
    let n = CString::new(name).unwrap();
    let mut buf = vec![0u8; 256];
    let r = unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    (r >= 0).then(|| {
        buf.truncate(r as usize);
        buf
    })
}

#[test]
fn W_desk_apply_keeps_the_mode_of_the_replaced_source() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let piece = root.join("piece.mz");
    fs::write(&piece, PIECE)?;
    fs::set_permissions(&piece, fs::Permissions::from_mode(0o640))?;
    let (_, _, applied) = apply_fader(root)?;
    applied?;
    assert!(applied_text(&piece)?);
    assert_eq!(fs::metadata(&piece)?.permissions().mode() & 0o7777, 0o640);
    // A read-only source stays read-only and is still rewritten.
    fs::set_permissions(&piece, fs::Permissions::from_mode(0o444))?;
    let store = CollaborationStore::open(root)?;
    let back = ChangeRecord::new(
        generate_ulid(),
        store.revision()?,
        compute_mz_tree_digest(root)?,
        "test",
        vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "lead_trk".into(),
            param: ParamIdx(0),
            param_id: "gain_db".into(),
            from_value: -4.0,
            to_value: -3.0,
        })],
    );
    store.stage_change(&back)?;
    store.apply_staged_change(&back.ulid, 1, None)?;
    assert!(fs::read_to_string(&piece)?.contains("-> master @ -3dB\n"));
    assert_eq!(fs::metadata(&piece)?.permissions().mode() & 0o7777, 0o444);
    Ok(())
}

#[test]
fn W_desk_apply_keeps_extended_attributes() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let piece = root.join("piece.mz");
    fs::write(&piece, PIECE)?;
    if let Err(e) = set_xattr(&piece, "user.mz.test", b"keep me") {
        eprintln!("skipped: the temporary filesystem has no user xattrs ({e})");
        return Ok(());
    }
    let (_, _, applied) = apply_fader(root)?;
    applied?;
    assert!(applied_text(&piece)?);
    assert_eq!(
        get_xattr(&piece, "user.mz.test").as_deref(),
        Some(&b"keep me"[..])
    );
    Ok(())
}

#[test]
fn W_desk_apply_keeps_the_group_of_the_replaced_source() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let piece = root.join("piece.mz");
    fs::write(&piece, PIECE)?;
    // A supplementary group of this process that differs from the file's group.
    let mut groups = vec![0 as libc::gid_t; 256];
    let n = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
    let own = fs::metadata(&piece)?.gid();
    let Some(&other) = groups[..n.max(0) as usize].iter().find(|g| **g != own) else {
        eprintln!("skipped: the process has no second group");
        return Ok(());
    };
    std::os::unix::fs::chown(&piece, None, Some(other))?;
    let (_, _, applied) = apply_fader(root)?;
    applied?;
    assert!(applied_text(&piece)?);
    let meta = fs::metadata(&piece)?;
    assert_eq!(meta.gid(), other);
    assert_eq!(meta.uid(), unsafe { libc::geteuid() });
    Ok(())
}

#[test]
fn W_desk_apply_writes_through_a_symlink_to_its_target() -> Result<()> {
    let dir = tempdir()?;
    let elsewhere = tempdir()?;
    let root = dir.path();
    let target = elsewhere.path().join("real.mz");
    fs::write(&target, PIECE)?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
    let link = root.join("piece.mz");
    std::os::unix::fs::symlink(&target, &link)?;
    let (_, _, applied) = apply_fader(root)?;
    applied?;
    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert_eq!(fs::read_link(&link)?, target);
    assert!(applied_text(&target)?);
    assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o7777, 0o600);
    // No temporary file is left beside the target.
    let names: Vec<_> = fs::read_dir(elsewhere.path())?
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("real.mz")]);
    Ok(())
}

#[test]
fn W_desk_apply_refuses_a_hard_linked_source_and_writes_nothing() -> Result<()> {
    let dir = tempdir()?;
    let elsewhere = tempdir()?;
    let root = dir.path();
    let piece = root.join("piece.mz");
    fs::write(&piece, PIECE)?;
    let alias = elsewhere.path().join("alias.mz");
    fs::hard_link(&piece, &alias)?;
    let (store, change, applied) = apply_fader(root)?;
    let err = applied.unwrap_err();
    match err.downcast_ref::<StoreError>() {
        Some(StoreError::HardLinked { file, links }) => {
            assert_eq!(file, Path::new("piece.mz"));
            assert_eq!(*links, 2);
        }
        _ => panic!("expected StoreError::HardLinked, got {err:#}"),
    }
    assert_eq!(
        err.downcast_ref::<StoreError>().unwrap().code(),
        "store.hard_linked"
    );
    assert!(err.to_string().contains("piece.mz"), "{err}");
    // Nothing was written: both names still share the original text, and the change is still
    // staged at the old revision.
    assert_eq!(fs::read_to_string(&piece)?, PIECE);
    assert_eq!(fs::read_to_string(&alias)?, PIECE);
    assert_eq!(fs::metadata(&piece)?.ino(), fs::metadata(&alias)?.ino());
    assert_eq!(store.revision()?, 0);
    assert!(store.list_changes()?.iter().any(|c| c.ulid == change.ulid));
    assert!(!root.join(".muzdesk/pending.json").exists());
    // Once the extra link is gone the same record applies.
    fs::remove_file(&alias)?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    assert!(applied_text(&piece)?);
    Ok(())
}
