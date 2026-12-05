//! MIDI decoding, routing and source selection. Nothing here opens a sequencer or device.

use crate::keyboard::KeyboardEvent;
use crate::midi_route::{
    MidiChannelFilter, MidiConnect, MidiInputOptions, MidiInputRouter, MidiMsg, MidiRoute,
    MidiSourcePort, decode_raw_bytes,
};

fn on(pitch: u8, velocity: u8) -> KeyboardEvent {
    KeyboardEvent::NoteOn { pitch, velocity }
}

fn off(pitch: u8) -> KeyboardEvent {
    KeyboardEvent::NoteOff { pitch }
}

fn events(route: MidiRoute) -> Vec<KeyboardEvent> {
    match route {
        MidiRoute::Events(ev) => ev,
        other => panic!("expected events, got {other:?}"),
    }
}

fn route_bytes(router: &mut MidiInputRouter, bytes: &[u8]) -> MidiRoute {
    router.route(decode_raw_bytes(bytes).expect("decodable packet"))
}

#[test]
fn D_desk_decode_covers_channels_note_off_forms_bend_and_mode_messages() {
    assert_eq!(
        decode_raw_bytes(&[0x93, 60, 90]),
        Some(MidiMsg::NoteOn {
            channel: 3,
            pitch: 60,
            velocity: 90
        })
    );
    // Both note-off spellings: 0x8n and note-on with velocity 0.
    assert_eq!(
        decode_raw_bytes(&[0x85, 61, 40]),
        Some(MidiMsg::NoteOff {
            channel: 5,
            pitch: 61
        })
    );
    assert_eq!(
        decode_raw_bytes(&[0x95, 61, 0]),
        Some(MidiMsg::NoteOff {
            channel: 5,
            pitch: 61
        })
    );
    assert_eq!(
        decode_raw_bytes(&[0xE0, 0x00, 0x40]),
        Some(MidiMsg::PitchBend {
            channel: 0,
            value: 0
        })
    );
    assert_eq!(
        decode_raw_bytes(&[0xEF, 0x7F, 0x7F]),
        Some(MidiMsg::PitchBend {
            channel: 15,
            value: 8191
        })
    );
    assert_eq!(
        decode_raw_bytes(&[0xB2, 123, 0]),
        Some(MidiMsg::AllNotesOff { channel: 2 })
    );
    assert_eq!(
        decode_raw_bytes(&[0xB2, 120, 0]),
        Some(MidiMsg::AllNotesOff { channel: 2 })
    );
    // System messages, running status and truncated packets are not channel messages.
    assert_eq!(decode_raw_bytes(&[0xF8]), None);
    assert_eq!(decode_raw_bytes(&[60, 90]), None);
    assert_eq!(decode_raw_bytes(&[0x90, 60]), None);
    assert_eq!(decode_raw_bytes(&[]), None);
}

#[test]
fn D_desk_router_turns_notes_into_matched_keyboard_events() {
    let mut r = MidiInputRouter::default();
    assert_eq!(
        events(route_bytes(&mut r, &[0x90, 64, 100])),
        vec![on(64, 100)]
    );
    assert_eq!(r.sounding(), [64].into_iter().collect());
    assert_eq!(events(route_bytes(&mut r, &[0x80, 64, 0])), vec![off(64)]);
    assert!(r.sounding().is_empty());
    // A note-off for a note that is not sounding plays nothing.
    assert_eq!(events(route_bytes(&mut r, &[0x80, 70, 0])), vec![]);
}

#[test]
fn D_desk_router_retrigger_ends_the_sounding_note_first() {
    let mut r = MidiInputRouter::default();
    events(route_bytes(&mut r, &[0x90, 60, 80]));
    assert_eq!(
        events(route_bytes(&mut r, &[0x90, 60, 110])),
        vec![off(60), on(60, 110)]
    );
    // One release ends it: no voice is left behind.
    assert_eq!(events(route_bytes(&mut r, &[0x90, 60, 0])), vec![off(60)]);
    assert!(r.sounding().is_empty());
}

#[test]
fn D_desk_router_sustain_defers_note_offs_until_pedal_up() {
    let mut r = MidiInputRouter::default();
    assert_eq!(
        events(route_bytes(&mut r, &[0xB0, 64, 127])),
        vec![KeyboardEvent::SustainPedal { down: true }]
    );
    assert!(r.sustain_down());
    events(route_bytes(&mut r, &[0x90, 60, 90]));
    events(route_bytes(&mut r, &[0x90, 67, 90]));
    assert_eq!(events(route_bytes(&mut r, &[0x80, 60, 0])), vec![]);
    assert_eq!(events(route_bytes(&mut r, &[0x80, 67, 0])), vec![]);
    assert_eq!(r.sounding(), [60, 67].into_iter().collect());
    // A pedal value still in the "down" half changes nothing.
    assert_eq!(events(route_bytes(&mut r, &[0xB0, 64, 90])), vec![]);
    // Re-striking a pedal-held note ends the held one first.
    assert_eq!(
        events(route_bytes(&mut r, &[0x90, 60, 70])),
        vec![off(60), on(60, 70)]
    );
    assert_eq!(
        events(route_bytes(&mut r, &[0xB0, 64, 0])),
        vec![KeyboardEvent::SustainPedal { down: false }, off(67)]
    );
    // 60 is held by its key again, so it still sounds until released.
    assert_eq!(r.sounding(), [60].into_iter().collect());
    assert_eq!(events(route_bytes(&mut r, &[0x80, 60, 0])), vec![off(60)]);
}

#[test]
fn D_desk_router_all_notes_off_releases_held_and_sustained_notes() {
    let mut r = MidiInputRouter::default();
    events(route_bytes(&mut r, &[0xB0, 64, 127]));
    events(route_bytes(&mut r, &[0x90, 50, 90]));
    events(route_bytes(&mut r, &[0x80, 50, 0]));
    events(route_bytes(&mut r, &[0x90, 52, 90]));
    assert_eq!(
        events(route_bytes(&mut r, &[0xB0, 123, 0])),
        vec![
            off(50),
            off(52),
            KeyboardEvent::SustainPedal { down: false }
        ]
    );
    assert!(r.sounding().is_empty());
    assert!(!r.sustain_down());
}

#[test]
fn D_desk_router_reports_unsupported_and_filtered_messages() {
    let mut r = MidiInputRouter::new(MidiChannelFilter::Channel(1));
    assert_eq!(
        route_bytes(&mut r, &[0x90, 60, 90]),
        MidiRoute::OtherChannel
    );
    assert!(r.sounding().is_empty());
    assert_eq!(
        events(route_bytes(&mut r, &[0x91, 60, 90])),
        vec![on(60, 90)]
    );
    let bend = decode_raw_bytes(&[0xE1, 0, 0x50]).unwrap();
    assert_eq!(r.route(bend), MidiRoute::Unsupported(bend));
    let modwheel = decode_raw_bytes(&[0xB1, 1, 64]).unwrap();
    assert_eq!(r.route(modwheel), MidiRoute::Unsupported(modwheel));
}

#[test]
fn D_desk_source_selection_defaults_to_hardware_and_matches_names() {
    let ports = vec![
        MidiSourcePort {
            client: 14,
            port: 0,
            name: "Midi Through - Midi Through Port-0".into(),
            hardware: false,
        },
        MidiSourcePort {
            client: 24,
            port: 0,
            name: "USB Keys 49 - USB Keys 49 MIDI 1".into(),
            hardware: true,
        },
        MidiSourcePort {
            client: 128,
            port: 0,
            name: "Soft Arp - out".into(),
            hardware: false,
        },
    ];
    let opts = MidiInputOptions::from_source_spec("");
    assert_eq!(opts.connect, MidiConnect::AllHardware);
    assert_eq!(opts.channel, MidiChannelFilter::Omni);
    let picked: Vec<i32> = opts
        .connect
        .select(&ports)
        .iter()
        .map(|p| p.client)
        .collect();
    assert_eq!(picked, vec![24]);

    let opts = MidiInputOptions::from_source_spec(" soft arp ");
    let picked: Vec<i32> = opts
        .connect
        .select(&ports)
        .iter()
        .map(|p| p.client)
        .collect();
    assert_eq!(picked, vec![128]);
    assert!(
        MidiConnect::NameContains("nothing".into())
            .select(&ports)
            .is_empty()
    );
}
