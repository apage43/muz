//! A change's base digest covers the files its target loads (N5), and the store applies fader
//! edits through a level reference at the referenced literal (A6, DESIGN 40).

use crate::store::StoreError;
use crate::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use anyhow::Result;
use muz_proto::*;
use muz_score::LensEditError;
use muz_types::ParamIdx;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn piece(name: &str, level: &str) -> String {
    format!(
        "piece {name}\nmeter 4/4\ntempo 120bpm\nform verse:1\n\
let levels = {{ lead: -6dB }} // trailing comment on let\n\
part lead in verse : Poly {{ score {{ | e4:w | }} }}\n\
track lead_trk = lead -> synth.studio() -> master @ levels.lead, pan = 0.2\n\
track pad_trk = lead -> synth.studio(cutoff = 900Hz) -> master @ {level} // fader comment\n"
    )
}

fn fader(
    store: &CollaborationStore,
    target: &str,
    node: &str,
    from: f32,
    to: f32,
) -> Result<ChangeRecord> {
    let mut record = ChangeRecord::new(
        generate_ulid(),
        store.revision()?,
        store.base_digest(Some(target))?,
        "fader",
        vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: node.into(),
            param: ParamIdx(0),
            param_id: "gain_db".into(),
            from_value: from,
            to_value: to,
        })],
    );
    record.target_file = Some(target.into());
    Ok(record)
}

fn is_dirty(err: &anyhow::Error) -> bool {
    err.downcast_ref::<FenceError>() == Some(&FenceError::DirtySourceTreeMismatch)
}

fn append(path: &Path, text: &str) -> Result<()> {
    let mut src = fs::read_to_string(path)?;
    src.push_str(text);
    fs::write(path, src)?;
    Ok(())
}

#[test]
fn X_desk_editing_a_sibling_piece_does_not_make_a_change_stale() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("a.mz"), piece("probe", "-4dB"))?;
    fs::write(root.join("b.mz"), piece("probe_b", "-3dB"))?;
    let store = CollaborationStore::open(root)?;
    let change = fader(&store, "a.mz", "pad_trk", -4.0, -5.0)?;
    assert_ne!(change.base_tree_digest, compute_mz_tree_digest(root)?);
    store.stage_change(&change)?;
    append(&root.join("b.mz"), "// unrelated edit\n")?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    assert!(fs::read_to_string(root.join("a.mz"))?.contains("master @ -5dB // fader comment"));
    assert_eq!(
        fs::read_to_string(root.join("b.mz"))?,
        piece("probe_b", "-3dB") + "// unrelated edit\n"
    );
    Ok(())
}

#[test]
fn X_desk_editing_the_target_or_a_file_it_imports_still_makes_a_change_stale() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("lib.mz"), "let unused = 1\n")?;
    fs::write(
        root.join("a.mz"),
        format!("use \"lib.mz\"\n{}", piece("probe", "-4dB")),
    )?;
    let store = CollaborationStore::open(root)?;
    for (file, edit) in [("a.mz", "// edit\n"), ("lib.mz", "// edit\n")] {
        let change = fader(&store, "a.mz", "pad_trk", -4.0, -5.0)?;
        store.stage_change(&change)?;
        append(&root.join(file), edit)?;
        let err = store
            .apply_staged_change(&change.ulid, 1, None)
            .unwrap_err();
        assert!(is_dirty(&err), "{file}: {err:#}");
        store.discard_staged_change(&change.ulid)?;
    }
    // A new file the piece does not load leaves the change applicable.
    let change = fader(&store, "a.mz", "pad_trk", -4.0, -5.0)?;
    store.stage_change(&change)?;
    fs::write(root.join("more.mz"), "let more = 2\n")?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    Ok(())
}

#[test]
fn X_desk_a_spine_piece_shares_one_base_across_its_part_files() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("spine.mz"),
        "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n",
    )?;
    fs::write(
        root.join("lead.mz"),
        "part lead in a : Poly { score { | c4:w | } }\n\
         track lead_trk = lead -> synth.studio() -> master @ -2dB\n",
    )?;
    fs::write(
        root.join("pad.mz"),
        "part pad in a : Poly { score { | e4:w | } }\n\
         track pad_trk = pad -> synth.studio() -> master @ -3dB\n",
    )?;
    fs::create_dir(root.join("other"))?;
    fs::write(root.join("other/x.mz"), piece("x", "-1dB"))?;
    let store = CollaborationStore::open(root)?;
    assert_eq!(
        store.base_digest(Some("lead.mz"))?,
        store.base_digest(Some("."))?
    );
    let change = fader(&store, "lead.mz", "lead_trk", -2.0, -4.0)?;
    store.stage_change(&change)?;
    append(&root.join("other/x.mz"), "// another piece\n")?;
    // A new part file joins the piece: the set of files changed.
    fs::write(root.join("keys.mz"), "let keys = 1\n")?;
    let err = store
        .apply_staged_change(&change.ulid, 1, None)
        .unwrap_err();
    assert!(is_dirty(&err), "{err:#}");
    fs::remove_file(root.join("keys.mz"))?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    let change = fader(&store, "lead.mz", "lead_trk", -4.0, -5.0)?;
    store.stage_change(&change)?;
    append(&root.join("pad.mz"), "// same piece\n")?;
    let err = store
        .apply_staged_change(&change.ulid, 1, None)
        .unwrap_err();
    assert!(is_dirty(&err), "{err:#}");
    // Rebasing records the scoped digest again, after which the change applies.
    let (rebased, conflicts) = store.rebase_changes(&compute_mz_tree_digest(root)?)?;
    assert!(conflicts.is_empty());
    let [id] = rebased.as_slice() else {
        panic!("{rebased:?}");
    };
    assert_eq!(
        store.load_change(id)?.base_tree_digest,
        store.base_digest(Some("lead.mz"))?
    );
    store.apply_staged_change(id, 1, None)?;
    assert!(fs::read_to_string(root.join("lead.mz"))?.contains("master @ -5dB\n"));
    Ok(())
}

#[test]
fn X_desk_a_fader_written_as_a_record_field_is_applied_at_the_field() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), piece("probe", "-4dB"))?;
    let store = CollaborationStore::open(root)?;
    let change = fader(&store, "piece.mz", "lead_trk", -6.0, -7.0)?;
    store.stage_change(&change)?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    assert_eq!(
        fs::read_to_string(root.join("piece.mz"))?,
        piece("probe", "-4dB").replace("lead: -6dB", "lead: -7dB")
    );
    // A computed level is refused with its span, and nothing is written.
    let src = piece("probe", "-4dB").replace("@ -4dB", "@ levels.lead + 2dB");
    fs::write(root.join("piece.mz"), &src)?;
    let change = fader(&store, "piece.mz", "pad_trk", -4.0, -6.0)?;
    store.stage_change(&change)?;
    let err = store
        .apply_staged_change(&change.ulid, 1, None)
        .unwrap_err();
    match err.downcast_ref::<StoreError>() {
        Some(StoreError::Param {
            source: LensEditError::ParamNotLiteral { span, .. },
            ..
        }) => assert_eq!(
            &src[span.start as usize..span.end as usize],
            "levels.lead + 2dB"
        ),
        _ => panic!("{err:#}"),
    }
    assert_eq!(fs::read_to_string(root.join("piece.mz"))?, src);
    Ok(())
}

#[test]
fn X_desk_a_change_without_a_target_still_fences_the_whole_tree() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("a.mz"), piece("probe", "-4dB"))?;
    fs::write(root.join("b.mz"), piece("probe_b", "-3dB"))?;
    let store = CollaborationStore::open(root)?;
    assert_eq!(store.base_digest(None)?, compute_mz_tree_digest(root)?);
    let mut change = fader(&store, "a.mz", "pad_trk", -4.0, -5.0)?;
    change.target_file = None;
    change.base_tree_digest = store.base_digest(None)?;
    store.stage_change(&change)?;
    append(&root.join("b.mz"), "// unrelated edit\n")?;
    let err = store
        .apply_staged_change(&change.ulid, 1, None)
        .unwrap_err();
    assert!(is_dirty(&err), "{err:#}");
    Ok(())
}

#[test]
fn X_desk_a_piece_folder_target_ignores_pieces_beside_the_folder() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::create_dir(root.join("song"))?;
    fs::write(
        root.join("song/spine.mz"),
        "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n",
    )?;
    fs::write(
        root.join("song/lead.mz"),
        "part lead in a : Poly { score { | c4:w | } }\n\
         track lead_trk = lead -> synth.studio() -> master @ -2dB\n",
    )?;
    fs::write(root.join("loose.mz"), piece("loose", "-1dB"))?;
    let store = CollaborationStore::open(root)?;
    assert_eq!(
        store.base_digest(Some("song/lead.mz"))?,
        store.base_digest(Some("song"))?
    );
    let change = fader(&store, "song/lead.mz", "lead_trk", -2.0, -3.0)?;
    store.stage_change(&change)?;
    append(&root.join("loose.mz"), "// another piece\n")?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    assert!(fs::read_to_string(root.join("song/lead.mz"))?.contains("master @ -3dB\n"));
    Ok(())
}

#[test]
fn X_desk_a_fader_naming_a_let_from_another_file_is_refused() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("levels.mz"),
        "let shared_level = -6dB\nlet mix = { lead: -6dB }\n",
    )?;
    for (header, level) in [
        ("use \"levels.mz\"\n", "shared_level"),
        ("use \"levels.mz\" as lv\n", "lv.mix.lead"),
    ] {
        let src = format!("{header}{}", piece("probe", level));
        fs::write(root.join("piece.mz"), &src)?;
        let store = CollaborationStore::open(root)?;
        let change = fader(&store, "piece.mz", "pad_trk", -6.0, -7.0)?;
        store.stage_change(&change)?;
        let err = store
            .apply_staged_change(&change.ulid, 1, None)
            .unwrap_err();
        match err.downcast_ref::<StoreError>() {
            Some(StoreError::Param {
                source: LensEditError::ParamNotLiteral { span, .. },
                ..
            }) => assert_eq!(&src[span.start as usize..span.end as usize], level),
            _ => panic!("{level}: {err:#}"),
        }
        assert_eq!(fs::read_to_string(root.join("piece.mz"))?, src);
        assert_eq!(
            fs::read_to_string(root.join("levels.mz"))?,
            "let shared_level = -6dB\nlet mix = { lead: -6dB }\n"
        );
        store.discard_staged_change(&change.ulid)?;
    }
    Ok(())
}

#[test]
fn targeted_reads_ignore_archives_and_discovery_tracks_directory_changes() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), piece("one", "-4dB"))?;
    let store = CollaborationStore::open(root)?;
    let probe = || -> Result<_> {
        crate::paths::SOURCE_READS.set(0);
        let record = fader(&store, ".", "pad_trk", -4., -5.)?;
        assert!(store.review_param(&record)?.is_none());
        assert!(
            store
                .preview_changes(std::slice::from_ref(&record))?
                .failures
                .is_empty()
        );
        Ok((record.base_tree_digest, crate::paths::SOURCE_READS.get()))
    };
    let baseline = probe()?;
    let archive = root.join("revisions");
    fs::create_dir(&archive)?;
    for n in 0..500 {
        fs::write(archive.join(format!("v{n}.mz")), "let archived = 3\n")?;
    }
    assert_eq!(probe()?, baseline);
    assert_eq!(probe()?, baseline);
    assert_eq!(baseline.1, 3);
    let added = root.join("extra.mz");
    let renamed = root.join("renamed.mz");
    fs::write(&added, "let extra = 2\n")?;
    let second = store.base_digest(Some("."))?;
    assert_ne!(second, baseline.0);
    fs::rename(&added, &renamed)?;
    assert_ne!(store.base_digest(Some("."))?, second);
    fs::remove_file(renamed)?;
    assert_eq!(store.base_digest(Some("."))?, baseline.0);
    crate::paths::SOURCE_READS.set(0);
    let _ = store.base_digest(None)?;
    assert_eq!(crate::paths::SOURCE_READS.get(), 501);
    Ok(())
}

#[test]
fn explicit_parent_import_is_read_only_but_part_of_the_fence() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path().join("song");
    fs::create_dir(&root)?;
    let helper = dir.path().join("common.mz");
    fs::write(&helper, "let adjustment = 1\n")?;
    let src = piece("demo", "-4dB") + "use \"../common.mz\" as helper\n";
    fs::write(root.join("piece.mz"), &src)?;
    let store = CollaborationStore::open(&root)?;
    let edit = fader(&store, "piece.mz", "pad_trk", -4., -5.)?;
    assert!(store.review_param(&edit)?.is_none());
    store.stage_change(&edit)?;
    fs::write(&helper, "let adjustment = 2\n")?;
    let error = store.apply_staged_change(&edit.ulid, 1, None).unwrap_err();
    assert!(is_dirty(&error), "{error:#}");
    assert_eq!(fs::read_to_string(root.join("piece.mz"))?, src);
    assert_eq!(fs::read_to_string(helper)?, "let adjustment = 2\n");
    Ok(())
}
