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
        scope: None,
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
        plain.base_tree_digest = store.base_digest(plain.target_file.as_deref())?;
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
        change.base_tree_digest = store.base_digest(change.target_file.as_deref())?;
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
    change.base_tree_digest = store.base_digest(change.target_file.as_deref())?;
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

/// A one-note override of bar 1 of `verse#1` of the example's `melody` part, made from the
/// compiled event on beat 2 of that bar in `ws` (so it carries that event's `Opaque` origin
/// hash).
fn melody_edit(ws: &muz_score::CompiledWorkspace) -> ChangeMutation {
    use muz_types::{BoundaryPolicy, CANONICAL_PPQ, OccurrencePath, ScoreTick, TickSpan};
    let bar = CANONICAL_PPQ * 4;
    let verse = ws
        .topology
        .spine
        .sections
        .iter()
        .find(|s| s.id == "verse" || s.id == "verse#1")
        .expect("verse section")
        .span
        .start
        .0;
    let at = verse + CANONICAL_PPQ;
    let hash = ws.parts["melody"]
        .score
        .events
        .iter()
        .find(|e| matches!(e, muz_score::ScoreEvent::Voicing { at: t, .. } if t.0 == at))
        .expect("melody event")
        .semantic_hash();
    ChangeMutation::Score(ScoreOverrideOp {
        part_id: "melody".into(),
        occurrence: OccurrencePath(vec!["verse#1".into()]),
        span: TickSpan {
            start: ScoreTick(verse),
            end: ScoreTick(verse + bar),
        },
        space: SketchCoordinateSpace::Chromatic,
        mode: ScoreOverrideMode::QuantizedScore,
        boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
        notes: vec![SketchNoteAtom {
            at: ScoreTick(at),
            dur: ScoreTick(CANONICAL_PPQ),
            coordinate: 74,
            accidental_semitones: 0,
            octave: 5,
            velocity: 0.8,
            origin_hash: Some(hash),
        }],
        asset_rel_path: None,
    })
}

#[test]
fn score_edits_check_origin_hashes_in_the_compile_the_record_names() -> Result<()> {
    // Event hashes depend on what else is loaded, so a score record is checked against the
    // compile it was hydrated from: `lead.mz` with its spine, or the whole directory.
    for target in ["lead.mz", "."] {
        let dir = tempdir()?;
        let root = dir.path();
        spine_project(root)?;
        let store = CollaborationStore::open(root)?;
        let ws = muz_score::compile_target(&root.join(target)).expect("example compiles");
        let mut change = record(root, &store, vec![melody_edit(&ws)])?;
        change.target_file = Some(target.into());
        change.base_tree_digest = store.base_digest(change.target_file.as_deref())?;
        store.stage_change(&change)?;
        store
            .apply_staged_change(&change.ulid, 1, None)
            .map_err(|e| anyhow::anyhow!("{target}: {e:#}"))?;
        let lead = fs::read_to_string(root.join("lead.mz"))?;
        assert!(
            lead.contains("override verse#1 / melody [bars 1..2, incoming = clip]"),
            "{lead}"
        );
    }
    // Hashes taken from another compile are refused, naming the missing event.
    let dir = tempdir()?;
    let root = dir.path();
    spine_project(root)?;
    let store = CollaborationStore::open(root)?;
    let whole = muz_score::compile_target(root).expect("example compiles");
    let alone = muz_score::compile_target(&root.join("lead.mz")).expect("example compiles");
    let differ = melody_edit(&whole) != melody_edit(&alone);
    let mut change = record(root, &store, vec![melody_edit(&whole)])?;
    change.target_file = Some("lead.mz".into());
    change.base_tree_digest = store.base_digest(change.target_file.as_deref())?;
    store.stage_change(&change)?;
    let res = store.apply_staged_change(&change.ulid, 1, None);
    if differ {
        let err = res.unwrap_err();
        assert!(
            matches!(
                store_error(&err),
                StoreError::Score {
                    source: LensEditError::OpaquePreconditionFailed { .. },
                    ..
                }
            ),
            "{err:#}"
        );
    } else {
        res?;
    }
    Ok(())
}

#[test]
fn an_anchor_file_with_syntax_errors_is_refused_with_its_diagnostics() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("piece.mz"),
        "piece p\nform a:1\ntrack lead_trk = lead -> synth.studio() -> master @ -3dB\nlet broken = )\n",
    )?;
    let store = CollaborationStore::open(root)?;
    let change = record(root, &store, vec![param("lead_trk", "gain_db", -3.0, -4.0)])?;
    store.stage_change(&change)?;
    let err = store
        .apply_staged_change(&change.ulid, 1, None)
        .unwrap_err();
    let StoreError::InvalidAnchor { file, diagnostics } = store_error(&err) else {
        panic!("{err:#}");
    };
    assert_eq!(file, Path::new("piece.mz"));
    let first = diagnostics
        .iter()
        .find(|d| d.severity == muz_types::DiagnosticSeverity::Error)
        .expect("an error diagnostic");
    assert_eq!(first.file, "piece.mz");
    assert!(first.span.start > 0, "{first:?}");
    assert!(err.to_string().contains(first.code.as_str()), "{err}");
    Ok(())
}

#[test]
fn rebase_conflicts_say_why_they_did_not_resolve() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let piece = "piece p\nform a:1\npart lead in a : Poly { score { | c4:w | } }\n\
track lead_trk = lead -> synth.studio() -> master @ -3dB\n";
    fs::write(root.join("piece.mz"), piece)?;
    let store = CollaborationStore::open(root)?;
    let stale = record(root, &store, vec![param("lead_trk", "gain_db", -3.0, -4.0)])?;
    let gone = record(root, &store, vec![param("ghost_trk", "gain_db", 0.0, -1.0)])?;
    store.stage_change(&stale)?;
    store.stage_change(&gone)?;
    // The fader moves underneath the staged record.
    fs::write(root.join("piece.mz"), piece.replace("@ -3dB", "@ -6dB"))?;
    let (rebased, conflicts) = store.rebase_changes_explained(&compute_mz_tree_digest(root)?)?;
    assert!(rebased.is_empty());
    let reasons: Vec<(&str, &StoreError)> = conflicts
        .iter()
        .map(|(id, e)| (id.as_str(), store_error(e)))
        .collect();
    assert!(
        matches!(reasons[0], (id, StoreError::Param { source: LensEditError::StaleFromValue { current, .. }, .. }) if id == stale.ulid && (*current + 6.0).abs() < 1e-6),
        "{reasons:?}"
    );
    assert!(
        matches!(reasons[1], (id, StoreError::MissingAnchor { anchor }) if id == gone.ulid && anchor == "ghost_trk"),
        "{reasons:?}"
    );
    Ok(())
}
