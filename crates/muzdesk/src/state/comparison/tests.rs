use super::*;
use muz_workspace::CollaborationStore;
use std::time::{Duration, Instant};

fn tone(root: &Path, id: &str, amp: f32) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut wav = hound::WavWriter::create(root.join(format!("{id}.wav")), spec).unwrap();
    for i in 0..24_000 {
        wav.write_sample(amp * (i as f32 * 440.0 * std::f32::consts::TAU / 48000.0).sin())
            .unwrap();
    }
    wav.finalize().unwrap();
}

fn session(root: &Path) -> DeskState {
    let piece = root.join("piece.mz");
    std::fs::write(
        &piece,
        r#"piece trial
meter 4/4
tempo 120bpm
key C major
form main:1
part pad in main : Poly {
  score {
    | c4:w |
  }
}
track pad_trk = pad -> synth.studio(cutoff = 1.2kHz) -> master @ -6.0dB
"#,
    )
    .unwrap();
    let store = CollaborationStore::open(root).unwrap();
    for _ in 0..2 {
        store
            .write_request(&RequestRecord {
                blind: true,
                ulid: generate_ulid(),
                base_revision: 0,
                prompt: "Which take?".into(),
                candidates: ["A", "B", "C"]
                    .map(|id| muz_proto::RequestCandidate {
                        id: id.into(),
                        label: format!("Take {id}"),
                        audio_path: Some(format!("{id}.wav")),
                        recommended: id == "C",
                    })
                    .into(),
            })
            .unwrap();
    }
    tone(root, "A", 0.5);
    tone(root, "B", 0.25);
    let mut d = DeskState::load_project_dir(&piece, true);
    d.reload_collaboration_from_disk(root);
    assert_eq!(d.requests.len(), 2);
    d
}

fn finish(d: &mut DeskState) -> TrialKey {
    let start = Instant::now();
    while d.abx.rendering() {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(2));
        d.poll_background_jobs();
    }
    assert!(d.abx.clips_loaded(), "{:?}", d.abx.disabled_reason);
    assert!(d.abx.is_level_matched());
    d.abx.key().unwrap().clone()
}

#[test]
fn only_selected_files_contribute_to_the_pair() {
    let tmp = tempfile::tempdir().unwrap();
    let mut d = session(tmp.path());
    let pair = |d: &mut DeskState| {
        d.load_abx_for_request(0);
        finish(d);
        (d.abx.lufs_a, d.abx.lufs_b)
    };
    let reference = pair(&mut d);
    d.load_request_pair(0, ["A".into(), "C".into()]);
    assert!(
        d.abx
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("missing")
    );
    assert!(!d.abx.compare_active);
    tone(tmp.path(), "C", 0.005);
    assert_eq!(reference, pair(&mut d));
    for ids in [["A", "B"], ["A", "C"], ["B", "C"]] {
        d.load_request_pair(0, ids.map(String::from));
        let key = finish(&mut d);
        assert_eq!(key.ids, ids);
        assert_eq!([d.abx.label_a.as_str(), d.abx.label_b.as_str()], ids);
        assert_eq!(key.request.as_ref(), Some(&d.requests[0].ulid));
        d.switch_abx(AbxSide::B);
        if ids[1] == "C" {
            assert!(d.abx.active_lufs().unwrap() < -40.0);
        }
        assert!(d.review.heard_candidates.is_empty());
    }
}

#[test]
fn switched_or_cancelled_requests_cannot_install_a_stale_decode() {
    let tmp = tempfile::tempdir().unwrap();
    let mut d = session(tmp.path());
    d.load_abx_for_request(0);
    let key = d.abx.key().unwrap().clone();
    let job = d.active_bg_job().unwrap().stamp.clone();
    d.focus_request(1);
    assert!(d.abx.key().is_none());
    d.load_abx_for_request(1);
    d.services
        .bg_jobs
        .sender()
        .send(BgCompletion::AbxReady {
            key: key.clone(),
            job,
            offset_secs: 0.0,
            result: Err("late failure".into()),
        })
        .unwrap();
    let new = finish(&mut d);
    d.poll_background_jobs();
    assert_eq!(new.request.as_ref(), Some(&d.requests[1].ulid));
    assert!(d.bg_job_errors.is_empty());
    assert!(!d.observe_playback((key.generation << 3) | 1));
    d.load_abx_for_request(1);
    d.stop_abx_compare();
    d.poll_background_jobs();
    assert!(d.abx.key().is_none());
    assert!(!d.abx.compare_active);
}

#[test]
fn guessing_x_does_not_vote_and_side_b_can_answer_c_after_reordering() {
    let tmp = tempfile::tempdir().unwrap();
    let mut d = session(tmp.path());
    tone(tmp.path(), "C", 0.05);
    d.load_request_pair(0, ["A".into(), "C".into()]);
    let key = finish(&mut d);
    let uid = key.request.unwrap();
    assert_eq!(d.abx.mode, ListeningMode::Preference);
    d.switch_abx(AbxSide::X);
    assert_eq!(d.abx.active_lufs(), None);
    d.guess_x(AbxSide::B);
    assert!(!d.abx.revealed);
    d.observe_playback((key.generation << 3) | 4);
    d.guess_x(AbxSide::B);
    assert!(d.abx.revealed);
    assert!(d.review.pending_request_choice.is_none());
    assert!(d.review.heard_candidates.is_empty());
    d.toggle_abx_reveal();
    assert!(!d.abx.revealed && !d.abx.heard_x());
    assert!(!d.observe_playback((key.generation << 3) | 7));
    d.select_request_candidate(0, "C");
    d.send_pending_request_answer(0);
    assert!(d.answers.is_empty());
    assert!(d.review.confirm_unauditioned_req.is_some());
    d.select_request_candidate(0, "C");
    d.switch_abx(AbxSide::B);
    assert!(d.observe_playback((d.abx.key().unwrap().generation << 3) | 2));
    assert_eq!(
        d.review.heard_candidates,
        BTreeSet::from([(uid.clone(), "C".to_owned())])
    );
    d.requests.swap(0, 1);
    d.send_pending_request_answer(0);
    assert!(d.answers.is_empty());
    d.send_pending_request_answer(1);
    assert!(d.wait_for_desk_worker(Duration::from_secs(5)));
    let stored = CollaborationStore::open(tmp.path())
        .unwrap()
        .list_answers()
        .unwrap();
    assert_eq!(stored.len(), 1, "{:?}", d.error_banner);
    assert_eq!(stored[0].request_ulid, uid);
    assert_eq!(stored[0].chosen_candidate_id.as_deref(), Some("C"));
}

#[test]
fn staged_comparison_owns_its_audio_without_crediting_a_request() {
    let tmp = tempfile::tempdir().unwrap();
    let mut d = session(tmp.path());
    d.load_abx_for_request(0);
    finish(&mut d);
    let pad = d.strips.iter().position(|s| s.id == "pad_trk").unwrap();
    d.set_strip_gain_db(pad, -12.0, true);
    assert!(d.wait_for_desk_worker(Duration::from_secs(5)));
    assert_eq!(d.edits.changes.len(), 1, "{:?}", d.error_banner);
    d.prepare_live_vs_staged_abx();
    let key = finish(&mut d);
    assert_eq!(key.request, None);
    assert!((d.abx.lufs_a.unwrap() - d.abx.lufs_b.unwrap()).abs() > 1.0);
    assert!(d.observe_playback((key.generation << 3) | 3));
    assert!(d.review.heard_candidates.is_empty());
}

#[test]
fn changing_or_discarding_pending_edits_invalidates_a_staged_pair() {
    let tmp = tempfile::tempdir().unwrap();
    let mut d = session(tmp.path());
    let pad = d.strips.iter().position(|s| s.id == "pad_trk").unwrap();
    for gain in [-12.0, -14.0] {
        d.set_strip_gain_db(pad, gain, true);
        assert!(d.wait_for_desk_worker(Duration::from_secs(5)));
        assert_eq!(d.edits.changes.len(), 1);
        assert!(d.abx.key().is_none());
        d.prepare_live_vs_staged_abx();
        finish(&mut d);
        assert!(d.abx.staged());
    }
    d.revert_change_card(0);
    assert!(d.wait_for_desk_worker(Duration::from_secs(5)));
    assert!(d.abx.key().is_none());
    assert!(!d.abx.compare_active);
    assert!(d.edits.changes.is_empty());
    d.shutdown();
}

#[test]
fn pair_readout_keeps_x_blind_even_when_output_lags_a_new_selection() {
    let mut d = DeskState::demo_session(true);
    d.abx.scene_pair();
    d.abx.compare_active = true;
    let g = d.abx.key().unwrap().generation;
    d.transport.output = crate::engine::OutputSource::Trial(g, AbxSide::X);
    assert!(d.output_summary().contains("Silent"));
    d.silent = false;
    let msg = d.output_summary();
    assert_eq!(msg, format!("Last output · pair {g} · X"));
    d.abx.scene_pair();
    assert_eq!(d.output_summary(), msg);
    let loaded = d.abx.pair_summary().unwrap();
    assert!(loaded.contains("A Current source · B Pending edits"));
    assert!(!loaded.contains(&format!("pair {g} ·")));
}

#[test]
fn loaded_owner_stays_distinct_from_an_unavailable_request() {
    use rune::{Env, Runtime};
    let tmp = tempfile::tempdir().unwrap();
    let mut d = session(tmp.path());
    d.requests[0].candidates[0].audio_path = None;
    d.requests[0].candidates[1].audio_path = None;
    d.load_abx_for_request(1);
    let key = finish(&mut d);
    let owner = d.trial_owner();
    assert!(owner.starts_with("Request #2"));
    assert!(owner.contains(key.request.as_ref().unwrap()));
    assert!(!d.abx.pair_summary().unwrap().contains("Take"));
    d.shell.rail = Some(Rail::Review);
    d.shell.review_tab = ReviewTab::ToAnswer;
    d.viewport = (1280., 720.);
    let mut rt = Runtime::new(d, crate::view::desk_view, (1280., 720.), Env::new(true, 1.));
    rt.frame(0.);
    rt.frame(0.016);
    for name in ["trial-owner", "abx-active-bar", "req-unavailable-0"] {
        assert!(rt.presented(name).is_some(), "{name}");
    }
    assert!(rt.presented("req-compare-0-A-B").is_none());
    assert_eq!(rt.state.abx.key(), Some(&key));
    rt.state.load_request_pair(1, ["A".into(), "C".into()]);
    rt.invalidate();
    rt.frame(0.016);
    assert!(rt.state.abx.key().is_none());
    assert!(
        rt.state
            .abx
            .disabled_reason
            .as_ref()
            .unwrap()
            .contains("Request #2")
    );
    assert!(rt.presented("trial-error").unwrap().0[3] > 20.);
}
