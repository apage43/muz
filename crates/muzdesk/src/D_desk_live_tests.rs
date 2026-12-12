//! Hardware MIDI routing, real-time scheduling fallback and live-audition evaluation tests.
//! Everything runs headless on temp directories: no window, no audio or MIDI device.

use crate::audition::{AuditionGraph, AuditionKey, ChangeEvaluation, evaluate_changes};
use crate::midi_input::{MidiInputEvent, MidiInputLink};
use crate::mix::compute_live_mix_state;
use crate::state::{DeskLaunchOptions, DeskState, build_strips_from_topology};
use muz_kb::MidiInputOptions;
use muz_kb::midi::MidiReaderError;
use muz_types::ParamIdx;
use muz_types::SessionTopology;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MIDI_PIECE: &str = r#"piece desk_midi_in
meter 4/4
tempo 120bpm
key C major
form main:2

part keys in main : Poly {
  score {
    | c4:w | e4:w |
  }
}

track keys_trk = keys -> synth.studio(cutoff = 900Hz) -> master @ -3.0dB
"#;

fn open_piece(dir: &Path, src: &str) -> DeskState {
    let piece = dir.join("piece.mz");
    std::fs::write(&piece, src).unwrap();
    let st = DeskState::load_project_dir(&piece, true);
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    st
}

fn attach_fake_midi(st: &mut DeskState) -> mpsc::Sender<MidiInputEvent> {
    let (tx, rx) = mpsc::channel();
    st.services.midi_input = Some(MidiInputLink::from_receiver(rx, vec!["Test Keys".into()]));
    tx
}

fn send(tx: &mpsc::Sender<MidiInputEvent>, bytes: &[u8]) {
    let msg = muz_kb::decode_raw_bytes(bytes).expect("decodable packet");
    tx.send(MidiInputEvent::Message(msg)).unwrap();
}

// ---------------------------------------------------------------- hardware MIDI input

#[test]
fn D_desk_midi_input_is_refused_in_silent_check_render_and_check_engine_runs() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("shot.png");
    let opts = DeskLaunchOptions::check_render(out.to_string_lossy(), 320, 200)
        .with_midi_input(MidiInputOptions::default());
    let err = crate::run_desk(opts).expect_err("check-render with MIDI input must fail");
    assert!(err.to_string().contains("MIDI"), "{err}");
    assert!(
        !out.exists(),
        "no image is rendered when the options are refused"
    );

    let opts = DeskLaunchOptions::check_engine(None).with_midi_input(MidiInputOptions::default());
    assert!(crate::run_desk(opts.clone()).is_err());
    assert!(crate::run_check_engine(&opts).is_err());

    // A silent session that was asked for MIDI input reports it and opens nothing.
    let mut st = open_piece(dir.path(), MIDI_PIECE);
    st.services.midi_input_request = Some(MidiInputOptions::default());
    st.ensure_midi_input(None);
    assert!(st.services.midi_input.is_none());
    assert!(st.services.midi_input_request.is_none());
    assert!(
        st.error_banner
            .as_deref()
            .is_some_and(|b| b.contains("MIDI")),
        "{:?}",
        st.error_banner
    );
}

#[test]
fn D_desk_hardware_midi_plays_the_selected_track_through_the_keyboard_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = open_piece(dir.path(), MIDI_PIECE);
    assert!(st.selected_instrument_node().is_some());
    let tx = attach_fake_midi(&mut st);
    assert!(!st.poll_midi_input(), "nothing queued yet");

    send(&tx, &[0x90, 60, 100]);
    assert!(st.poll_midi_input());
    assert!(
        st.keyboard.is_active(60),
        "the strip shows the hardware note"
    );
    assert!(st.noodle.captured.is_empty(), "captured on release");

    // Sustain holds the release until the pedal lifts.
    send(&tx, &[0xB0, 64, 127]);
    send(&tx, &[0x80, 60, 0]);
    send(&tx, &[0x90, 64, 90]);
    send(&tx, &[0x80, 64, 0]);
    st.poll_midi_input();
    assert!(st.noodle.captured.is_empty(), "pedal holds both notes");
    send(&tx, &[0xB0, 64, 0]);
    st.poll_midi_input();
    let mut pitches: Vec<u8> = st.noodle.captured.iter().map(|n| n.pitch_midi).collect();
    pitches.sort_unstable();
    assert_eq!(pitches, vec![60, 64]);
    assert!(st.keyboard.active_pitches().is_empty());

    // Messages the keyboard path cannot play are counted and reported, not dropped unseen.
    send(&tx, &[0xE0, 0, 0x50]);
    st.poll_midi_input();
    assert_eq!(st.services.midi_ignored, 1);
    assert!(st.last_status.contains("pitch bend"), "{}", st.last_status);
}

#[test]
fn D_desk_midi_reader_failure_releases_notes_and_reports_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = open_piece(dir.path(), MIDI_PIECE);
    let tx = attach_fake_midi(&mut st);
    send(&tx, &[0x90, 67, 100]);
    tx.send(MidiInputEvent::Failed(MidiReaderError {
        func: "snd_seq_event_input",
        errno: 19,
    }))
    .unwrap();
    // Anything after the failure is not routed.
    send(&tx, &[0x90, 69, 100]);
    assert!(st.poll_midi_input());
    assert!(st.services.midi_input.is_none());
    assert_eq!(
        st.noodle
            .captured
            .iter()
            .map(|n| n.pitch_midi)
            .collect::<Vec<_>>(),
        vec![67],
        "the held note is released when the input stops"
    );
    assert!(!st.keyboard.is_active(67));
    assert!(!st.keyboard.is_active(69));
    let banner = st.error_banner.clone().unwrap_or_default();
    assert!(banner.contains("snd_seq_event_input"), "{banner}");
}

// ---------------------------------------------------------------- real-time scheduling

#[test]
fn D_desk_realtime_priority_tries_the_rlimit_ceiling_then_falls_back_cleanly() {
    use crate::rt_sched::{RealtimeScheduling, candidate_priorities, promote_with};
    const EPERM: i32 = 1;

    // Unlimited (or privileged): only the desired priority, clamped to the policy range.
    assert_eq!(candidate_priorities(40, None, 1, 99), vec![40]);
    assert_eq!(candidate_priorities(140, None, 1, 99), vec![99]);
    // A lower non-zero ceiling is the fallback; a zero ceiling adds nothing.
    assert_eq!(candidate_priorities(40, Some(20), 1, 99), vec![40, 20]);
    assert_eq!(candidate_priorities(40, Some(0), 1, 99), vec![40]);
    assert_eq!(candidate_priorities(40, Some(95), 1, 99), vec![40]);

    let mut tried = Vec::new();
    let got = promote_with(&[40, 20], Some(20), |p| {
        tried.push(p);
        if p <= 20 { Ok(()) } else { Err(EPERM) }
    });
    assert_eq!(got, RealtimeScheduling::Fifo { priority: 20 });
    assert_eq!(tried, vec![40, 20]);

    let got = promote_with(&[40], Some(0), |_| Err(EPERM));
    assert_eq!(
        got,
        RealtimeScheduling::Denied {
            errno: EPERM,
            rlimit: Some(0)
        }
    );
}

#[cfg(target_os = "linux")]
#[test]
fn D_desk_realtime_promotion_reports_what_the_thread_actually_runs_under() {
    use crate::rt_sched::{RealtimeScheduling, current_policy, promote_current_thread};
    // A throwaway thread, so a granted policy never touches the test harness's threads.
    let (sched, policy) = std::thread::spawn(|| {
        let sched = promote_current_thread();
        (sched, current_policy())
    })
    .join()
    .unwrap();
    match sched {
        RealtimeScheduling::Fifo { priority } => {
            assert!(priority > 0);
            assert_eq!(policy, libc::SCHED_FIFO);
        }
        RealtimeScheduling::Denied { errno, .. } => {
            assert!(
                errno == libc::EPERM || errno == libc::EINVAL,
                "errno {errno}"
            );
            assert_eq!(
                policy,
                libc::SCHED_OTHER,
                "a refusal leaves normal scheduling"
            );
        }
        other => panic!("unexpected outcome on Linux: {other:?}"),
    }
}

#[test]
fn D_desk_silent_engine_never_requests_realtime_and_a_refusal_is_reported_once() {
    use crate::engine::{EngineHandle, compile_default_or_target};
    use crate::rt_sched::RealtimeScheduling;
    use muz_types::ScoreTick;
    use std::time::Duration;

    let (ws, _, _) = compile_default_or_target(None);
    let engine = EngineHandle::start(ws, ScoreTick::ZERO, true, true, None).unwrap();
    assert!(engine.wait_until_ready(Duration::from_secs(60)));
    assert_eq!(
        engine.realtime_scheduling(),
        RealtimeScheduling::NotRequested
    );
    engine.shutdown();

    let dir = tempfile::tempdir().unwrap();
    let mut st = open_piece(dir.path(), MIDI_PIECE);
    let denied = RealtimeScheduling::Denied {
        errno: 1,
        rlimit: Some(0),
    };
    assert!(st.note_audio_scheduling(denied));
    assert!(st.last_status.contains("real-time"), "{}", st.last_status);
    assert!(
        st.error_banner.is_none(),
        "a refusal degrades, it does not fail"
    );
    st.set_status("something else");
    assert!(!st.note_audio_scheduling(denied), "reported once");
    assert_eq!(st.last_status, "something else");
}

// ---------------------------------------------------------------- live audition

const MIX_PIECE: &str = r#"piece desk_audition
meter 4/4
tempo 120bpm
key C major
form main:2

part bass in main : Mono {
  score {
    | c2:w | g2:w |
  }
}

track bass_trk = bass -> synth.studio(cutoff = 900Hz)
  -> [comp(thresh = -14dB, ratio = 2.0)] -> band @ -3.0dB

bus band = [comp(thresh = -12dB, ratio = 3.0)] -> master @ -1.0dB
"#;

fn strip_idx(st: &DeskState, id: &str) -> usize {
    st.strips
        .iter()
        .position(|s| s.id == id)
        .unwrap_or_else(|| panic!("strip `{id}`"))
}

fn knob_idx(st: &DeskState, node_path: &str, param_id: &str) -> (usize, usize) {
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

/// Drive the audition machinery the way `poll` does until the engine plays the evaluation
/// of the current pending records.
fn settle_audition(st: &mut DeskState) {
    // Staging runs on the desk worker once the runtime is up; its cards come back first.
    assert!(st.wait_for_desk_worker(Duration::from_secs(60)));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        st.sync_audition();
        st.poll_background_jobs();
        st.poll_audition_load();
        let ulids: Vec<String> = st
            .edits
            .changes
            .iter()
            .map(|c| c.record.ulid.clone())
            .collect();
        let current = st.edits.audition.requested.as_ref().is_some_and(|k| {
            k.ulids == ulids && k.source_generation == st.document.source_generation
        });
        if current && !st.edits.audition.is_settling() {
            return;
        }
        assert!(Instant::now() < deadline, "audition did not settle");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn edits_topology(st: &DeskState) -> SessionTopology {
    match &st.edits.audition.playing {
        AuditionGraph::Edits(t) => (**t).clone(),
        AuditionGraph::Source => panic!("the engine plays the source, not the pending edits"),
    }
}

fn evaluated_knob(topo: &SessionTopology, node_path: &str, param_id: &str) -> f32 {
    build_strips_from_topology(topo)
        .iter()
        .flat_map(|s| s.params.iter())
        .find(|p| p.node_path == node_path && p.param_id == param_id)
        .map(|p| p.default_value)
        .unwrap_or_else(|| panic!("no `{param_id}` on `{node_path}` in the evaluated graph"))
}

#[test]
fn D_desk_live_audition_plays_the_evaluated_change_records() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = open_piece(dir.path(), MIX_PIECE);
    // A silent engine on a fast null sink, so the evaluation is really loaded and swapped in.
    if st.services.engine.is_none() {
        st.start_runtime(None, true);
    }
    assert!(st.services.engine.is_some());
    let source_text = std::fs::read_to_string(dir.path().join("piece.mz")).unwrap();
    assert!(matches!(st.edits.audition.playing, AuditionGraph::Source));

    // Two quick moves on one knob: the second request waits for the first evaluation,
    // which is then found stale and run again, so the last move is what plays.
    let (bi, bp) = knob_idx(&st, "bass_trk.comp", "ratio");
    st.set_strip_param_norm(bi, bp, 0.2, true);
    st.sync_audition();
    st.set_strip_param_norm(bi, bp, 0.6, true);
    st.sync_audition();
    let staged_bass_ratio = st.strips[bi].params[bp].value;
    let (si, pi) = knob_idx(&st, "band.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.75, true);
    let staged_ratio = st.strips[si].params[pi].value;
    settle_audition(&mut st);

    assert!(
        st.edits.audition.failures.is_empty(),
        "{:?}",
        st.edits.audition.failures
    );
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
    let topo = edits_topology(&st);
    assert!(
        (evaluated_knob(&topo, "bass_trk.comp", "ratio") - staged_bass_ratio).abs() < 1e-2,
        "the last move plays"
    );
    assert!((evaluated_knob(&topo, "band.comp", "ratio") - staged_ratio).abs() < 1e-2);
    let bass_tr = topo
        .tracks
        .iter()
        .find(|t| t.track_id == "bass_trk")
        .unwrap();
    // The node layout is the source's, so live controls keep addressing the same nodes.
    assert_eq!(
        topo.devices.iter().map(|d| d.node_id).collect::<Vec<_>>(),
        st.document
            .topology
            .devices
            .iter()
            .map(|d| d.node_id)
            .collect::<Vec<_>>()
    );

    // Live mix overrides are relative to the graph that plays: an untouched fader carries
    // no offset against the evaluated graph.
    let out_node = bass_tr
        .insert_nodes
        .last()
        .copied()
        .or(bass_tr.instrument_node)
        .unwrap();
    let mix = compute_live_mix_state(st.mix_reference_topology(), &st.strips);
    assert!((mix.overrides[&out_node].gain_scale - 1.0).abs() < 1e-4);

    // Auditioning writes nothing.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("piece.mz")).unwrap(),
        source_text
    );

    // With nothing pending the engine goes back to the source.
    while !st.edits.changes.is_empty() {
        st.revert_change_card(0);
        assert!(st.wait_for_desk_worker(Duration::from_secs(60)));
    }
    settle_audition(&mut st);
    assert!(matches!(st.edits.audition.playing, AuditionGraph::Source));
    assert!(st.edits.audition.failures.is_empty());
    assert!(
        st.services
            .engine
            .as_ref()
            .is_some_and(|e| !e.is_load_pending())
    );
    st.shutdown();
}

#[test]
fn D_desk_live_audition_reports_an_edit_apply_cannot_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = open_piece(dir.path(), MIX_PIECE);
    // No such parameter: `mz apply` refuses the record, so the audition reports it rather
    // than playing something apply will never write. The other edit still plays.
    // Load a malformed external record. A new Desk gesture now fails preflight.
    let root = dir.path();
    let store = muz_workspace::CollaborationStore::open(root).unwrap();
    let record = muz_proto::ChangeRecord::new(
        muz_workspace::generate_ulid(),
        store.revision().unwrap(),
        store.base_digest(None).unwrap(),
        "stale control",
        vec![muz_proto::ChangeMutation::Param(
            muz_proto::ParamOverrideOp {
                scope: None,
                node_path: "bass_trk.comp".into(),
                param: ParamIdx(0),
                param_id: "no_such_param".into(),
                from_value: 0.,
                to_value: 1.,
            },
        )],
    );
    store.stage_change(&record).unwrap();
    st.reload_collaboration_from_disk(root);
    let bad = st.edits.changes[0].record.ulid.clone();
    let (si, pi) = knob_idx(&st, "band.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.75, true);
    let staged_ratio = st.strips[si].params[pi].value;
    settle_audition(&mut st);

    let why = st
        .audition_failure(&bad)
        .expect("the unwritable edit is reported on its card");
    assert!(why.starts_with("store."), "{why}");
    assert_eq!(st.edits.audition.failures.len(), 1);
    assert!(
        st.error_banner
            .as_deref()
            .is_some_and(|b| b.contains("do not sound as staged")),
        "{:?}",
        st.error_banner
    );
    let topo = edits_topology(&st);
    assert!((evaluated_knob(&topo, "band.comp", "ratio") - staged_ratio).abs() < 1e-2);
    assert_eq!(
        st.edits.changes.len(),
        2,
        "records stay pending for the user to decide"
    );
}

/// A finished evaluation for the current pending records, built from `src` instead of the
/// lens, so control reconciliation is tested independently of what the lens can write.
fn install_synthetic_evaluation(st: &mut DeskState, dir: &Path, src: &str) {
    let ws = muz_score::compile_source_str(&dir.join("piece.mz").to_string_lossy(), src)
        .expect("synthetic evaluation compiles");
    let key = AuditionKey {
        source_generation: st.document.source_generation,
        ulids: st
            .edits
            .changes
            .iter()
            .map(|c| c.record.ulid.clone())
            .collect(),
    };
    st.edits.audition.requested = Some(key.clone());
    st.install_audition(
        key,
        Ok(Box::new(ChangeEvaluation {
            workspace: ws,
            failures: Vec::new(),
        })),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while st.edits.audition.is_settling() {
        st.poll_audition_load();
        assert!(
            Instant::now() < deadline,
            "engine did not swap the graph in"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn D_desk_live_audition_mix_offsets_are_relative_to_the_evaluated_graph() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = open_piece(dir.path(), MIX_PIECE);
    let bass = strip_idx(&st, "bass_trk");
    st.set_strip_gain_db(bass, -4.25, true);
    let out_node = {
        let tr = &st.document.topology.tracks[0];
        tr.insert_nodes
            .last()
            .copied()
            .or(tr.instrument_node)
            .unwrap()
    };
    // Before the evaluation plays, the move is an offset on the source graph.
    let before = compute_live_mix_state(st.mix_reference_topology(), &st.strips);
    assert!(before.overrides[&out_node].gain_scale < 0.95);

    // The evaluated graph carries the new fader, so the offset drops to unity instead of
    // being applied a second time.
    install_synthetic_evaluation(
        &mut st,
        dir.path(),
        &MIX_PIECE.replace("-> band @ -3.0dB", "-> band @ -4.25dB"),
    );
    assert!(
        st.edits.audition.failures.is_empty(),
        "{:?}",
        st.edits.audition.failures
    );
    assert!((st.strips[bass].gain_db - -4.25).abs() < 1e-4);
    let after = compute_live_mix_state(st.mix_reference_topology(), &st.strips);
    assert!((after.overrides[&out_node].gain_scale - 1.0).abs() < 1e-4);
}

#[test]
fn D_desk_live_audition_snaps_a_control_to_what_the_evaluation_produced() {
    let dir = tempfile::tempdir().unwrap();
    let mut st = open_piece(dir.path(), MIX_PIECE);
    let (si, pi) = knob_idx(&st, "band.comp", "ratio");
    let source_value = st.strips[si].params[pi].value;
    st.set_strip_param_norm(si, pi, 0.9, true);
    assert!((st.strips[si].params[pi].value - source_value).abs() > 1e-2);
    let ulid = st.edits.changes[0].record.ulid.clone();

    // The evaluation left the ratio where the source has it.
    install_synthetic_evaluation(&mut st, dir.path(), MIX_PIECE);
    let why = st.audition_failure(&ulid).expect("mismatch reported");
    assert!(why.starts_with("evaluates to"), "{why}");
    assert!(
        (st.strips[si].params[pi].value - source_value).abs() < 1e-3,
        "the knob shows what the engine plays"
    );
    assert!(st.error_banner.is_some());
}

#[test]
fn D_desk_audition_and_apply_agree_on_a_track_defined_in_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("spine.mz"),
        "piece desk_two_files\nmeter 4/4\ntempo 120bpm\nkey C major\nform main:2\n\nbus band = [comp(thresh = -12dB, ratio = 3.0)] -> master @ -1.0dB\n",
    )
    .unwrap();
    std::fs::write(
        root.join("keys.mz"),
        "part keys in main : Poly {\n  score {\n    | c4:w | e4:w |\n  }\n}\n\ntrack keys_trk = keys -> synth.studio(cutoff = 900Hz)\n  -> [comp(thresh = -10dB, ratio = 4.0)] -> band @ -3.0dB\n",
    )
    .unwrap();
    let mut st = DeskState::load_project_dir(root, true);
    assert_eq!(st.document.topology.piece_name, "desk_two_files");
    assert!(st.error_banner.is_none(), "{:?}", st.error_banner);

    let (si, pi) = knob_idx(&st, "keys_trk.comp", "ratio");
    st.set_strip_param_norm(si, pi, 0.8, true);
    let staged = st.strips[si].params[pi].value;
    let records: Vec<_> = st.edits.changes.iter().map(|c| c.record.clone()).collect();

    // The shared evaluation goes through the store's anchor resolution, which finds the
    // track in keys.mz (the in-memory apply only ever edits the entry file).
    let eval = evaluate_changes(
        &st.document.workspace,
        &records,
        st.document.project_root.as_deref(),
    )
    .expect("evaluates");
    assert!(eval.failures.is_empty(), "{:?}", eval.failures);
    let ratio = |topo: &SessionTopology| evaluated_knob(topo, "keys_trk.comp", "ratio");
    assert!((ratio(&eval.workspace.topology) - staged).abs() < 1e-2);

    settle_audition(&mut st);
    assert!(
        st.edits.audition.failures.is_empty(),
        "{:?}",
        st.edits.audition.failures
    );
    assert!((ratio(&edits_topology(&st)) - staged).abs() < 1e-2);

    // Apply writes the same edit the audition played.
    st.apply_change_card(0).expect("applies");
    let applied = muz_score::compile_target(root).expect("applied source compiles");
    assert!((ratio(&applied.topology) - ratio(&edits_topology_or_source(&st))).abs() < 1e-3);
    assert!((ratio(&applied.topology) - staged).abs() < 1e-2);
    settle_audition(&mut st);
    assert!(matches!(st.edits.audition.playing, AuditionGraph::Source));
}

fn edits_topology_or_source(st: &DeskState) -> SessionTopology {
    match &st.edits.audition.playing {
        AuditionGraph::Edits(t) => (**t).clone(),
        AuditionGraph::Source => st.document.topology.clone(),
    }
}
