//! Verification of the desk worker on inputs its first tests did not cover: faders (not only
//! device knobs) after an apply made elsewhere, repeated apply presses while an apply is still
//! running, back-to-back applies without a project folder, and a hand edit before a fader move.
//! Everything runs headless on temp directories: no window, no audio or MIDI device.

use crate::collab::load_collab_snapshot;
use crate::state::DeskState;
use muz_proto::{ChangeMutation, ChangeRecord};
use muz_workspace::CollaborationStore;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
  -> [comp(thresh = -10dB, ratio = 4.0)] -> band @ -6.0dB

bus band = [comp(thresh = -12dB, ratio = 3.0)] -> master @ -1.0dB
"#;

const WAIT: Duration = Duration::from_secs(60);

fn write_piece(dir: &Path) -> PathBuf {
    let piece = dir.join("piece.mz");
    std::fs::write(&piece, PIECE).unwrap();
    piece
}

fn open_threaded(piece: &Path) -> DeskState {
    let mut st = DeskState::load_project_dir(piece, true);
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    st.rebuild_desk_worker(true);
    st
}

fn strip(st: &DeskState, id: &str) -> usize {
    st.strips
        .iter()
        .position(|s| s.id == id)
        .unwrap_or_else(|| panic!("no strip `{id}`"))
}

fn param(record: &ChangeRecord) -> (f32, f32) {
    match record.mutations.as_slice() {
        [ChangeMutation::Param(op)] => (op.from_value, op.to_value),
        other => panic!("expected one param mutation, got {other:?}"),
    }
}

/// Another client (a second desk with an inline worker) stages `pad_trk` at -2 dB and applies
/// it through the store; the first desk has not seen it yet.
fn apply_pad_fader_elsewhere(dir: &Path, piece: &Path) {
    let mut other = DeskState::load_project_dir(piece, true);
    let si = strip(&other, "pad_trk");
    other.set_strip_gain_db(si, -2.0, true);
    assert_eq!(other.edits.changes.len(), 1, "{:?}", other.error_banner);
    let ulid = other.edits.changes[0].record.ulid.clone();
    CollaborationStore::open(dir)
        .unwrap()
        .apply_staged_change(&ulid, 0, None)
        .unwrap();
    assert!(std::fs::read_to_string(piece).unwrap().contains("@ -2dB"));
}

#[test]
fn W_desk_an_untouched_fader_follows_an_apply_made_elsewhere() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = write_piece(tmp.path());
    let mut st = open_threaded(&piece);
    let pad = strip(&st, "pad_trk");
    let bass = strip(&st, "bass_trk");
    // A fader the user moved live without staging keeps its live value.
    st.set_strip_gain_db(bass, -9.0, false);
    assert!((st.strips[pad].gain_db + 6.0).abs() < 1e-4);

    apply_pad_fader_elsewhere(tmp.path(), &piece);
    st.apply_collab_snapshot(load_collab_snapshot(tmp.path()).unwrap());
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    let s = &st.strips[pad];
    assert!(
        (s.default_gain_db + 2.0).abs() < 1e-3,
        "{}",
        s.default_gain_db
    );
    assert!(
        (s.gain_db + 2.0).abs() < 1e-3,
        "the untouched fader plays the applied value, not {}",
        s.gain_db
    );
    assert!((st.strips[bass].gain_db + 9.0).abs() < 1e-3);

    // A move staged now goes from the applied value.
    st.set_strip_gain_db(pad, -4.0, true);
    assert!(st.wait_for_desk_worker(WAIT));
    assert_eq!(st.edits.changes.len(), 1, "{:?}", st.error_banner);
    let (from, to) = param(&st.edits.changes[0].record);
    assert!((from + 2.0).abs() < 1e-3 && (to + 4.0).abs() < 1e-3);
}

#[test]
fn W_desk_without_auto_follow_an_untouched_fader_follows_once_the_update_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = write_piece(tmp.path());
    let mut st = open_threaded(&piece);
    st.auto_follow = false;
    let pad = strip(&st, "pad_trk");

    apply_pad_fader_elsewhere(tmp.path(), &piece);
    st.apply_collab_snapshot(load_collab_snapshot(tmp.path()).unwrap());
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.document.pending_workspace.is_some());
    assert!((st.strips[pad].default_gain_db + 2.0).abs() < 1e-3);
    assert!(
        (st.strips[pad].gain_db + 6.0).abs() < 1e-3,
        "still plays what it played until Update"
    );

    st.apply_pending_workspace();
    assert!(
        (st.strips[pad].gain_db + 2.0).abs() < 1e-3,
        "the untouched fader follows the loaded source, not {}",
        st.strips[pad].gain_db
    );
}

#[test]
fn W_desk_pressing_apply_twice_while_it_runs_applies_once() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = write_piece(tmp.path());
    let mut st = open_threaded(&piece);
    let pad = strip(&st, "pad_trk");
    st.set_strip_gain_db(pad, -4.0, true);
    assert!(st.wait_for_desk_worker(WAIT));
    assert_eq!(st.edits.changes.len(), 1);
    // The card stays until the worker answers; a second press must not apply it again.
    st.apply_change_card(0).unwrap();
    let _ = st.apply_change_card(0);
    st.apply_all_mix_changes();
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    assert_eq!(st.document.revision, 1);
}

#[test]
fn W_desk_back_to_back_applies_without_a_project_folder_keep_both_edits() {
    let mut st = DeskState::demo_session(true);
    assert!(st.document.project_root.is_none());
    st.rebuild_desk_worker(true);
    let knobs: Vec<(usize, usize)> = (0..st.strips.len())
        .flat_map(|si| (0..st.strips[si].params.len()).map(move |pi| (si, pi)))
        .take(2)
        .collect();
    assert_eq!(knobs.len(), 2, "two knobs to move");
    let mut wanted = Vec::new();
    for &(si, pi) in &knobs {
        st.set_strip_param_norm(si, pi, 0.9, true);
        wanted.push(st.strips[si].params[pi].value);
    }
    assert!(st.wait_for_desk_worker(WAIT));
    assert_eq!(st.edits.changes.len(), 2, "{:?}", st.error_banner);
    // Apply both cards without waiting in between, as two quick clicks would.
    st.apply_change_card(0).unwrap();
    st.apply_change_card(1).unwrap();
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(st.edits.changes.is_empty());
    for (&(si, pi), value) in knobs.iter().zip(wanted) {
        let p = &st.strips[si].params[pi];
        assert!(
            (p.default_value - value).abs() < 1e-2,
            "{} {}: source has {}, applied {value}",
            p.node_path,
            p.param_id,
            p.default_value
        );
    }
}

#[test]
fn W_desk_a_fader_move_after_a_hand_edit_is_staged_from_the_edited_value_and_applies() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = write_piece(tmp.path());
    let mut st = open_threaded(&piece);
    let pad = strip(&st, "pad_trk");
    std::fs::write(&piece, PIECE.replace("band @ -6.0dB", "band @ -5.0dB")).unwrap();
    st.set_strip_gain_db(pad, -1.0, true);
    assert!(st.wait_for_desk_worker(WAIT));
    assert_eq!(st.edits.changes.len(), 1, "{:?}", st.error_banner);
    let (from, _) = param(&st.edits.changes[0].record);
    assert!((from + 5.0).abs() < 1e-3, "staged from {from}");
    assert!(
        (st.strips[pad].gain_db + 1.0).abs() < 1e-3,
        "the move stays"
    );
    st.apply_change_card(0).unwrap();
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert!(std::fs::read_to_string(&piece).unwrap().contains("@ -1dB"));
}

/// Hold the collaboration store's lock (as another `mz apply` would) until the returned
/// sender is used or dropped; released after 30 s regardless.
fn hold_store_lock(dir: &Path) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let lock = std::fs::File::open(dir.join(".muzdesk")).unwrap();
    lock.lock().unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _ = released.recv_timeout(Duration::from_secs(30));
        drop(lock);
    });
    (release, holder)
}

#[test]
fn W_desk_saving_a_note_does_not_wait_for_the_store_on_the_ui_thread() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = write_piece(tmp.path());
    let mut st = open_threaded(&piece);
    CollaborationStore::open(tmp.path()).unwrap();
    let (release, holder) = hold_store_lock(tmp.path());
    st.review.note_draft = rune::TextEdit::new("Tighten the low end in bar 2");
    st.save_note();
    assert!(st.desk_worker_busy(), "the write was handed to the worker");
    assert_eq!(st.services.desk_progress.as_deref(), Some("Saving note…"));
    assert!(st.notes.is_empty());
    assert_eq!(st.review.note_draft.text, "Tighten the low end in bar 2");

    release.send(()).unwrap();
    holder.join().unwrap();
    assert!(st.wait_for_desk_worker(WAIT));
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    assert_eq!(st.notes.len(), 1);
    assert!(st.review.note_draft.text.is_empty(), "cleared once saved");
    assert_eq!(st.last_status, "Saved note");
    let on_disk = load_collab_snapshot(tmp.path()).unwrap().notes;
    assert_eq!(on_disk.len(), 1);
    assert_eq!(on_disk[0].body, "Tighten the low end in bar 2");
}

#[test]
fn W_desk_a_refused_answer_is_reported_and_keeps_the_comment() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = write_piece(tmp.path());
    let mut st = open_threaded(&piece);
    // A request the desk shows but the store does not hold (removed elsewhere).
    st.requests.push(muz_proto::RequestRecord {
        blind: false,
        ulid: muz_workspace::generate_ulid(),
        base_revision: 0,
        prompt: "Which take?".into(),
        candidates: vec![
            muz_proto::RequestCandidate {
                id: "a".into(),
                label: "A".into(),
                audio_path: None,
                recommended: false,
            },
            muz_proto::RequestCandidate {
                id: "b".into(),
                label: "B".into(),
                audio_path: None,
                recommended: false,
            },
        ],
    });
    st.review.answer_comment = rune::TextEdit::new("the second one");
    st.submit_request_answer(0, "b");
    assert!(st.wait_for_desk_worker(WAIT));
    let banner = st.error_banner.clone().expect("the refusal is reported");
    assert!(banner.starts_with("Send answer failed:"), "{banner}");
    assert!(st.answers.is_empty());
    assert_eq!(st.review.answer_comment.text, "the second one");
}

#[test]
fn W_desk_vocal_progress_counts_only_singers_and_ignores_cancelled_work() {
    use crate::state::{BgCompletion, BgJobKind};
    use crate::vocals::{DeskVocalTrack, VocalProgress};
    let mut st = DeskState::demo_session(true);
    let phrase = st
        .vocals
        .tracks
        .iter()
        .flat_map(|t| &t.phrases)
        .next()
        .unwrap()
        .clone();
    let singer = |id: &str, n| DeskVocalTrack {
        track_id: id.into(),
        has_external_backend: true,
        phrases: vec![phrase.clone(); n],
        ..Default::default()
    };
    st.vocals.tracks = vec![
        singer("alto", 4),
        DeskVocalTrack {
            has_external_backend: false,
            ..singer("lyrics", 3)
        },
        singer("tenor", 5),
    ];
    let tx = st.services.bg_jobs.sender();
    let start = |st: &mut DeskState| {
        let stamp = st.register_bg_job(BgJobKind::Vocals, String::new()).stamp;
        st.vocal_progress = Some(VocalProgress::new(&st.vocals));
        stamp
    };
    let job = start(&mut st);
    tx.send(BgCompletion::VocalProgress {
        job: job.clone(),
        track: "tenor".into(),
        done: 2,
    })
    .unwrap();
    assert!(st.poll_background_jobs());
    let progress = st.vocal_progress.as_mut().unwrap();
    assert_eq!((progress.ready, progress.total), (6, 9));
    progress.elapsed = 65;
    assert_eq!(progress.detail(), "Track 2/2 · 2/5 phrases · tenor · 1:05");
    st.cancel_bg_job(job.job_id);
    assert!(st.vocal_progress.is_none());
    assert_eq!(st.last_status, "Vocal synthesis cancelled");

    let replacement = start(&mut st);
    tx.send(BgCompletion::VocalProgress {
        job,
        track: "tenor".into(),
        done: 5,
    })
    .unwrap();
    st.poll_background_jobs();
    assert_eq!(st.vocal_progress.as_ref().unwrap().ready, 0);
    tx.send(BgCompletion::VocalsSynthesized {
        job: replacement,
        result: Err("worker failed".into()),
    })
    .unwrap();
    st.poll_background_jobs();
    assert!(st.vocal_progress.is_none());
    assert!(st.last_status.contains("worker failed"));
}

#[test]
fn W_desk_synthesized_vocals_are_prepared_off_the_ui_thread_for_the_source_they_came_from() {
    use crate::state::{BgCompletion, BgJobKind, SynthesizedVocals};
    use crate::vocals::DeskVocals;
    let tmp = tempfile::tempdir().unwrap();
    let piece = write_piece(tmp.path());
    let mut st = DeskState::load_project_dir(&piece, true);
    let shown = st.vocals.clone();
    let prepared = |label: &str, ws: &muz_score::CompiledWorkspace| SynthesizedVocals {
        count: 1,
        vocals: DeskVocals {
            backend_label: label.into(),
            ..DeskVocals::default()
        },
        engine_copy: Box::new(ws.clone()),
    };

    // The source has not changed since synthesis started: the desk takes what the thread read.
    st.vocal_progress = Some(crate::vocals::VocalProgress::new(&st.vocals));
    let job = st.register_bg_job(BgJobKind::Vocals, String::new()).stamp;
    let generation = job.source_generation;
    let done = prepared("read on the synthesis thread", &st.document.workspace);
    let tx = st.services.bg_jobs.sender();
    tx.send(BgCompletion::VocalsSynthesized {
        job: job.clone(),
        result: Ok(done),
    })
    .unwrap();
    st.poll_background_jobs();
    assert!(st.vocal_progress.is_none());
    assert_eq!(st.vocals.backend_label, "read on the synthesis thread");
    assert_eq!(st.last_status, "Synthesized 1 vocal track(s)");

    // The source was reloaded meanwhile: the earlier source's result is not installed.
    let job = st.register_bg_job(BgJobKind::Vocals, String::new()).stamp;
    let done = prepared("for an earlier source", &st.document.workspace);
    st.apply_workspace_hot(
        st.document.workspace.clone(),
        false,
        false,
        "reloaded".into(),
    );
    assert_ne!(st.document.source_generation, generation);
    tx.send(BgCompletion::VocalsSynthesized {
        job,
        result: Ok(done),
    })
    .unwrap();
    st.poll_background_jobs();
    assert_eq!(st.vocals, shown, "the vocals of the source shown now");
}
