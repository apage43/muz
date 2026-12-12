//! Desk write-back, collaboration rescan, A/B/X and check-render regression tests.
//! Everything runs headless on temp directories: no window, no audio device.

use crate::collab::{CollabScanner, load_collab_snapshot};
use crate::headless::render_check_png_with;
use crate::state::{AbxSide, AbxState, DeskLaunchOptions, DeskState};
use muz_proto::{ChangeMutation, ChangeRecord, NoteRecord, ParamOverrideOp};
use muz_types::{LensKind, ParamIdx};
use muz_workspace::CollaborationStore;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Two tracks and a bus, each with one compressor insert whose `ratio` argument is written
/// in the source under the same name as its `DeviceSpec` parameter id.
const MIX_PIECE: &str = r#"piece desk_write_back
meter 4/4
tempo 120bpm
key C major
form main:2
harmony main = | C | G |

part bass in main : Mono {
  score {
    | c2:w | g2:w |
  }
}

part pad in main : Poly {
  score {
    | c4:w | e4:w |
  }
}

track bass_trk = bass -> synth.studio(cutoff = 900Hz)
  -> [comp(thresh = -14dB, ratio = 2.0)] -> band @ -3.0dB
track pad_trk = pad -> synth.studio(cutoff = 1.2kHz)
  -> [comp(thresh = -10dB, ratio = 4.0)] -> band @ -6.0dB

bus band = [comp(thresh = -12dB, ratio = 3.0)] -> master @ -1.0dB
"#;

fn open_mix_piece(dir: &Path) -> (DeskState, PathBuf) {
    let piece = dir.join("piece.mz");
    std::fs::write(&piece, MIX_PIECE).unwrap();
    let st = DeskState::load_project_dir(&piece, true);
    assert_eq!(st.document.topology.piece_name, "desk_write_back");
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    (st, piece)
}

fn strip(st: &DeskState, id: &str) -> usize {
    st.strips
        .iter()
        .position(|s| s.id == id)
        .unwrap_or_else(|| panic!("strip `{id}`"))
}

/// `(strip index, parameter slot)` of the knob for `param_id` on the device at `node_path`.
fn knob(st: &DeskState, node_path: &str, param_id: &str) -> (usize, usize) {
    for (si, s) in st.strips.iter().enumerate() {
        if let Some(pi) = s
            .params
            .iter()
            .position(|p| p.node_path == node_path && p.param_id == param_id)
        {
            return (si, pi);
        }
    }
    panic!("no knob `{param_id}` on `{node_path}`");
}

fn knob_value(st: &DeskState, node_path: &str, param_id: &str) -> f32 {
    let (si, pi) = knob(st, node_path, param_id);
    st.strips[si].params[pi].value
}

fn only_param(record: &ChangeRecord) -> &ParamOverrideOp {
    match record.mutations.as_slice() {
        [ChangeMutation::Param(op)] => op,
        other => panic!("expected one param mutation, got {other:?}"),
    }
}

fn pending(dir: &Path) -> Vec<ChangeRecord> {
    CollaborationStore::open(dir)
        .unwrap()
        .list_pending_changes()
        .unwrap()
}

/// Change record files in every lifecycle directory (staged, applied, superseded, discarded).
fn change_file_count(dir: &Path) -> usize {
    [
        "changes",
        "changes/applied",
        "changes/superseded",
        "changes/discarded",
    ]
    .iter()
    .map(|sub| {
        std::fs::read_dir(dir.join(".muzdesk").join(sub))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "toml"))
            .count()
    })
    .sum()
}

// ---------------------------------------------------------------- A1: staged ids

#[test]
fn D_desk_strips_stage_canonical_fader_pan_and_device_knob_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_mix_piece(tmp.path());

    let bass = strip(&st, "bass_trk");
    let band = strip(&st, "band");
    st.set_strip_gain_db(bass, -4.25, true);
    st.set_strip_pan(bass, 0.3, true);
    st.set_strip_gain_db(band, -2.5, true);
    st.set_strip_pan(band, -0.2, true);

    // Device knobs: the instrument and an insert, addressed exactly as the topology names them.
    let inst_node = st.document.topology.tracks[0].instrument_node.unwrap();
    let inst = st
        .document
        .topology
        .devices
        .iter()
        .find(|d| d.node_id == inst_node)
        .unwrap()
        .clone();
    let inst_param = inst
        .spec
        .params
        .iter()
        .find(|p| p.id == "cutoff_hz")
        .or(inst.spec.params.first())
        .unwrap()
        .id
        .clone();
    let (si, pi) = knob(&st, &inst.path, &inst_param);
    let other = if st.strips[si].params[pi].normalized > 0.5 {
        0.2
    } else {
        0.8
    };
    st.set_strip_param_norm(si, pi, other, true);
    let (si, pi) = knob(&st, "bass_trk.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.9, true);
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);

    let staged: Vec<(String, String)> = pending(tmp.path())
        .iter()
        .map(|r| {
            let op = only_param(r);
            (op.node_path.clone(), op.param_id.clone())
        })
        .collect();
    assert_eq!(
        staged,
        [
            ("bass_trk".to_owned(), "gain_db".to_owned()),
            ("bass_trk".to_owned(), "pan".to_owned()),
            ("band".to_owned(), "gain_db".to_owned()),
            ("band".to_owned(), "pan".to_owned()),
            (inst.path.clone(), inst_param),
            ("bass_trk.comp".to_owned(), "ratio".to_owned()),
        ],
        "faders and pans stage `gain_db` / `pan` on the track or bus id; knobs stage the \
         DeviceSpec id on the device node path"
    );
    assert!(
        st.edits
            .changes
            .iter()
            .all(|c| c.lens_grade == LensKind::Iso)
    );

    // Every knob on offer addresses a device written in the source, on a track or a bus.
    // The compiler's fader stages (`<track>.out`, `<bus>`, `<bus>.in`, `master`) offer no
    // knobs: they are the strips' own faders and pans, staged on the track or bus id.
    let knob_paths: std::collections::BTreeSet<&str> = st
        .strips
        .iter()
        .flat_map(|s| s.params.iter().map(|p| p.node_path.as_str()))
        .collect();
    assert_eq!(
        knob_paths.into_iter().collect::<Vec<_>>(),
        [
            "band.comp",
            "bass_trk.comp",
            "bass_trk.instrument",
            "pad_trk.comp",
            "pad_trk.instrument"
        ]
    );

    // The store's lens writes every one of them: faders and pans on the track and on the
    // shared bus (which the bus strip acknowledges), and the DeviceSpec knobs.
    st.apply_all_mix_changes();
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    let applied = muz_score::compile_target(&tmp.path().join("piece.mz")).unwrap();
    let track = applied
        .topology
        .tracks
        .iter()
        .find(|t| t.track_id == "bass_trk")
        .unwrap();
    assert!((track.send_gain_db - -4.25).abs() < 1e-3);
    assert!((track.pan - 0.3).abs() < 1e-3);
}

// ---------------------------------------------------------------- A2: coalescing

#[test]
fn D_desk_repeated_moves_supersede_and_the_last_value_is_what_applies() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_mix_piece(tmp.path());
    let (si, pi) = knob(&st, "bass_trk.comp", "ratio");

    for norm in [0.40, 0.70, 0.85] {
        st.set_strip_param_norm(si, pi, norm, true);
    }
    let last = st.strips[si].params[pi].value;
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);

    // One pending record carrying the LAST value; earlier records are superseded, not rewritten.
    let on_disk = pending(tmp.path());
    assert_eq!(on_disk.len(), 1);
    assert_eq!(only_param(&on_disk[0]).to_value, last);
    // Staged against the file the desk compiled.
    assert_eq!(on_disk[0].target_file.as_deref(), Some("piece.mz"));
    assert_eq!(
        change_file_count(tmp.path()),
        3,
        "record files are immutable"
    );
    assert_eq!(st.edits.changes.len(), 1);
    assert_eq!(st.edits.changes[0].record, on_disk[0]);

    // The rescan keeps showing the last value, never the first.
    st.reload_collaboration_from_disk(tmp.path());
    assert_eq!(st.edits.changes.len(), 1);
    assert_eq!(only_param(&st.edits.changes[0].record).to_value, last);

    st.apply_change_card(0).expect("apply");
    assert!(st.edits.changes.is_empty());
    assert!((knob_value(&st, "bass_trk.comp", "ratio") - last).abs() < 1e-2);
    assert_ne!(std::fs::read_to_string(&piece).unwrap(), MIX_PIECE);
}

#[test]
fn D_desk_stage_reports_store_failure_and_adds_no_card() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_mix_piece(tmp.path());
    let (si, pi) = knob(&st, "bass_trk.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.40, true);
    assert_eq!(st.edits.changes.len(), 1);
    let first = st.edits.changes[0].record.clone();

    let changes_dir = tmp.path().join(".muzdesk/changes");
    std::fs::set_permissions(&changes_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    st.set_strip_param_norm(si, pi, 0.85, true);
    std::fs::set_permissions(&changes_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let banner = st
        .error_banner
        .clone()
        .expect("store failure must be reported");
    assert!(banner.contains("Save edit failed"), "{banner}");
    assert_eq!(
        st.edits
            .changes
            .iter()
            .map(|c| c.record.clone())
            .collect::<Vec<_>>(),
        std::slice::from_ref(&first),
        "the card list shows what the store really holds"
    );
    assert_eq!(pending(tmp.path()), [first]);
}

// ---------------------------------------------------------------- A3: apply all

#[test]
fn D_desk_apply_all_applies_every_edit_and_applied_cards_never_return() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_mix_piece(tmp.path());

    let mut wanted = Vec::new();
    for (node, norm) in [
        ("bass_trk.comp", 0.15),
        ("pad_trk.comp", 0.85),
        ("band.comp", 0.55),
    ] {
        let (si, pi) = knob(&st, node, "ratio");
        st.set_strip_param_norm(si, pi, norm, true);
        wanted.push((node, st.strips[si].params[pi].value));
    }
    assert_eq!(st.unsaved_mix_change_count(), 3);

    st.apply_all_mix_changes();
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(
        st.edits.changes.is_empty(),
        "all three applied in one press"
    );
    assert_eq!(st.document.revision, 3);
    for (node, value) in &wanted {
        assert!(
            (knob_value(&st, node, "ratio") - value).abs() < 1e-2,
            "{node} ratio reached the source"
        );
    }
    let recompiled = muz_score::compile_target(&piece).expect("applied source compiles");
    assert_eq!(recompiled.topology.piece_name, "desk_write_back");

    // Applied and superseded records stay on disk but are not pending, so neither a direct
    // reload nor a scanner snapshot brings a card back.
    assert!(change_file_count(tmp.path()) >= 3);
    assert!(pending(tmp.path()).is_empty());
    st.reload_collaboration_from_disk(tmp.path());
    assert!(st.edits.changes.is_empty());
    st.apply_collab_snapshot(load_collab_snapshot(tmp.path()).unwrap());
    assert!(st.edits.changes.is_empty());
    assert_eq!(st.document.revision, 3);
}

#[test]
fn D_desk_apply_all_reports_an_unappliable_edit_and_still_applies_the_rest() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_mix_piece(tmp.path());

    // No device or argument of this name exists in the source, so this record cannot anchor.
    // Load a malformed external record. A new Desk gesture now fails preflight.
    let root = tmp.path();
    let store = muz_workspace::CollaborationStore::open(root).unwrap();
    let record = muz_proto::ChangeRecord::new(
        muz_workspace::generate_ulid(),
        store.revision().unwrap(),
        store.base_digest(None).unwrap(),
        "stale control",
        vec![muz_proto::ChangeMutation::Param(
            muz_proto::ParamOverrideOp {
                scope: None,
                node_path: "bass_trk.no_such_device".into(),
                param: ParamIdx(0),
                param_id: "no_such_param".into(),
                from_value: 0.,
                to_value: 1.,
            },
        )],
    );
    store.stage_change(&record).unwrap();
    st.reload_collaboration_from_disk(root);
    let mut wanted = Vec::new();
    for (node, norm) in [("bass_trk.comp", 0.25), ("band.comp", 0.75)] {
        let (si, pi) = knob(&st, node, "ratio");
        st.set_strip_param_norm(si, pi, norm, true);
        wanted.push((node, st.strips[si].params[pi].value));
    }

    st.apply_all_mix_changes();
    let banner = st
        .error_banner
        .clone()
        .expect("the failed edit is reported");
    assert!(
        banner.contains("Applied 2 mix edit(s); 1 failed"),
        "{banner}"
    );
    for (node, value) in &wanted {
        assert!((knob_value(&st, node, "ratio") - value).abs() < 1e-2);
    }
    assert_eq!(
        st.edits.changes.len(),
        1,
        "the unappliable edit stays pending"
    );
    assert_eq!(
        only_param(&st.edits.changes[0].record).node_path,
        "bass_trk.no_such_device"
    );
    assert_eq!(st.document.revision, 2);
}

// ---------------------------------------------------------------- A7: discard

#[test]
fn D_desk_discard_and_reset_withdraw_through_the_store_and_delete_no_record() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_mix_piece(tmp.path());

    // Discard a pending card.
    let (si, pi) = knob(&st, "bass_trk.comp", "ratio");
    let source_norm = st.strips[si].params[pi].normalized;
    let source_value = st.strips[si].params[pi].value;
    st.set_strip_param_norm(si, pi, 0.9, true);
    let discarded = st.edits.changes[0].record.ulid.clone();
    st.revert_change_card(0);
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    assert_eq!(st.strips[si].params[pi].value, source_value);

    // Move a control and bring it back to its source value.
    st.set_strip_param_norm(si, pi, 0.1, true);
    let reset = st.edits.changes[0].record.ulid.clone();
    st.set_strip_param_norm(si, pi, source_norm, true);
    assert!(st.edits.changes.is_empty());

    for ulid in [&discarded, &reset] {
        assert!(
            tmp.path()
                .join(".muzdesk/changes/discarded")
                .join(format!("{ulid}.toml"))
                .is_file(),
            "withdrawn record files stay on disk"
        );
    }
    assert!(pending(tmp.path()).is_empty());
    st.reload_collaboration_from_disk(tmp.path());
    assert!(
        st.edits.changes.is_empty(),
        "withdrawn records do not reappear"
    );

    // An applied record can be neither withdrawn nor removed.
    st.set_strip_param_norm(si, pi, 0.6, true);
    let applied = st.edits.changes[0].clone();
    CollaborationStore::open(tmp.path())
        .unwrap()
        .apply_staged_change(&applied.record.ulid, 1, None)
        .unwrap();
    st.revert_change_card(0);
    assert!(
        st.error_banner
            .as_deref()
            .is_some_and(|b| b.contains("store.not_staged")),
        "{:?}",
        st.error_banner
    );
    assert!(
        tmp.path()
            .join(".muzdesk/changes/applied")
            .join(format!("{}.toml", applied.record.ulid))
            .is_file()
    );
    assert!(
        st.edits.changes.is_empty(),
        "the reload shows it is no longer pending"
    );
    assert_ne!(std::fs::read_to_string(&piece).unwrap(), MIX_PIECE);
}

// ---------------------------------------------------------------- W1: revision

#[test]
fn D_desk_revision_has_one_source_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_mix_piece(tmp.path());
    assert_eq!(
        st.document.revision, 0,
        "a project that has no store yet is at the store's revision 0"
    );

    // Following a source edit reloads audio; it is not a revision.
    st.document.pending_workspace = Some(Box::new(crate::state::PreparedSource::prepare(
        st.document.workspace.clone(),
    )));
    st.apply_pending_workspace();
    assert_eq!(st.document.revision, 0);

    let (si, pi) = knob(&st, "bass_trk.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.9, true);
    let store = CollaborationStore::open(tmp.path()).unwrap();
    assert_eq!(
        st.edits.changes[0].record.base_revision,
        store.revision().unwrap()
    );

    st.apply_change_card(0)
        .expect("apply is not refused as stale");
    assert_eq!(st.document.revision, 1);
    assert_eq!(store.revision().unwrap(), 1);
}

// ---------------------------------------------------------------- W1: rescan off the UI thread

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = poll() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_note(dir: &Path, body: &str) -> NoteRecord {
    let note = NoteRecord {
        ulid: muz_workspace::generate_ulid(),
        base_revision: 0,
        section: None,
        span: None,
        part_id: None,
        body: body.into(),
        attached_changes: Vec::new(),
    };
    CollaborationStore::open(dir)
        .unwrap()
        .write_note(&note)
        .unwrap();
    note
}

#[test]
fn D_desk_scanner_reads_off_thread_and_drops_scans_older_than_a_local_mutation() {
    let tmp = tempfile::tempdir().unwrap();
    let first = write_note(tmp.path(), "first");
    // A long interval: every scan in this test is one we asked for.
    let scanner =
        CollabScanner::start(tmp.path().to_path_buf(), Duration::from_secs(3600), None).unwrap();

    scanner.request();
    let snap = wait_for("first snapshot", || scanner.take_latest());
    assert_eq!(snap.notes, std::slice::from_ref(&first));
    assert_eq!(snap.store.as_ref().map(|v| v.revision), Ok(0));

    // An unchanged directory produces no further snapshot.
    scanner.request();
    std::thread::sleep(Duration::from_millis(150));
    assert!(scanner.take_latest().is_none());

    // A scan that finished before a local mutation must not be handed over afterwards.
    let second = write_note(tmp.path(), "second");
    scanner.request();
    std::thread::sleep(Duration::from_millis(300));
    scanner.note_local_mutation();
    assert!(scanner.take_latest().is_none(), "stale snapshot dropped");

    scanner.request();
    let snap = wait_for("fresh snapshot", || scanner.take_latest());
    assert_eq!(snap.notes, [second, first], "newest first");
}

#[test]
fn D_desk_poll_ingests_background_scans_without_reading_the_disk_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_mix_piece(tmp.path());
    st.restart_watcher(None);
    assert!(
        st.services.collab_scanner.is_some(),
        "a project folder gets a background scanner"
    );

    // Another process stages a change and leaves a note.
    let store = CollaborationStore::open(tmp.path()).unwrap();
    let record = ChangeRecord {
        ulid: muz_workspace::generate_ulid(),
        base_revision: store.revision().unwrap(),
        base_tree_digest: muz_workspace::compute_mz_tree_digest(tmp.path()).unwrap(),
        summary: "band.comp ratio".into(),
        mutations: vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "band.comp".into(),
            param: ParamIdx(1),
            param_id: "ratio".into(),
            from_value: 3.0,
            to_value: 5.0,
        })],
        target_file: None,
        // `band` is fed by both tracks.
        acknowledged_shared_buses: vec!["band".into()],
    };
    store.stage_change(&record).unwrap();
    let note = write_note(tmp.path(), "from elsewhere");

    wait_for("background scan to reach the desk state", || {
        st.ingest_collab_scans();
        (st.edits.changes.len() == 1 && st.notes.len() == 1).then_some(())
    });
    assert_eq!(st.edits.changes[0].record, record);
    assert_eq!(st.notes[0], note);

    // Once applied elsewhere, the card goes away and stays away.
    store.apply_staged_change(&record.ulid, 0, None).unwrap();
    wait_for("applied card to disappear", || {
        st.ingest_collab_scans();
        st.edits.changes.is_empty().then_some(())
    });
    assert_eq!(st.document.revision, 1);
    st.shutdown();
}

#[test]
fn D_desk_unreadable_collaboration_records_are_reported_not_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_mix_piece(tmp.path());
    let good = write_note(tmp.path(), "readable");
    std::fs::write(
        tmp.path().join(".muzdesk/notes/01BROKENNOTE.toml"),
        "this is = = not toml",
    )
    .unwrap();

    let snap = load_collab_snapshot(tmp.path()).unwrap();
    assert_eq!(
        snap.unreadable,
        [PathBuf::from(".muzdesk/notes/01BROKENNOTE.toml")]
    );
    assert_eq!(snap.notes, std::slice::from_ref(&good));

    assert!(st.apply_collab_snapshot(snap.clone()));
    let banner = st.error_banner.clone().expect("unreadable record reported");
    assert!(banner.contains("01BROKENNOTE.toml"), "{banner}");
    assert_eq!(st.notes, [good]);

    // The same read again raises nothing new.
    st.dismiss_error();
    assert!(!st.apply_collab_snapshot(snap));
    assert!(st.error_banner.is_none());
}

// ---------------------------------------------------------------- D8: A/B/X

#[test]
fn D_desk_abx_hidden_assignment_is_drawn_per_trial_from_an_unshown_seed() {
    // Per trial: both assignments occur, and the sequence depends on the seed.
    let draw = |seed: u64| -> Vec<bool> {
        let mut abx = AbxState::with_trial_seed(seed);
        (0..64).map(|_| abx.begin_trial()).collect()
    };
    let a = draw(1);
    assert!(
        a.contains(&true) && a.contains(&false),
        "X is not always B: {a:?}"
    );
    assert_eq!(a, draw(1));
    assert_ne!(a, draw(2));

    // Unseeded comparators do not share a sequence.
    let entropy = || -> Vec<bool> {
        let mut abx = AbxState::default();
        (0..64).map(|_| abx.begin_trial()).collect()
    };
    assert_ne!(entropy(), entropy());

    // Nothing shown before the reveal depends on the assignment, and the seed is never printed.
    let mut shown = std::collections::BTreeSet::new();
    for seed in 0..32 {
        let mut abx = AbxState::with_trial_seed(seed);
        abx.active = AbxSide::X;
        abx.lufs_a = Some(-14.0);
        abx.lufs_b = Some(-9.0);
        let debug = format!("{abx:?}");
        shown.insert((
            abx.status_text(),
            abx.active_lufs().map(f32::to_bits),
            debug.clone(),
        ));
        assert!(debug.contains("TrialRng(..)"), "{debug}");
        assert!(debug.contains("hidden_x_is_b: \"(hidden)\""), "{debug}");
    }
    let shown: Vec<_> = shown.into_iter().collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!((shown[0].0.as_str(), shown[0].1), ("Blind X", None));

    // After the reveal the truth is shown, whichever way the draw went.
    let mut abx = AbxState::with_trial_seed(7);
    abx.active = AbxSide::X;
    abx.lufs_a = Some(-14.0);
    abx.lufs_b = Some(-9.0);
    abx.revealed = true;
    let (label, lufs) = if abx.hidden_x_is_b {
        ("X = B", -9.0)
    } else {
        ("X = A", -14.0)
    };
    assert_eq!(abx.status_text(), label);
    assert_eq!(abx.active_lufs(), Some(lufs));
}

#[test]
fn D_desk_hiding_the_reveal_starts_a_new_trial() {
    let mut st = DeskState::demo_session(true);
    st.abx.reseed_trials(11);
    st.switch_abx(AbxSide::X);

    let mut seen = Vec::new();
    for _ in 0..48 {
        assert!(!st.abx.revealed);
        assert_eq!(st.abx.status_text(), "Blind X");
        st.toggle_abx_reveal();
        assert!(st.abx.revealed);
        let expect = if st.abx.hidden_x_is_b {
            "X = B"
        } else {
            "X = A"
        };
        assert_eq!(st.abx.status_text(), expect);
        seen.push(st.abx.hidden_x_is_b);
        st.toggle_abx_reveal();
    }
    assert!(
        seen.contains(&true) && seen.contains(&false),
        "each trial is drawn afresh: {seen:?}"
    );
}

// ---------------------------------------------------------------- D8 / W4: check-render

#[test]
fn D_desk_check_render_scene_stages_nothing_into_the_project() {
    let tmp = tempfile::tempdir().unwrap();
    let (st, piece) = open_mix_piece(tmp.path());
    let out = tmp.path().join("review.png");
    let opts =
        DeskLaunchOptions::check_render(out.to_string_lossy(), 960, 600).with_scene("review-abx");
    // The picture itself is irrelevant here, so no GPU is needed.
    let report = render_check_png_with(&st, &opts, |rt, _, _, _| {
        assert!(!rt.instances.is_empty());
        Ok(())
    })
    .unwrap();
    assert_eq!(report.scene, "review-abx");
    assert!(
        !tmp.path().join(".muzdesk").exists(),
        "rendering a scene must not create or write the collaboration store"
    );
    assert_eq!(std::fs::read_to_string(&piece).unwrap(), MIX_PIECE);
}

#[test]
fn D_desk_check_render_fails_when_the_render_path_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("shot.png");
    // A stale image from an earlier run must not survive a failed check.
    std::fs::write(&out, b"stale").unwrap();
    let state = DeskState::demo_session(true);
    let opts =
        DeskLaunchOptions::check_render(out.to_string_lossy(), 640, 400).with_scene("mix-view");

    let err = render_check_png_with(&state, &opts, |_, _, _, _| {
        Err(anyhow::anyhow!("headless wgpu adapter unavailable: none"))
    })
    .expect_err("a failed render path is a failed check, not a substitute image");
    let text = format!("{err:#}");
    assert!(text.contains("scene `mix-view`"), "{text}");
    assert!(text.contains("adapter unavailable"), "{text}");
    assert!(!out.exists(), "no image is left behind");
}

#[test]
fn linked_gesture_previews_coalesces_and_applies_the_reviewed_mix() {
    for linked in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("piece.mz");
        let src = MIX_PIECE
            .replace("track bass_trk", "let level = -6dB\ntrack bass_trk")
            .replace("@ -3.0dB", "@ level")
            .replace("@ -6.0dB", "@ level");
        std::fs::write(&file, &src).unwrap();
        let mut st = DeskState::load_project_dir(&file, true);
        let left = strip(&st, "bass_trk");
        let right = strip(&st, "pad_trk");
        st.set_strip_gain_db(left, -9., true);
        assert!(pending(tmp.path()).is_empty());
        let review = st.edits.scope_reviews.front().expect("scope prompt");
        assert_eq!(review.impact.controls.len(), 2);
        assert_eq!(review.impact.source, "let level = -6dB");
        assert!(review.local_error.is_none());
        assert!(st.handle_escape_step());
        assert_eq!(st.strips[left].gain_db, -6.);
        for gain in [-9., -12.] {
            st.set_strip_gain_db(left, gain, true);
            st.choose_scope(Some(linked));
            assert_eq!(st.edits.changes.len(), 1, "{:?}", st.error_banner);
            assert_eq!(pending(tmp.path()).len(), 1);
            assert_eq!(st.strips[left].gain_db, gain);
            assert_eq!(st.strips[right].gain_db, if linked { gain } else { -6. });
        }
        let records = pending(tmp.path());
        let bounce = crate::audition::evaluate_changes(
            &st.document.workspace,
            &records,
            st.document.project_root.as_deref(),
        )
        .unwrap();
        assert!(bounce.failures.is_empty());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), src);
        st.apply_change_card(0).unwrap();
        let applied = muz_score::compile_target(&file).unwrap();
        assert_eq!(applied.topology, bounce.workspace.topology);
        assert_eq!(applied.topology.tracks[0].send_gain_db, -12.);
        assert_eq!(
            applied.topology.tracks[1].send_gain_db,
            if linked { -12. } else { -6. }
        );
    }
}

#[test]
fn a_computed_fader_is_restored_and_explained_before_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("piece.mz");
    std::fs::write(&file, MIX_PIECE.replace("@ -3.0dB", "@ -2dB - 1dB")).unwrap();
    let mut st = DeskState::load_project_dir(&file, true);
    let i = strip(&st, "bass_trk");
    st.set_strip_gain_db(i, -12., true);
    assert!(pending(tmp.path()).is_empty());
    assert_eq!(st.strips[i].gain_db, -3.);
    assert!(
        st.error_banner
            .as_deref()
            .unwrap()
            .contains("expression at bytes")
    );
}
