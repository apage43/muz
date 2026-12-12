//! Verification of the D-desk fixes against variations their own tests do not cover.
//! Everything runs headless on temp directories: no window, no audio or MIDI device.

use crate::collab::CollabScanner;
use crate::state::DeskState;
use muz_proto::{ChangeMutation, ChangeRecord, ParamOverrideOp};
use muz_types::ParamIdx;
use muz_workspace::CollaborationStore;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PIECE: &str = r#"piece desk_verify
meter 4/4
tempo 120bpm
key C major
form main:2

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
  -> [comp(thresh = -10dB, ratio = 4.0)] -> master @ -6.0dB

bus band = [comp(thresh = -12dB, ratio = 3.0)] -> master @ -1.0dB
bus master = [comp(thresh = -8dB, ratio = 1.5)]
"#;

fn open(dir: &Path) -> (DeskState, PathBuf) {
    let piece = dir.join("piece.mz");
    std::fs::write(&piece, PIECE).unwrap();
    let st = DeskState::load_project_dir(&piece, true);
    assert_eq!(st.document.topology.piece_name, "desk_verify");
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    (st, piece)
}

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

fn pending(dir: &Path) -> Vec<ChangeRecord> {
    CollaborationStore::open(dir)
        .unwrap()
        .list_pending_changes()
        .unwrap()
}

fn to_value(record: &ChangeRecord) -> f32 {
    match record.mutations.as_slice() {
        [ChangeMutation::Param(op)] => op.to_value,
        other => panic!("expected one param mutation, got {other:?}"),
    }
}

fn only_param_from(record: &ChangeRecord) -> f32 {
    match record.mutations.as_slice() {
        [ChangeMutation::Param(op)] => op.from_value,
        other => panic!("expected one param mutation, got {other:?}"),
    }
}

#[test]
fn D_desk_master_bus_inserts_offer_knobs_and_its_fader_stage_does_not() {
    let tmp = tempfile::tempdir().unwrap();
    let (st, _) = open(tmp.path());
    let paths: std::collections::BTreeSet<&str> = st
        .strips
        .iter()
        .flat_map(|s| s.params.iter().map(|p| p.node_path.as_str()))
        .collect();
    assert!(paths.contains("master.comp"), "{paths:?}");
    assert!(paths.contains("band.comp"), "{paths:?}");
    for stage in [
        "master",
        "master.in",
        "band",
        "band.in",
        "bass_trk.out",
        "pad_trk.out",
    ] {
        assert!(
            !paths.contains(stage),
            "fader stage `{stage}` offers knobs: {paths:?}"
        );
    }
}

#[test]
fn D_desk_a_control_moved_back_then_again_stages_a_fresh_record() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open(tmp.path());
    let (si, pi) = knob(&st, "master.comp", "ratio");
    let source_norm = st.strips[si].params[pi].normalized;
    st.set_strip_param_norm(si, pi, 0.8, true);
    st.set_strip_param_norm(si, pi, source_norm, true);
    assert!(pending(tmp.path()).is_empty());
    st.set_strip_param_norm(si, pi, 0.3, true);
    let last = st.strips[si].params[pi].value;
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    let on_disk = pending(tmp.path());
    assert_eq!(on_disk.len(), 1);
    assert!((to_value(&on_disk[0]) - last).abs() < 1e-6);
}

/// The card list can lag the store (another process applied or rebased the record before
/// the background scan reached us). A move on that control is still a valid edit.
#[test]
fn D_desk_moving_a_control_whose_card_went_stale_stages_the_move() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open(tmp.path());
    let (si, pi) = knob(&st, "band.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.8, true);
    let first = st.edits.changes[0].record.clone();

    // Applied elsewhere; the desk has not rescanned yet.
    CollaborationStore::open(tmp.path())
        .unwrap()
        .apply_staged_change(&first.ulid, 0, None)
        .unwrap();
    st.set_strip_param_norm(si, pi, 0.2, true);
    let staged = st.strips[si].params[pi].value;
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    let on_disk = pending(tmp.path());
    assert_eq!(on_disk.len(), 1, "{on_disk:?}");
    assert!((to_value(&on_disk[0]) - staged).abs() < 1e-6);
    assert_eq!(on_disk[0].base_revision, 1);
    assert_eq!(st.edits.changes.len(), 1);
    assert_eq!(st.edits.changes[0].record, on_disk[0]);

    // The apply elsewhere changed the source value. The desk stages the move from the value
    // the source has now (not the one it last compiled), so the store applies it.
    assert!(
        (only_param_from(&on_disk[0]) - to_value(&first)).abs() < 1e-2,
        "staged from the value the outside apply wrote"
    );
    assert!(
        (st.strips[si].params[pi].default_value - to_value(&first)).abs() < 1e-2,
        "the desk shows the refreshed source value"
    );
    CollaborationStore::open(tmp.path())
        .unwrap()
        .apply_staged_change(&on_disk[0].ulid, 0, None)
        .expect("a move staged after an apply elsewhere is not refused as stale");

    // Rebased elsewhere (superseded by a new id); the desk still holds the old id.
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open(tmp.path());
    let (si, pi) = knob(&st, "band.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.8, true);
    let held = st.edits.changes[0].record.clone();
    std::fs::write(
        tmp.path().join("piece.mz"),
        std::fs::read_to_string(tmp.path().join("piece.mz")).unwrap() + "// note\n",
    )
    .unwrap();
    let store = CollaborationStore::open(tmp.path()).unwrap();
    let digest = muz_workspace::compute_mz_tree_digest(tmp.path()).unwrap();
    let (rebased, _) = store.rebase_changes(&digest).unwrap();
    assert_eq!(rebased.len(), 1);
    st.set_strip_param_norm(si, pi, 0.6, true);
    let staged = st.strips[si].params[pi].value;
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    let on_disk = pending(tmp.path());
    assert_eq!(
        on_disk.len(),
        1,
        "the rebased copy is superseded too: {on_disk:?}"
    );
    assert!((to_value(&on_disk[0]) - staged).abs() < 1e-6);
    assert_ne!(on_disk[0].ulid, held.ulid);
}

fn rebase_elsewhere(dir: &Path) {
    let piece = dir.join("piece.mz");
    let text = std::fs::read_to_string(&piece).unwrap() + "// note\n";
    std::fs::write(&piece, text).unwrap();
    let store = CollaborationStore::open(dir).unwrap();
    let digest = muz_workspace::compute_mz_tree_digest(dir).unwrap();
    let (rebased, _) = store.rebase_changes(&digest).unwrap();
    assert_eq!(rebased.len(), 1);
}

#[test]
fn D_desk_discarding_or_resetting_a_card_rebased_elsewhere_withdraws_the_rebased_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open(tmp.path());
    let (si, pi) = knob(&st, "band.comp", "ratio");
    let source_norm = st.strips[si].params[pi].normalized;

    st.set_strip_param_norm(si, pi, 0.8, true);
    rebase_elsewhere(tmp.path());
    st.revert_change_card(0);
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(
        pending(tmp.path()).is_empty(),
        "the rebased copy is withdrawn"
    );

    st.set_strip_param_norm(si, pi, 0.8, true);
    rebase_elsewhere(tmp.path());
    st.set_strip_param_norm(si, pi, source_norm, true);
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(pending(tmp.path()).is_empty(), "back at the source value");
    assert!(st.edits.changes.is_empty());
}

#[test]
fn D_desk_apply_all_after_an_outside_source_edit_applies_every_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open(tmp.path());
    let mut wanted = Vec::new();
    for (node, norm) in [("bass_trk.comp", 0.15), ("master.comp", 0.65)] {
        let (si, pi) = knob(&st, node, "ratio");
        st.set_strip_param_norm(si, pi, norm, true);
        wanted.push((node, st.strips[si].params[pi].value));
    }
    // The source changes underneath the staged records (a text edit elsewhere).
    let edited = std::fs::read_to_string(&piece).unwrap() + "// edited by hand\n";
    std::fs::write(&piece, edited).unwrap();

    st.apply_all_mix_changes();
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    for (node, value) in &wanted {
        assert!(
            (knob_value(&st, node, "ratio") - value).abs() < 1e-2,
            "{node}"
        );
    }
    assert!(
        std::fs::read_to_string(&piece)
            .unwrap()
            .contains("// edited by hand")
    );
}

#[test]
fn D_desk_scanner_rereads_promptly_after_a_scan_that_raced_a_local_mutation() {
    let tmp = tempfile::tempdir().unwrap();
    CollaborationStore::open(tmp.path()).unwrap();
    // A long interval: nothing but the scanner's own retry may produce the second snapshot.
    let scanner =
        CollabScanner::start(tmp.path().to_path_buf(), Duration::from_secs(3600), None).unwrap();
    scanner.request();
    let deadline = Instant::now() + Duration::from_secs(10);
    while scanner.take_latest().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Keep bumping the epoch while scans run so at least one scan races; once we stop, the
    // scanner must read again on its own rather than wait out its interval.
    let store = CollaborationStore::open(tmp.path()).unwrap();
    let record = ChangeRecord {
        ulid: muz_workspace::generate_ulid(),
        base_revision: 0,
        base_tree_digest: muz_workspace::compute_mz_tree_digest(tmp.path()).unwrap(),
        summary: String::new(),
        mutations: vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "x".into(),
            param: ParamIdx(0),
            param_id: "x".into(),
            from_value: 0.0,
            to_value: 1.0,
        })],
        target_file: None,
        acknowledged_shared_buses: Vec::new(),
    };
    store.stage_change(&record).unwrap();
    scanner.request();
    for _ in 0..50 {
        scanner.note_local_mutation();
        std::thread::sleep(Duration::from_micros(200));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(snap) = scanner.take_latest() {
            assert_eq!(snap.store.unwrap().pending_changes, [record]);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no fresh snapshot after a raced scan"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn D_desk_check_render_to_an_unwritable_path_fails_before_rendering() {
    use crate::headless::render_check_png_with;
    use crate::state::DeskLaunchOptions;
    let tmp = tempfile::tempdir().unwrap();
    // The output path is a directory: the image cannot be written there.
    let out = tmp.path().join("shot.png");
    std::fs::create_dir(&out).unwrap();
    let state = DeskState::demo_session(true);
    let opts = DeskLaunchOptions::check_render(out.to_string_lossy(), 320, 200);
    let mut rasterised = false;
    let err = render_check_png_with(&state, &opts, |_, _, _, _| {
        rasterised = true;
        Ok(())
    })
    .expect_err("an output path that cannot hold the image fails the check");
    assert!(!rasterised);
    assert!(format!("{err:#}").contains("shot.png"), "{err:#}");
    assert!(out.is_dir(), "nothing at the output path is replaced");
}

#[test]
fn D_desk_update_displays_conflicts_on_the_original_card() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut desk, path) = open(tmp.path());
    let (si, pi) = knob(&desk, "band.comp", "ratio");
    desk.set_strip_param_norm(si, pi, 0.8, true);
    let staged = pending(tmp.path());
    std::fs::write(&path, PIECE.replace("ratio = 3.0", "ratio = 5.0")).unwrap();
    desk.rebase_all_changes();
    assert_eq!(pending(tmp.path()), staged);
    assert!(desk.edits.rebase_conflicts[&staged[0].ulid].contains("ratio"));
    desk.shell.rail = Some(crate::Rail::Review);
    desk.shell.review_tab = crate::ReviewTab::PendingEdits;
    desk.viewport = (1280., 720.);
    let mut rt = rune::Runtime::new(
        desk,
        crate::view::desk_view,
        (1280., 720.),
        rune::Env::new(true, 1.),
    );
    rt.frame(0.);
    rt.frame(0.016);
    assert!(rt.presented("chg-error-0").is_some());
    assert!(rt.presented("chg-scope-0-0").is_some());
}
