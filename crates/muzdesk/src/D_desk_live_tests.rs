//! Hardware MIDI routing, real-time scheduling fallback and live-audition evaluation tests.
//! Everything runs headless on temp directories: no window, no audio or MIDI device.

use crate::midi_input::{MidiInputEvent, MidiInputLink};
use crate::state::{DeskLaunchOptions, DeskState};
use muz_kb::midi::MidiReaderError;
use muz_kb::{MidiInputOptions, MidiMsg};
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
    assert!(matches!(
        muz_kb::decode_raw_bytes(&[0x90, 69, 1]),
        Some(MidiMsg::NoteOn { .. })
    ));
}
