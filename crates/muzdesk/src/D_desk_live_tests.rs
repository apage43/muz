//! Hardware MIDI routing, real-time scheduling fallback and live-audition evaluation tests.
//! Everything runs headless on temp directories: no window, no audio or MIDI device.

use crate::midi_input::{MidiInputEvent, MidiInputLink};
use crate::state::{DeskLaunchOptions, DeskState};
use muz_kb::MidiInputOptions;
use muz_kb::midi::MidiReaderError;
use std::path::Path;
use std::sync::mpsc;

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
    st.midi_input = Some(MidiInputLink::from_receiver(rx, vec!["Test Keys".into()]));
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
    st.midi_input_request = Some(MidiInputOptions::default());
    st.ensure_midi_input(None);
    assert!(st.midi_input.is_none());
    assert!(st.midi_input_request.is_none());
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
    assert_eq!(st.midi_ignored, 1);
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
    assert!(st.midi_input.is_none());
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
