//! Store tests: ULIDs, record lifecycle on disk, anchoring by target file, digest coverage,
//! typed apply errors, compile validation and durable publication.

use crate::store::{ChangeStatus, StoreError};
use crate::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use anyhow::Result;
use muz_proto::*;
use muz_score::LensEditError;
use muz_types::{BoundaryPolicy, LensError, OccurrencePath, ParamIdx, ScoreTick, TickSpan};
use std::{fs, path::Path};
use tempfile::tempdir;

const PIECE: &str = "// header comment\npiece p\nmeter 4/4\ntempo 120bpm\nform a:2\n\
part lead in a : Poly { score { | c4:w | d4:w | } }\n\
part pad in a : Poly { score { | e4:w | f4:w | } }\n\
track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> band_bus @ -2dB\n\
track pad_trk = pad -> synth.studio(gain_db = -12dB, cutoff = 900Hz) -> master @ -3dB\n\
bus band_bus = [fx.comp(ratio = 2)] -> master @ -1dB\n";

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

fn decode(id: &str) -> u128 {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    id.bytes().fold(0u128, |n, b| {
        (n << 5) | ALPHABET.iter().position(|a| *a == b).unwrap() as u128
    })
}

#[test]
fn ulids_carry_a_millisecond_timestamp_and_random_bits() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let a = decode(&generate_ulid());
    std::thread::sleep(std::time::Duration::from_millis(3));
    let b = decode(&generate_ulid());
    let (ms_a, ms_b) = (a >> 80, b >> 80);
    assert!(ms_a.abs_diff(now) < 5_000, "timestamp {ms_a} vs now {now}");
    assert!(ms_b > ms_a);
    let mask = (1u128 << 80) - 1;
    let (ra, rb) = (a & mask, b & mask);
    // A fresh millisecond draws fresh randomness rather than counting or packing the pid.
    assert_ne!(rb, ra + 1);
    assert_ne!((ra >> 32) as u32, std::process::id());
}

#[test]
fn desk_fader_and_pan_records_edit_the_fader_not_a_device_argument() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let gain = record(root, &store, vec![param("pad_trk", "gain_db", -3.0, -4.5)])?;
    store.stage_change(&gain)?;
    store.apply_staged_change(&gain.ulid, 1, None)?;
    let text = fs::read_to_string(root.join("piece.mz"))?;
    assert!(
        text.contains("synth.studio(gain_db = -12dB, cutoff = 900Hz) -> master @ -4.5dB\n"),
        "{text}"
    );
    let pan = record(root, &store, vec![param("pad_trk", "pan", 0.0, -0.3)])?;
    store.stage_change(&pan)?;
    store.apply_staged_change(&pan.ulid, 1, None)?;
    let text = fs::read_to_string(root.join("piece.mz"))?;
    assert!(text.contains("-> master @ -4.5dB, pan = -0.3\n"), "{text}");
    assert!(text.starts_with("// header comment\n"));
    Ok(())
}

#[test]
fn apply_errors_are_typed_and_name_node_param_and_file() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let bad = record(
        root,
        &store,
        vec![param("pad_trk.instrument", "no_such_param", 0.0, 1.0)],
    )?;
    store.stage_change(&bad)?;
    let err = store.apply_staged_change(&bad.ulid, 1, None).unwrap_err();
    match store_error(&err) {
        StoreError::Param {
            file,
            node,
            param,
            source: LensEditError::ParamNotFound { candidates, .. },
        } => {
            assert_eq!(file, Path::new("piece.mz"));
            assert_eq!(node, "pad_trk.instrument");
            assert_eq!(param, "no_such_param");
            assert!(candidates.iter().any(|c| c == "cutoff_hz"));
        }
        other => panic!("{other:?}"),
    }
    let msg = err.to_string();
    assert!(
        msg.contains("piece.mz")
            && msg.contains("pad_trk.instrument")
            && msg.contains("no_such_param"),
        "{msg}"
    );
    let missing = record(root, &store, vec![param("ghost", "gain_db", 0.0, 1.0)])?;
    store.stage_change(&missing)?;
    let err = store
        .apply_staged_change(&missing.ulid, 1, None)
        .unwrap_err();
    assert!(matches!(store_error(&err), StoreError::MissingAnchor { anchor } if anchor == "ghost"));
    assert_eq!(store.revision()?, 0);
    Ok(())
}

#[test]
fn shared_bus_edits_need_acknowledgement_in_the_record() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("piece.mz"),
        PIECE.replace("cutoff = 900Hz) -> master", "cutoff = 900Hz) -> band_bus"),
    )?;
    let store = CollaborationStore::open(root)?;
    let plain = record(root, &store, vec![param("band_bus", "gain_db", -1.0, -2.0)])?;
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
        "{err:#}"
    );
    let mut acked = record(root, &store, vec![param("band_bus", "gain_db", -1.0, -2.0)])?;
    acked.acknowledged_shared_buses = vec!["band_bus".into()];
    store.replace_staged_change(&plain.ulid, &acked)?;
    store.apply_staged_change(&acked.ulid, 1, None)?;
    assert!(
        fs::read_to_string(root.join("piece.mz"))?
            .contains("bus band_bus = [fx.comp(ratio = 2)] -> master @ -2dB")
    );
    Ok(())
}

#[test]
fn two_pieces_in_one_directory_are_told_apart_by_target_file() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("a.mz"), PIECE)?;
    fs::write(root.join("b.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let legacy = record(root, &store, vec![param("pad_trk", "gain_db", -3.0, -6.0)])?;
    store.stage_change(&legacy)?;
    let err = store
        .apply_staged_change(&legacy.ulid, 1, None)
        .unwrap_err();
    match store_error(&err) {
        StoreError::AmbiguousAnchor { anchor, files } => {
            assert_eq!(anchor, "pad_trk");
            assert_eq!(files.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    let mut targeted = legacy.clone();
    targeted.ulid = generate_ulid();
    targeted.target_file = Some("b.mz".into());
    targeted.base_tree_digest = store.base_digest(Some("b.mz"))?;
    store.replace_staged_change(&legacy.ulid, &targeted)?;
    store.apply_staged_change(&targeted.ulid, 1, None)?;
    assert_eq!(fs::read_to_string(root.join("a.mz"))?, PIECE);
    assert!(fs::read_to_string(root.join("b.mz"))?.contains("-> master @ -6dB\n"));
    let mut bad = targeted.clone();
    bad.ulid = generate_ulid();
    bad.target_file = Some("../outside.mz".into());
    assert!(matches!(
        store_error(&store.stage_change(&bad).unwrap_err()),
        StoreError::TargetFile { .. }
    ));
    Ok(())
}

#[test]
fn digest_covers_project_files_in_every_non_hidden_directory() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    let base = compute_mz_tree_digest(root)?;
    for sub in ["stems", "vocals", "out", "revisions", "target"] {
        fs::create_dir_all(root.join(sub))?;
        fs::write(root.join(sub).join("x.mz"), "let x = 1\n")?;
        let now = compute_mz_tree_digest(root)?;
        assert_ne!(now, base, "{sub}/x.mz must be digested");
        fs::remove_file(root.join(sub).join("x.mz"))?;
    }
    fs::create_dir_all(root.join(".hidden"))?;
    fs::write(root.join(".hidden/x.mz"), "let x = 1\n")?;
    assert_eq!(compute_mz_tree_digest(root)?, base);
    Ok(())
}

#[test]
fn records_move_through_lifecycle_directories() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let changes = root.join(".muzdesk/changes");

    let first = record(root, &store, vec![param("pad_trk", "gain_db", -3.0, -4.0)])?;
    store.stage_change(&first)?;
    store.stage_change(&first)?; // identical restage is a no-op
    let mut changed = first.clone();
    changed.summary = "different".into();
    assert!(matches!(
        store_error(&store.stage_change(&changed).unwrap_err()),
        StoreError::RecordExists { .. }
    ));

    // Replace: the old record is superseded, the new one staged.
    let second = record(root, &store, vec![param("pad_trk", "gain_db", -3.0, -5.0)])?;
    store.replace_staged_change(&first.ulid, &second)?;
    assert!(
        changes
            .join("superseded")
            .join(format!("{}.toml", first.ulid))
            .is_file()
    );
    assert!(!changes.join(format!("{}.toml", first.ulid)).exists());
    assert_eq!(
        store.change_status(&first.ulid)?,
        ChangeStatus::Superseded {
            by: second.ulid.clone()
        }
    );
    assert_eq!(store.list_changes()?, std::slice::from_ref(&second));
    let err = store.apply_staged_change(&first.ulid, 1, None).unwrap_err();
    assert!(matches!(store_error(&err), StoreError::Superseded { by, .. } if by == &second.ulid));

    // Apply: the record moves to applied/, re-applying is idempotent.
    assert_eq!(store.apply_staged_change(&second.ulid, 1, None)?, 1);
    assert!(fs::read_to_string(root.join("piece.mz"))?.contains("-> master @ -5dB\n"));
    assert!(
        changes
            .join("applied")
            .join(format!("{}.toml", second.ulid))
            .is_file()
    );
    assert!(store.list_changes()?.is_empty());
    assert_eq!(store.change_status(&second.ulid)?, ChangeStatus::Applied);
    assert_eq!(store.apply_staged_change(&second.ulid, 1, None)?, 1);
    assert_eq!(store.load_change(&second.ulid)?, second);

    // Discard: kept on disk under discarded/, cannot be applied.
    let third = record(root, &store, vec![param("pad_trk", "gain_db", -5.0, -6.0)])?;
    store.stage_change(&third)?;
    store.discard_staged_change(&third.ulid)?;
    assert!(
        changes
            .join("discarded")
            .join(format!("{}.toml", third.ulid))
            .is_file()
    );
    assert_eq!(store.change_status(&third.ulid)?, ChangeStatus::Discarded);
    assert!(matches!(
        store_error(&store.apply_staged_change(&third.ulid, 1, None).unwrap_err()),
        StoreError::Discarded { .. }
    ));
    assert_eq!(store.change_history()?.len(), 3);
    Ok(())
}

#[test]
fn reopening_moves_finished_records_out_of_the_staged_directory() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let old = record(root, &store, vec![])?;
    store.stage_change(&old)?;
    // An older store recorded the id as applied but left the file in changes/.
    fs::write(
        root.join(".muzdesk/state.toml"),
        format!("revision = 1\napplied = [\"{}\"]\n[superseded]\n", old.ulid),
    )?;
    let store = CollaborationStore::open(root)?;
    assert!(
        root.join(".muzdesk/changes/applied")
            .join(format!("{}.toml", old.ulid))
            .is_file()
    );
    assert!(store.list_changes()?.is_empty());
    Ok(())
}

#[test]
fn no_temporary_files_are_left_beside_sources_and_stale_ones_are_cleared() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    fs::write(root.join("sub/piece.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let change = record(root, &store, vec![param("pad_trk", "gain_db", -3.0, -4.0)])?;
    store.stage_change(&change)?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    for d in [root.to_path_buf(), root.join("sub")] {
        let leftovers: Vec<_> = fs::read_dir(&d)?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?} in {}", d.display());
    }
    fs::write(root.join(".muzdesk/tmp/.tmp-stale"), "x")?;
    let _ = store.revision()?;
    assert!(!root.join(".muzdesk/tmp/.tmp-stale").exists());
    Ok(())
}

#[test]
fn asset_take_overrides_are_refused_and_never_touch_the_header() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let take = record(
        root,
        &store,
        vec![ChangeMutation::Score(ScoreOverrideOp {
            part_id: "lead".into(),
            occurrence: OccurrencePath(vec!["a#1".into()]),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(3_840_000),
            },
            space: SketchCoordinateSpace::Chromatic,
            mode: ScoreOverrideMode::AssetMidiTake,
            boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
            notes: vec![],
            asset_rel_path: Some("takes/x.mid".into()),
        })],
    )?;
    store.stage_change(&take)?;
    let err = store.apply_staged_change(&take.ulid, 1, None).unwrap_err();
    assert!(
        matches!(
            store_error(&err),
            StoreError::Score {
                source: LensEditError::AssetTakeUnsupported { .. },
                ..
            }
        ),
        "{err:#}"
    );
    assert_eq!(fs::read_to_string(root.join("piece.mz"))?, PIECE);
    Ok(())
}

#[test]
fn edits_that_break_the_project_are_rolled_back() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    // The `check` holds before the edit; whether a failing check blocks compilation is the
    // compiler's decision, so derive the expectation from compiling the edited text.
    let src = format!("{PIECE}let limit = 1\ncheck limit < 2\n");
    fs::write(root.join("piece.mz"), &src)?;
    let edited = src.replace("let limit = 1", "let limit = 3");
    let edited_compiles = muz_score::compile_source_str("piece.mz", &edited).is_ok();
    let store = CollaborationStore::open(root)?;
    let change = record(root, &store, vec![param("limit", "limit", 1.0, 3.0)])?;
    store.stage_change(&change)?;
    let result = store.apply_staged_change(&change.ulid, 1, None);
    if edited_compiles {
        assert_eq!(result?, 1);
        assert_eq!(fs::read_to_string(root.join("piece.mz"))?, edited);
    } else {
        let err = result.unwrap_err();
        assert!(
            matches!(
                store_error(&err),
                StoreError::EditedProjectDoesNotCompile { .. }
            ),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(root.join("piece.mz"))?, src);
        assert_eq!(store.revision()?, 0);
        assert_eq!(store.change_status(&change.ulid)?, ChangeStatus::Staged);
    }
    Ok(())
}

#[test]
fn score_overrides_apply_through_the_store_with_bars_and_chords() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("piece.mz"), PIECE)?;
    let store = CollaborationStore::open(root)?;
    let q = 960_000;
    let note = |at: i64, dur: i64, midi: i16| SketchNoteAtom {
        at: ScoreTick(at),
        dur: ScoreTick(dur),
        coordinate: midi,
        accidental_semitones: 0,
        octave: 4,
        velocity: 0.8,
        origin_hash: None,
    };
    let mut change = record(
        root,
        &store,
        vec![ChangeMutation::Score(ScoreOverrideOp {
            part_id: "lead".into(),
            occurrence: OccurrencePath(vec!["a#1".into()]),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(8 * q),
            },
            space: SketchCoordinateSpace::Chromatic,
            mode: ScoreOverrideMode::QuantizedScore,
            boundary_policy: BoundaryPolicy::ForbidCrossingSustains,
            notes: vec![
                note(0, 2 * q, 60),
                note(0, 2 * q, 64),
                note(3 * q, 2 * q, 67),
            ],
            asset_rel_path: None,
        })],
    )?;
    change.target_file = Some("piece.mz".into());
    store.stage_change(&change)?;
    store.apply_staged_change(&change.ulid, 1, None)?;
    let text = fs::read_to_string(root.join("piece.mz"))?;
    assert!(
        text.ends_with("override a#1 / lead [bars 1..3] {\n  score {\n    | [c4 e4]:h r:q g4~:q |\n    | g4:q r:h. |\n  }\n}\n"),
        "{text}"
    );
    Ok(())
}

/// The desk's headless CAS check stages these two records against the shipped example piece;
/// they must keep applying.
#[test]
fn desk_headless_cas_records_apply_to_the_example_piece() -> Result<()> {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/centrifuge_band.mz");
    let dir = tempdir()?;
    let root = dir.path();
    let piece = root.join("centrifuge_band.mz");
    fs::copy(&example, &piece)?;
    let store = CollaborationStore::open(root)?;
    let gain = record(root, &store, vec![param("gtr.amp", "gain", 0.42, 0.58)])?;
    store.stage_change(&gain)?;
    assert_eq!(store.apply_staged_change(&gain.ulid, 1, None)?, 1);
    assert!(fs::read_to_string(&piece)?.contains("amp.crunch(gain = 58%)"));
    let ws = muz_score::compile_target(&piece).map_err(|d| anyhow::anyhow!("{d:?}"))?;
    let chorus = ws
        .topology
        .spine
        .sections
        .iter()
        .find(|s| s.id == "chorus#1")
        .unwrap();
    let span = TickSpan {
        start: chorus.span.start,
        end: ScoreTick(chorus.span.start.0 + chorus.meter.bar_ticks().0),
    };
    let score = record(
        root,
        &store,
        vec![ChangeMutation::Score(ScoreOverrideOp {
            part_id: "gtr_rhythm".into(),
            occurrence: OccurrencePath(vec!["chorus#1".into()]),
            span,
            space: SketchCoordinateSpace::Chromatic,
            mode: ScoreOverrideMode::QuantizedScore,
            boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
            notes: vec![SketchNoteAtom {
                at: span.start,
                dur: ScoreTick(2 * 960_000),
                coordinate: 64,
                accidental_semitones: 0,
                octave: 4,
                velocity: 0.85,
                origin_hash: None,
            }],
            asset_rel_path: None,
        })],
    )?;
    store.stage_change(&score)?;
    assert_eq!(store.apply_staged_change(&score.ulid, 1, None)?, 2);
    let text = fs::read_to_string(&piece)?;
    assert!(
        text.contains(
            "override chorus#1 / gtr_rhythm [bars 1..2, incoming = clip] {\n  score {\n    | e4:h@vel(85%) r:h |"
        ),
        "{text}"
    );
    muz_score::compile_target(&piece).map_err(|d| anyhow::anyhow!("{d:?}"))?;
    Ok(())
}

#[test]
fn answers_must_name_a_recorded_request_and_an_offered_candidate() -> Result<()> {
    let dir = tempdir()?;
    let store = CollaborationStore::open(dir.path())?;
    let request = RequestRecord {
        blind: false,
        ulid: generate_ulid(),
        base_revision: 0,
        prompt: "which take".into(),
        candidates: ["A", "B"]
            .iter()
            .map(|id| RequestCandidate {
                id: (*id).into(),
                label: (*id).into(),
                audio_path: None,
                recommended: false,
            })
            .collect(),
    };
    store.write_request(&request)?;
    let answer = |request_ulid: &str, pick: &str| AnswerRecord {
        ulid: generate_ulid(),
        request_ulid: request_ulid.into(),
        chosen_candidate_id: Some(pick.into()),
        comment: None,
    };
    let err = store
        .write_answer(&answer(&generate_ulid(), "A"))
        .unwrap_err();
    assert!(matches!(
        store_error(&err),
        StoreError::UnknownRequest { .. }
    ));
    let err = store.write_answer(&answer("01BOGUS", "A")).unwrap_err();
    assert!(matches!(
        store_error(&err),
        StoreError::UnknownRequest { .. }
    ));
    let err = store.write_answer(&answer(&request.ulid, "Z")).unwrap_err();
    assert!(
        matches!(store_error(&err), StoreError::UnknownCandidate { candidate, .. } if candidate == "Z")
    );
    store.write_answer(&answer(&request.ulid, "B"))?;
    assert_eq!(store.list_answers()?.len(), 1);
    Ok(())
}

#[test]
fn pitch_shift_edits_preserve_the_written_unit_and_device_id() -> Result<()> {
    for (insert, expected) in [
        ("fx.pitch_shift(cents = 20)", "fx.pitch_shift(cents = 30)"),
        ("fx.pitch_shift(cents = 20c)", "fx.pitch_shift(cents = 30c)"),
        (
            "fx.pitch_shift(cents = 20c).id(\"tune\")",
            "fx.pitch_shift(cents = 30c).id(\"tune\")",
        ),
        (
            "fx.pitch_shift(cents = 0.2st).id(\"tune\")",
            "fx.pitch_shift(cents = 0.3st).id(\"tune\")",
        ),
        (
            "fx(\"fx.pitch_shift\", { cents: 20c }).id(\"tune\")",
            "fx(\"fx.pitch_shift\", { cents: 30c }).id(\"tune\")",
        ),
    ] {
        let temp = tempdir()?;
        let path = temp.path().join("piece.mz");
        let src = PIECE.replace("-> band_bus", &format!("-> [{insert}] -> band_bus"));
        fs::write(&path, &src)?;
        let store = CollaborationStore::open(temp.path())?;
        let compiled = muz_score::compile_source_str("piece.mz", &src).unwrap();
        let dev = compiled
            .topology
            .devices
            .iter()
            .find(|d| d.spec.type_id == "fx.pitch_shift")
            .unwrap();
        let change = record(
            temp.path(),
            &store,
            vec![ChangeMutation::Param(ParamOverrideOp {
                scope: None,
                node_path: dev.path.clone(),
                param: ParamIdx(1),
                param_id: "cents".into(),
                from_value: 20.0,
                to_value: 30.0,
            })],
        )?;
        store.stage_change(&change)?;
        store.apply_staged_change(&change.ulid, 1, None)?;
        assert_eq!(fs::read_to_string(&path)?, src.replace(insert, expected));
    }
    Ok(())
}

fn linked_piece() -> String {
    PIECE
        .replace("track lead_trk", "let level = -6dB\ntrack lead_trk")
        .replace("@ -2dB", "@ level")
        .replace("@ -3dB", "@ level")
}

#[test]
fn unapproved_edit_cannot_silently_move_another_fader() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("piece.mz");
    fs::write(&file, linked_piece())?;
    let store = CollaborationStore::open(dir.path())?;
    let edit = record(
        dir.path(),
        &store,
        vec![param("lead_trk", "gain_db", -6., -12.)],
    )?;
    store.stage_change(&edit)?;
    let error = store.apply_staged_change(&edit.ulid, 1, None).unwrap_err();
    assert!(error.to_string().contains("pad_trk.gain_db"), "{error:#}");
    assert_eq!(fs::read_to_string(file)?, linked_piece());
    assert_eq!(store.revision()?, edit.base_revision);
    Ok(())
}

fn with_scope(edit: &ChangeRecord, scope: ParamScope) -> ChangeRecord {
    let mut record = edit.clone();
    let ChangeMutation::Param(op) = &mut record.mutations[0] else {
        unreachable!()
    };
    op.scope = Some(scope);
    record
}

#[test]
fn linked_review_pins_record_consumers_and_local_detaches_only_the_argument() -> Result<()> {
    for local in [false, true] {
        let dir = tempdir()?;
        let file = dir.path().join("piece.mz");
        let src = linked_piece()
            .replace("let level = -6dB", "let levels = { base: -6dB }")
            .replace("band_bus @ level", "band_bus @ levels.base")
            .replace("master @ level", "master @ levels.base - 1dB")
            .replace("gain_db = -12dB", "gain_db = levels.base");
        fs::write(&file, &src)?;
        let store = CollaborationStore::open(dir.path())?;
        let edit = record(
            dir.path(),
            &store,
            vec![param("lead_trk", "gain_db", -6., -12.)],
        )?;
        let impact = store.review_param(&edit)?.unwrap();
        assert_eq!(impact.controls.len(), 3, "{impact}");
        assert_eq!(impact.controls[1].node_path, "pad_trk");
        assert_eq!(impact.controls[1].to_value, -13.);
        let edit = with_scope(
            &edit,
            if local {
                ParamScope::Local
            } else {
                ParamScope::Linked(impact)
            },
        );
        assert!(store.review_param(&edit)?.is_none());
        let preview = store.preview_changes(std::slice::from_ref(&edit))?;
        let expected = if local {
            src.replace("band_bus @ levels.base", "band_bus @ -12dB")
        } else {
            src.replace("base: -6dB", "base: -12dB")
        };
        assert_eq!(preview.files[0].1, expected);
        store.stage_change(&edit)?;
        assert_eq!(store.list_pending_changes()?, vec![edit.clone()]);
        store.apply_staged_change(&edit.ulid, 1, None)?;
        assert_eq!(fs::read_to_string(file)?, expected);
    }
    Ok(())
}

#[test]
fn linked_approval_expires_if_another_editor_adds_a_consumer() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("piece.mz");
    fs::write(&file, linked_piece())?;
    let store = CollaborationStore::open(dir.path())?;
    let edit = record(
        dir.path(),
        &store,
        vec![param("lead_trk", "gain_db", -6., -12.)],
    )?;
    let impact = store.review_param(&edit)?.unwrap();
    assert_eq!(impact.controls.len(), 2);
    let edit = with_scope(&edit, ParamScope::Linked(impact));
    store.stage_change(&edit)?;
    let added = linked_piece().replace("@ -1dB", "@ level");
    fs::write(&file, &added)?;
    let other = CollaborationStore::open(dir.path())?;
    assert!(other.apply_staged_change(&edit.ulid, 2, None).is_err());
    let (rebased, conflicts) =
        other.rebase_changes_explained(&compute_mz_tree_digest(dir.path())?)?;
    assert!(rebased.is_empty());
    assert!(conflicts[0].1.to_string().contains("band_bus.gain_db"));
    let preview = store.preview_changes(&[edit])?;
    assert!(preview.files.is_empty());
    assert_eq!(preview.failures.len(), 1);
    assert_eq!(fs::read_to_string(file)?, added);
    Ok(())
}

#[test]
fn a_named_device_default_can_be_overridden_on_just_one_instance() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("piece.mz");
    let src = PIECE
        .replace(
            "track lead_trk",
            "let shift = fx.pitch_shift()\ntrack lead_trk",
        )
        .replace(" -> band_bus @", " -> [shift.id(\"tune\")] -> band_bus @")
        .replace(
            " -> master @ -3dB",
            " -> [shift.id(\"tune\")] -> master @ -3dB",
        );
    fs::write(&file, &src)?;
    let store = CollaborationStore::open(dir.path())?;
    let edit = record(
        dir.path(),
        &store,
        vec![param("lead_trk.tune", "cents", 0., 30.)],
    )?;
    let impact = store.review_param(&edit)?.unwrap();
    assert_eq!(impact.controls.len(), 2);
    let local = with_scope(&edit, ParamScope::Local);
    store.stage_change(&local)?;
    store.apply_staged_change(&local.ulid, 1, None)?;
    let written = fs::read_to_string(&file)?;
    assert!(written.contains("let shift = fx.pitch_shift()"));
    assert_eq!(written.matches("30c").count(), 1);
    Ok(())
}

#[test]
fn patch_default_review_lists_only_instances_inheriting_the_control() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("piece.mz");
    let src = PIECE.replace("part lead", "patch tone(depth: Ratio = 25%) : Instrument {\n node o = osc.sine(note.freq)\n out stereo(o * depth)\n}\npart lead")
        .replace("synth.studio(cutoff = 1.8kHz)", "tone()")
        .replace("synth.studio(gain_db = -12dB, cutoff = 900Hz)", "tone(depth = 25%)");
    fs::write(&file, &src)?;
    let store = CollaborationStore::open(dir.path())?;
    let edit = record(dir.path(), &store, vec![param("tone", "depth", 0.25, 0.5)])?;
    let impact = store.review_param(&edit)?.unwrap();
    assert_eq!(impact.controls.len(), 1, "{impact}");
    assert!(impact.controls[0].node_path.starts_with("lead_trk."));
    assert_eq!(impact.controls[0].to_value, 0.5);
    let linked = with_scope(&edit, ParamScope::Linked(impact));
    store.stage_change(&linked)?;
    store.apply_staged_change(&linked.ulid, 1, None)?;
    Ok(())
}

#[test]
fn a_linked_track_edit_cannot_bypass_an_indirect_shared_bus_guard() -> Result<()> {
    let dir = tempdir()?;
    let file = dir.path().join("piece.mz");
    let src = linked_piece()
        .replace("@ -1dB", "@ level")
        .replace("master @ level\nbus", "band_bus @ level\nbus");
    fs::write(&file, &src)?;
    let store = CollaborationStore::open(dir.path())?;
    let edit = record(
        dir.path(),
        &store,
        vec![param("lead_trk", "gain_db", -6., -12.)],
    )?;
    let impact = store.review_param(&edit)?.unwrap();
    assert_eq!(impact.controls.len(), 3);
    let mut linked = with_scope(&edit, ParamScope::Linked(impact));
    let error = store.review_param(&linked).unwrap_err();
    assert!(matches!(
        store_error(&error),
        StoreError::Param {
            source: LensEditError::Guard(LensError::SharedOwnerConflict { .. }),
            ..
        }
    ));
    linked.acknowledged_shared_buses.push("band_bus".into());
    assert!(store.review_param(&linked)?.is_none());
    assert_eq!(fs::read_to_string(file)?, src);
    Ok(())
}

#[test]
fn simultaneous_approved_edits_publish_only_one_mix() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let file = root.join("piece.mz");
    fs::write(&file, linked_piece())?;
    let store = CollaborationStore::open(root)?;
    let barrier = std::sync::Barrier::new(2);
    let mut ids = Vec::new();
    for to in [-9., -12.] {
        let edit = record(root, &store, vec![param("lead_trk", "gain_db", -6., to)])?;
        let linked = with_scope(
            &edit,
            ParamScope::Linked(store.review_param(&edit)?.unwrap()),
        );
        store.stage_change(&linked)?;
        ids.push(linked.ulid);
    }
    let results = std::thread::scope(|scope| {
        let run = |i: usize| {
            let other = CollaborationStore::open(root).unwrap();
            barrier.wait();
            other.apply_staged_change(&ids[i], i as u64, None)
        };
        let first = scope.spawn(move || run(0));
        let next = run(1);
        [first.join().unwrap(), next]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(store.revision()?, 1);
    assert_eq!(store.list_pending_changes()?.len(), 1);
    let level = if results[0].is_ok() { "-9dB" } else { "-12dB" };
    assert_eq!(
        fs::read_to_string(file)?,
        linked_piece().replace("-6dB", level)
    );
    Ok(())
}

#[test]
fn rebase_needs_new_consent_for_a_different_reference_bus_input_or_incoming_tie() -> Result<()> {
    let referenced = PIECE
        .replace(
            "track lead_trk",
            "let first = -2dB\nlet second = -2dB\ntrack lead_trk",
        )
        .replace("@ -2dB", "@ first");
    let mut local = param("lead_trk", "gain_db", -2., -7.);
    let ChangeMutation::Param(p) = &mut local else {
        unreachable!()
    };
    p.scope = Some(ParamScope::Local);
    let bus = PIECE.replace("-> master @ -3dB", "-> band_bus @ -3dB");
    let extended = format!("{bus}track doubled = pad -> synth.studio() -> band_bus\n");
    let tied = PIECE.replace("c4:w | d4:w", "d4~:w | d4:w");
    let q = muz_types::CANONICAL_PPQ;
    let trim = ChangeMutation::Score(ScoreOverrideOp {
        part_id: "lead".into(),
        occurrence: OccurrencePath(vec!["a#1".into()]),
        span: TickSpan {
            start: ScoreTick(q * 4),
            end: ScoreTick(q * 8),
        },
        space: SketchCoordinateSpace::Chromatic,
        mode: ScoreOverrideMode::QuantizedScore,
        boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
        notes: vec![],
        asset_rel_path: None,
    });
    for (base, changed, mutation, reason) in [
        (
            referenced.clone(),
            referenced.replace("@ first", "@ second"),
            local,
            "reference second",
        ),
        (
            bus,
            extended,
            param("band_bus", "gain_db", -1., -5.),
            "doubled",
        ),
        (PIECE.to_owned(), tied, trim, "1 incoming"),
    ] {
        let dir = tempdir()?;
        let root = dir.path();
        let path = root.join("piece.mz");
        fs::write(&path, &base)?;
        let store = CollaborationStore::open(root)?;
        let mut edit = record(root, &store, vec![mutation])?;
        edit.acknowledged_shared_buses.push("band_bus".into());
        assert!(
            store
                .preview_changes(std::slice::from_ref(&edit))?
                .failures
                .is_empty(),
            "{reason}"
        );
        store.stage_change(&edit)?;
        let request = RequestRecord {
            ulid: generate_ulid(),
            base_revision: 0,
            blind: true,
            prompt: "Compare".into(),
            candidates: vec![],
        };
        store.write_request(&request)?;
        drop(store);
        fs::write(&path, &changed)?;
        let store = CollaborationStore::open(root)?;
        let preview = store.preview_changes(std::slice::from_ref(&edit))?;
        assert!(preview.files.is_empty(), "{reason}");
        let (ids, conflicts) = store.rebase_changes_explained(&compute_mz_tree_digest(root)?)?;
        assert!(ids.is_empty());
        let msg = conflicts[0].1.to_string();
        for expected in ["Proposed", "Reviewed", "Current", reason] {
            assert!(msg.contains(expected), "{expected} missing from {msg}");
        }
        assert_eq!(preview.failures, vec![(edit.ulid.clone(), msg)]);
        assert_eq!(store.list_changes()?, [edit]);
        assert_eq!(store.list_requests()?, [request]);
        assert_eq!(fs::read_to_string(&path)?, changed);
    }
    Ok(())
}
