//! Device-free MIDI 1.0 decoding and routing onto the desk keyboard path.
//!
//! Nothing here opens a sequencer or a device: [`decode_raw_bytes`] turns wire bytes into a
//! [`MidiMsg`], and [`MidiInputRouter`] turns a stream of messages from an external
//! controller into the same [`KeyboardEvent`]s the QWERTY and pointer keyboard produce. The
//! ALSA sequencer client that feeds it lives in [`crate::midi`] behind the `alsa-midi` feature.

use crate::keyboard::KeyboardEvent;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Decoded MIDI 1.0 channel message for external controller interchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MidiMsg {
    NoteOn {
        channel: u8,
        pitch: u8,
        velocity: u8,
    },
    NoteOff {
        channel: u8,
        pitch: u8,
    },
    Cc {
        channel: u8,
        controller: u8,
        value: u8,
    },
    PitchBend {
        channel: u8,
        value: i16,
    },
    AllNotesOff {
        channel: u8,
    },
}

impl MidiMsg {
    /// The message's channel (`0..=15`).
    pub const fn channel(self) -> u8 {
        match self {
            Self::NoteOn { channel, .. }
            | Self::NoteOff { channel, .. }
            | Self::Cc { channel, .. }
            | Self::PitchBend { channel, .. }
            | Self::AllNotesOff { channel } => channel,
        }
    }
}

impl From<KeyboardEvent> for MidiMsg {
    fn from(ev: KeyboardEvent) -> Self {
        match ev {
            KeyboardEvent::NoteOn { pitch, velocity } => Self::NoteOn {
                channel: 0,
                pitch,
                velocity,
            },
            KeyboardEvent::NoteOff { pitch } => Self::NoteOff { channel: 0, pitch },
            KeyboardEvent::SustainPedal { down } => Self::Cc {
                channel: 0,
                controller: SUSTAIN_CC,
                value: if down { 127 } else { 0 },
            },
        }
    }
}

/// Controller number of the sustain (damper) pedal.
pub const SUSTAIN_CC: u8 = 64;
/// Controller numbers of the "all sound off" and "all notes off" channel-mode messages.
pub const ALL_SOUND_OFF_CC: u8 = 120;
pub const ALL_NOTES_OFF_CC: u8 = 123;

/// Decode a raw MIDI 1.0 channel message packet (`2..=3` bytes) into a [`MidiMsg`].
///
/// System messages (`0xF0..`), running status and truncated packets give `None`.
pub fn decode_raw_bytes(bytes: &[u8]) -> Option<MidiMsg> {
    let status = *bytes.first()?;
    if !(0x80..0xF0).contains(&status) {
        return None;
    }
    let kind = status & 0xF0;
    let channel = status & 0x0F;
    let d1 = (*bytes.get(1)?) & 0x7F;
    let d2 = bytes.get(2).copied().unwrap_or(0) & 0x7F;
    match kind {
        0x80 => Some(MidiMsg::NoteOff { channel, pitch: d1 }),
        0x90 => {
            if bytes.len() < 3 {
                return None;
            }
            if d2 == 0 {
                Some(MidiMsg::NoteOff { channel, pitch: d1 })
            } else {
                Some(MidiMsg::NoteOn {
                    channel,
                    pitch: d1,
                    velocity: d2,
                })
            }
        }
        0xB0 => {
            if bytes.len() < 3 {
                return None;
            }
            Some(control_change(channel, d1, d2))
        }
        0xE0 => {
            if bytes.len() < 3 {
                return None;
            }
            let raw = ((d2 as i16) << 7) | (d1 as i16);
            Some(MidiMsg::PitchBend {
                channel,
                value: raw - 8192,
            })
        }
        _ => None,
    }
}

/// A control change, with the two channel-mode "off" controllers folded into
/// [`MidiMsg::AllNotesOff`].
pub(crate) fn control_change(channel: u8, controller: u8, value: u8) -> MidiMsg {
    if controller == ALL_SOUND_OFF_CC || controller == ALL_NOTES_OFF_CC {
        MidiMsg::AllNotesOff { channel }
    } else {
        MidiMsg::Cc {
            channel,
            controller,
            value,
        }
    }
}

/// A readable sequencer port another client offers (a keyboard, a controller, a software
/// source), as listed by `MidiIn::sources`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MidiSourcePort {
    pub client: i32,
    pub port: i32,
    pub name: String,
    /// The port belongs to a hardware device (USB or serial MIDI), not a software client.
    pub hardware: bool,
}

/// Which source ports the desk's MIDI input subscribes to when it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MidiConnect {
    /// Every hardware port (software clients such as a "through" port are left alone).
    #[default]
    AllHardware,
    /// Every port whose name contains this text, case-insensitively, hardware or not.
    NameContains(String),
}

impl MidiConnect {
    /// The ports of `ports` this choice subscribes to, in listing order.
    pub fn select<'a>(&self, ports: &'a [MidiSourcePort]) -> Vec<&'a MidiSourcePort> {
        match self {
            Self::AllHardware => ports.iter().filter(|p| p.hardware).collect(),
            Self::NameContains(needle) => {
                let needle = needle.to_lowercase();
                ports
                    .iter()
                    .filter(|p| p.name.to_lowercase().contains(&needle))
                    .collect()
            }
        }
    }
}

/// Hardware MIDI input requested for one desk session. Absent unless asked for; the desk
/// never opens it in silent or check-render runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiInputOptions {
    pub connect: MidiConnect,
    pub channel: MidiChannelFilter,
}

impl MidiInputOptions {
    /// Options from a command-line source spec: empty subscribes to every hardware port,
    /// anything else to the ports whose name contains it.
    pub fn from_source_spec(spec: &str) -> Self {
        let spec = spec.trim();
        Self {
            connect: if spec.is_empty() {
                MidiConnect::AllHardware
            } else {
                MidiConnect::NameContains(spec.to_owned())
            },
            channel: MidiChannelFilter::Omni,
        }
    }
}

/// Which channels of an external controller reach the keyboard path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MidiChannelFilter {
    /// Every channel.
    #[default]
    Omni,
    /// One channel, `0..=15`.
    Channel(u8),
}

impl MidiChannelFilter {
    pub const fn accepts(self, channel: u8) -> bool {
        match self {
            Self::Omni => true,
            Self::Channel(c) => c == channel,
        }
    }
}

/// What [`MidiInputRouter::route`] did with one message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MidiRoute {
    /// Keyboard events to play, in order. Empty when the message changed only router state
    /// (a note-off held by the sustain pedal, a note-off for a note that was not sounding).
    Events(Vec<KeyboardEvent>),
    /// The message is on a channel the filter does not accept.
    OtherChannel,
    /// The keyboard path has no use for the message (pitch bend, controllers other than
    /// sustain). Returned so the caller can report it instead of dropping it unseen.
    Unsupported(MidiMsg),
}

/// Turns an external controller's note, sustain and all-notes-off messages into the
/// [`KeyboardEvent`]s the desk plays, keeping every note-on matched by exactly one note-off.
///
/// The router owns sustain itself: with the pedal down a note-off is deferred, and the pedal
/// release sends the deferred note-offs. A repeated note-on for a sounding pitch first ends
/// the sounding note, so no voice is left without its release.
#[derive(Clone, Debug, Default)]
pub struct MidiInputRouter {
    pub filter: MidiChannelFilter,
    held: BTreeSet<u8>,
    sustained: BTreeSet<u8>,
    sustain_down: bool,
}

impl MidiInputRouter {
    pub fn new(filter: MidiChannelFilter) -> Self {
        Self {
            filter,
            ..Self::default()
        }
    }

    pub fn route(&mut self, msg: MidiMsg) -> MidiRoute {
        if !self.filter.accepts(msg.channel()) {
            return MidiRoute::OtherChannel;
        }
        let mut events = Vec::new();
        match msg {
            MidiMsg::NoteOn {
                pitch, velocity, ..
            } => {
                let pitch = pitch & 0x7F;
                if self.held.contains(&pitch) || self.sustained.remove(&pitch) {
                    events.push(KeyboardEvent::NoteOff { pitch });
                }
                self.held.insert(pitch);
                events.push(KeyboardEvent::NoteOn {
                    pitch,
                    velocity: velocity.clamp(1, 127),
                });
            }
            MidiMsg::NoteOff { pitch, .. } => {
                let pitch = pitch & 0x7F;
                if self.held.remove(&pitch) {
                    if self.sustain_down {
                        self.sustained.insert(pitch);
                    } else {
                        events.push(KeyboardEvent::NoteOff { pitch });
                    }
                }
            }
            MidiMsg::Cc {
                controller: SUSTAIN_CC,
                value,
                ..
            } => {
                let down = value >= 64;
                if down != self.sustain_down {
                    self.sustain_down = down;
                    events.push(KeyboardEvent::SustainPedal { down });
                    if !down {
                        for pitch in std::mem::take(&mut self.sustained) {
                            events.push(KeyboardEvent::NoteOff { pitch });
                        }
                    }
                }
            }
            MidiMsg::AllNotesOff { .. } => events = self.release_all(),
            MidiMsg::Cc { .. } | MidiMsg::PitchBend { .. } => {
                return MidiRoute::Unsupported(msg);
            }
        }
        MidiRoute::Events(events)
    }

    /// End every sounding note and lift the pedal (controller disconnect, panic, shutdown).
    pub fn release_all(&mut self) -> Vec<KeyboardEvent> {
        let mut events: Vec<KeyboardEvent> = std::mem::take(&mut self.held)
            .into_iter()
            .chain(std::mem::take(&mut self.sustained))
            .collect::<BTreeSet<u8>>()
            .into_iter()
            .map(|pitch| KeyboardEvent::NoteOff { pitch })
            .collect();
        if std::mem::take(&mut self.sustain_down) {
            events.push(KeyboardEvent::SustainPedal { down: false });
        }
        events
    }

    /// Pitches sounding from this controller (held keys and pedal-held notes).
    pub fn sounding(&self) -> BTreeSet<u8> {
        self.held.union(&self.sustained).copied().collect()
    }

    pub fn sustain_down(&self) -> bool {
        self.sustain_down
    }
}
