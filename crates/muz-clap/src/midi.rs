//! Decoding of the MIDI 1.0 and MIDI 2.0 (UMP) channel-voice messages a host
//! sends through the `CLAP_NOTE_DIALECT_MIDI` and `CLAP_NOTE_DIALECT_MIDI2`
//! dialects. Notes, controllers, pitch wheel and aftertouch are understood;
//! everything else (system messages, program changes, per-note controllers)
//! is `None`.

use crate::{Muz2EventKind, NoteAddress};

const NOTE_OFF: u8 = 0x8;
const NOTE_ON: u8 = 0x9;
const POLY_PRESSURE: u8 = 0xA;
const CONTROL_CHANGE: u8 = 0xB;
const CHANNEL_PRESSURE: u8 = 0xD;
const PITCH_WHEEL: u8 = 0xE;
/// MIDI 2.0 registered controller (RPN) message.
const REGISTERED_CONTROLLER: u8 = 0x2;

/// UMP message type of MIDI 1.0 channel-voice messages.
const UMP_MIDI1: u32 = 0x2;
/// UMP message type of MIDI 2.0 channel-voice messages.
const UMP_MIDI2: u32 = 0x4;

fn note(port: u16, channel: u8, key: u8) -> NoteAddress {
    NoteAddress {
        note_id: -1,
        port: i16::try_from(port).unwrap_or(-1),
        channel: i16::from(channel),
        key: i16::from(key),
    }
}

/// Every held note of a port and channel (channel aftertouch).
fn every_key(port: u16, channel: u8) -> NoteAddress {
    NoteAddress {
        key: -1,
        ..note(port, channel, 0)
    }
}

/// One MIDI 1.0 message. Velocity 0 on a note-on releases the note.
pub(crate) fn midi1(port: u16, data: [u8; 3]) -> Option<Muz2EventKind> {
    let [status, a, b] = data;
    let (a, b) = (a & 0x7F, b & 0x7F);
    let channel = status & 0x0F;
    let seven = |v: u8| f64::from(v) / 127.0;
    Some(match status >> 4 {
        NOTE_ON if b > 0 => Muz2EventKind::NoteOn {
            note: note(port, channel, a),
            velocity: seven(b),
        },
        NOTE_ON | NOTE_OFF => Muz2EventKind::NoteOff {
            note: note(port, channel, a),
            velocity: seven(b),
        },
        POLY_PRESSURE => Muz2EventKind::PolyPressure {
            note: note(port, channel, a),
            value: seven(b),
        },
        CONTROL_CHANGE => Muz2EventKind::ControlChange {
            cc: a,
            value: seven(b),
        },
        CHANNEL_PRESSURE => Muz2EventKind::PolyPressure {
            note: every_key(port, channel),
            value: seven(a),
        },
        PITCH_WHEEL => Muz2EventKind::PitchWheel {
            value: (f64::from(u16::from(b) << 7 | u16::from(a)) - 8192.0) / 8192.0,
        },
        _ => return None,
    })
}

/// The first message of a Universal MIDI Packet: a MIDI 1.0 channel-voice
/// message carried in UMP, or a MIDI 2.0 one with its full resolution. A MIDI
/// 2.0 RPN 0 (pitch-bend sensitivity) is passed on as the equivalent MIDI 1.0
/// controller sequence's effect.
pub(crate) fn midi2(port: u16, words: [u32; 4]) -> Option<Muz2EventKind> {
    let [head, data, ..] = words;
    let status = ((head >> 20) & 0xF) as u8;
    let channel = ((head >> 16) & 0xF) as u8;
    let index = ((head >> 8) & 0x7F) as u8;
    let low = (head & 0x7F) as u8;
    match head >> 28 {
        UMP_MIDI1 => midi1(port, [(head >> 16) as u8, index, low]),
        UMP_MIDI2 => {
            let full = |v: u32| f64::from(v) / f64::from(u32::MAX);
            let velocity = f64::from(data >> 16) / f64::from(u16::MAX);
            Some(match status {
                // In MIDI 2.0 a note-on with velocity 0 is a note-on.
                NOTE_ON => Muz2EventKind::NoteOn {
                    note: note(port, channel, index),
                    velocity,
                },
                NOTE_OFF => Muz2EventKind::NoteOff {
                    note: note(port, channel, index),
                    velocity,
                },
                POLY_PRESSURE => Muz2EventKind::PolyPressure {
                    note: note(port, channel, index),
                    value: full(data),
                },
                CONTROL_CHANGE => Muz2EventKind::ControlChange {
                    cc: index,
                    value: full(data),
                },
                CHANNEL_PRESSURE => Muz2EventKind::PolyPressure {
                    note: every_key(port, channel),
                    value: full(data),
                },
                PITCH_WHEEL => Muz2EventKind::PitchWheel {
                    value: (f64::from(data) - 2_147_483_648.0) / 2_147_483_648.0,
                },
                // Bank 0, index 0: semitones in the top 7 bits, cents below.
                REGISTERED_CONTROLLER if index == 0 && low == 0 => Muz2EventKind::BendRange {
                    semitones: ((data >> 25) & 0x7F) as u8,
                    cents: ((data >> 18) & 0x7F) as u8,
                },
                _ => return None,
            })
        }
        _ => None,
    }
}
