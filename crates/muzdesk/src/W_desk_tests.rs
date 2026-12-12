//! Desk worker tests: store writes and compiles run off the UI thread and come back by
//! message, progress and errors reach the status line, and an apply made elsewhere
//! refreshes the source values the desk stages moves from.
//! Everything runs headless on temp directories: no window, no audio or MIDI device.

use crate::collab::load_collab_snapshot;
use crate::desk_worker::{DeskCommand, DeskMessage, DeskReply, DeskWorkerCore};
use crate::state::{BgCompletion, DeskState, PreparedSource};
use muz_proto::{ChangeMutation, ChangeRecord};
use muz_workspace::CollaborationStore;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

const PIECE: &str = r#"piece desk_worker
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
  -> [comp(thresh = -10dB, ratio = 4.0)] -> band @ -6.0dB

bus band = [comp(thresh = -12dB, ratio = 3.0)] -> master @ -1.0dB
"#;

const WAIT: Duration = Duration::from_secs(60);

/// A desk on `PIECE` whose worker runs on its own thread, as in a running session.
fn open_threaded(dir: &Path) -> (DeskState, PathBuf) {
    let piece = dir.join("piece.mz");
    std::fs::write(&piece, PIECE).unwrap();
    let mut st = DeskState::load_project_dir(&piece, true);
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    st.rebuild_desk_worker(true);
    assert!(st.services.desk_worker.is_threaded());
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

fn param(record: &ChangeRecord) -> (f32, f32) {
    match record.mutations.as_slice() {
        [ChangeMutation::Param(op)] => (op.from_value, op.to_value),
        other => panic!("expected one param mutation, got {other:?}"),
    }
}

fn pending(dir: &Path) -> Vec<ChangeRecord> {
    CollaborationStore::open(dir)
        .unwrap()
        .list_pending_changes()
        .unwrap()
}

/// Hold the collaboration store's lock (as another `mz apply` would) until the returned
/// sender is used or dropped; released after 30 s regardless, so a regression that blocks
/// the calling thread fails its assertions instead of hanging the suite.
fn hold_store_lock(dir: &Path) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let lock = File::open(dir.join(".muzdesk")).unwrap();
    lock.lock().unwrap();
    let (release, released) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _ = released.recv_timeout(Duration::from_secs(30));
        drop(lock);
    });
    (release, holder)
}

#[test]
fn W_desk_apply_runs_on_the_worker_while_the_ui_thread_returns_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_threaded(tmp.path());
    let mut wanted = Vec::new();
    for (node, norm) in [("bass_trk.comp", 0.15), ("band.comp", 0.55)] {
        let (si, pi) = knob(&st, node, "ratio");
        st.set_strip_param_norm(si, pi, norm, true);
        wanted.push((si, pi, st.strips[si].params[pi].value));
    }
    // Staging is a worker command too: the cards arrive with its results.
    assert!(st.wait_for_desk_worker(WAIT));
    assert_eq!(st.edits.changes.len(), 2, "{:?}", st.error_banner);

    // With the store locked, an apply on the UI thread would block right here.
    let (release, holder) = hold_store_lock(tmp.path());
    st.apply_all_mix_changes();
    assert!(st.desk_worker_busy(), "the apply was handed to the worker");
    assert_eq!(
        st.services.desk_progress.as_deref(),
        Some("Applying 2 edits…")
    );
    st.poll_background_jobs();
    assert!(st.desk_worker_busy(), "the worker waits for the store");
    assert_eq!(st.edits.changes.len(), 2);
    assert_eq!(std::fs::read_to_string(&piece).unwrap(), PIECE);

    release.send(()).unwrap();
    holder.join().unwrap();
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(
        st.services.desk_progress.is_none(),
        "progress ends with the result"
    );
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    assert_eq!(st.document.revision, 2);
    assert_eq!(st.last_status, "Applied 2 mix edit(s) to source");
    assert_ne!(std::fs::read_to_string(&piece).unwrap(), PIECE);
    // The recompiled source came back by message and is what the desk now shows.
    assert_eq!(
        st.document
            .workspace
            .source
            .files
            .values()
            .next()
            .map(AsRef::as_ref),
        Some(std::fs::read_to_string(&piece).unwrap().as_str())
    );
    for (si, pi, value) in wanted {
        let p = &st.strips[si].params[pi];
        assert!((p.default_value - value).abs() < 1e-2, "{}", p.node_path);
    }
}

#[test]
fn W_desk_worker_reports_each_step_of_an_apply_and_the_status_line_shows_it() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = tmp.path().join("piece.mz");
    std::fs::write(&piece, PIECE).unwrap();
    let mut st = DeskState::load_project_dir(&piece, true);
    for (node, norm) in [("bass_trk.comp", 0.15), ("band.comp", 0.55)] {
        let (si, pi) = knob(&st, node, "ratio");
        st.set_strip_param_norm(si, pi, norm, true);
    }
    let records: Vec<(String, String)> = st
        .edits
        .changes
        .iter()
        .map(|c| (c.record.ulid.clone(), c.record.summary.clone()))
        .collect();
    assert_eq!(records.len(), 2);

    let mut core = DeskWorkerCore::new(
        Some(tmp.path().to_path_buf()),
        Some(piece.clone()),
        None,
        None,
    );
    let mut lines = Vec::new();
    let replies = core.execute(
        DeskCommand::Apply {
            records,
            rebase_first: true,
            batch: true,
        },
        &mut |line| lines.push(line),
    );
    assert_eq!(
        lines,
        [
            "Updating pending edits…",
            "Applying edit 1 of 2…",
            "Applying edit 2 of 2…",
            "Compiling the updated source…",
        ]
    );
    let [DeskReply::Applied(outcome)] = replies.as_slice() else {
        panic!("{replies:?}");
    };
    assert_eq!(outcome.applied.len(), 2);
    assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
    assert!(matches!(outcome.source, Some(Ok(_))));

    // A progress line from the running worker replaces the status the desk set on sending.
    st.rebuild_desk_worker(true);
    st.services.desk_jobs_in_flight = 1;
    st.services.desk_progress = Some("Applying 2 edits…".into());
    let generation = st.services.desk_worker.generation();
    let tx = st.services.bg_jobs.sender();
    tx.send(BgCompletion::Desk(DeskMessage::Progress {
        generation,
        text: "Compiling the updated source…".into(),
    }))
    .unwrap();
    st.poll_background_jobs();
    assert_eq!(
        st.services.desk_progress.as_deref(),
        Some("Compiling the updated source…")
    );
    tx.send(BgCompletion::Desk(DeskMessage::Finished {
        generation,
        replies: Vec::new(),
    }))
    .unwrap();
    st.poll_background_jobs();
    assert!(st.services.desk_progress.is_none());
    assert!(!st.desk_worker_busy());
}

#[test]
fn W_desk_a_refused_apply_comes_back_as_an_error_in_the_status_line() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_threaded(tmp.path());
    let (si, pi) = knob(&st, "band.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.8, true);
    assert!(st.wait_for_desk_worker(WAIT));
    assert_eq!(st.edits.changes.len(), 1);

    // The source changes underneath the record and nothing rebases it: a single apply is
    // refused by the store.
    std::fs::write(&piece, format!("{PIECE}// edited by hand\n")).unwrap();
    st.apply_change_card(0).unwrap();
    assert!(st.desk_worker_busy());
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.services.desk_progress.is_none());
    let banner = st.error_banner.clone().expect("the refusal is reported");
    assert!(banner.starts_with("Apply to source failed:"), "{banner}");
    assert_eq!(st.last_status, banner);
    assert_eq!(st.edits.changes.len(), 1, "the edit stays pending");
    assert_eq!(st.document.revision, 0);
}

#[test]
fn W_desk_an_apply_elsewhere_reported_by_the_scanner_refreshes_source_values() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_threaded(tmp.path());
    let (si, pi) = knob(&st, "band.comp", "ratio");
    let first_source = st.strips[si].params[pi].default_value;
    st.set_strip_param_norm(si, pi, 0.8, true);
    assert!(st.wait_for_desk_worker(WAIT));
    let staged = st.edits.changes[0].record.clone();
    let (_, applied_value) = param(&staged);

    // Another client applies it; the desk has not compiled the new source.
    CollaborationStore::open(tmp.path())
        .unwrap()
        .apply_staged_change(&staged.ulid, 0, None)
        .unwrap();
    assert_eq!(st.strips[si].params[pi].default_value, first_source);

    // The scanner reports the new revision: the worker recompiles and the desk shows (and
    // stages from) the source values the apply wrote.
    st.apply_collab_snapshot(load_collab_snapshot(tmp.path()).unwrap());
    assert_eq!(st.document.revision, 1);
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    assert!((st.strips[si].params[pi].default_value - applied_value).abs() < 1e-2);
    assert_eq!(
        st.document
            .workspace
            .source
            .files
            .values()
            .next()
            .map(AsRef::as_ref),
        Some(std::fs::read_to_string(&piece).unwrap().as_str()),
        "auto-follow loads the applied source"
    );
    assert!(
        st.last_status
            .starts_with("Source updated by an apply elsewhere"),
        "{}",
        st.last_status
    );

    // A move staged now is staged from that value and applies.
    st.set_strip_param_norm(si, pi, 0.2, true);
    assert!(st.wait_for_desk_worker(WAIT));
    let on_disk = pending(tmp.path());
    assert_eq!(on_disk.len(), 1);
    assert!((param(&on_disk[0]).0 - applied_value).abs() < 1e-2);
    st.apply_change_card(0).unwrap();
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert_eq!(st.document.revision, 2);
}

#[test]
fn W_desk_without_auto_follow_an_outside_apply_refreshes_only_the_source_values() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_threaded(tmp.path());
    st.auto_follow = false;
    let shown_source = st.document.workspace.source.files.clone();
    let (si, pi) = knob(&st, "bass_trk.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.9, true);
    assert!(st.wait_for_desk_worker(WAIT));
    let staged = st.edits.changes[0].record.clone();
    CollaborationStore::open(tmp.path())
        .unwrap()
        .apply_staged_change(&staged.ulid, 0, None)
        .unwrap();

    st.apply_collab_snapshot(load_collab_snapshot(tmp.path()).unwrap());
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!((st.strips[si].params[pi].default_value - param(&staged).1).abs() < 1e-2);
    assert_eq!(
        st.document.workspace.source.files, shown_source,
        "still playing what it played"
    );
    assert!(
        st.document.pending_workspace.is_some(),
        "the new source waits for Update"
    );
    st.apply_pending_workspace();
    assert_ne!(st.document.workspace.source.files, shown_source);
}

#[test]
fn W_desk_an_outside_apply_that_breaks_the_source_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_threaded(tmp.path());
    std::fs::write(&piece, "piece broken\nthis is not mz\n").unwrap();
    st.send_desk_command(
        DeskCommand::RefreshSource {
            cause: crate::desk_worker::RefreshCause::AppliedElsewhere,
        },
        None,
    );
    assert!(st.wait_for_desk_worker(WAIT));
    let banner = st.error_banner.clone().expect("reported");
    assert!(
        banner.starts_with("The source changed by an apply elsewhere no longer compiles"),
        "{banner}"
    );
    assert_eq!(
        st.document.topology.piece_name, "desk_worker",
        "the desk keeps the last good source"
    );
}

#[test]
fn W_desk_results_of_a_replaced_worker_are_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, _) = open_threaded(tmp.path());
    let old_generation = st.services.desk_worker.generation();
    st.rebuild_desk_worker(true);
    assert_ne!(st.services.desk_worker.generation(), old_generation);
    let stray = PreparedSource::prepare(st.document.workspace.clone());
    let record = ChangeRecord {
        ulid: muz_workspace::generate_ulid(),
        base_revision: 0,
        base_tree_digest: String::new(),
        summary: "from the previous piece".into(),
        mutations: Vec::new(),
        target_file: None,
        acknowledged_shared_buses: Vec::new(),
    };
    st.services
        .bg_jobs
        .sender()
        .send(BgCompletion::Desk(DeskMessage::Finished {
            generation: old_generation,
            replies: vec![
                DeskReply::Staged {
                    record: Box::new(record),
                    replaced: None,
                    revision: Some(7),
                },
                DeskReply::SourceRefreshed {
                    source: Box::new(stray),
                    cause: crate::desk_worker::RefreshCause::AppliedElsewhere,
                },
            ],
        }))
        .unwrap();
    let generation = st.document.source_generation;
    st.poll_background_jobs();
    assert!(st.edits.changes.is_empty());
    assert_eq!(st.document.revision, 0);
    assert_eq!(st.document.source_generation, generation);
}

#[test]
fn W_desk_a_sketch_staged_and_applied_in_one_press_applies_after_it_is_staged() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut st, piece) = open_threaded(tmp.path());
    assert!(
        !st.sketch.notes.is_empty(),
        "the selected track has notes to sketch"
    );
    // Stage and apply are two worker commands; the apply must not overtake the stage.
    let ulid = st.stage_and_apply_sketch_override().unwrap();
    assert!(
        st.edits.changes.is_empty(),
        "no card before the worker answers"
    );
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    assert_eq!(st.document.revision, 1);
    assert!(st.last_status.starts_with("Applied "), "{}", st.last_status);
    let status = CollaborationStore::open(tmp.path())
        .unwrap()
        .change_status(&ulid)
        .unwrap();
    assert_eq!(status, muz_workspace::store::ChangeStatus::Applied);
    assert_ne!(std::fs::read_to_string(&piece).unwrap(), PIECE);
}

#[test]
fn W_desk_without_a_project_folder_apply_compiles_on_the_worker_too() {
    let mut st = DeskState::demo_session(true);
    assert!(st.document.project_root.is_none());
    st.rebuild_desk_worker(true);
    let start_revision = st.document.revision;
    let (si, pi) = (0..st.strips.len())
        .find_map(|si| (!st.strips[si].params.is_empty()).then_some((si, 0)))
        .expect("a knob");
    st.set_strip_param_norm(si, pi, 0.9, true);
    assert!(st.wait_for_desk_worker(WAIT));
    assert_eq!(st.edits.changes.len(), 1, "{:?}", st.error_banner);
    st.apply_change_card(0).unwrap();
    assert!(st.desk_worker_busy());
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.edits.changes.is_empty(), "{:?}", st.error_banner);
    assert_eq!(st.document.revision, start_revision + 1);
}
