//! Optional Linux ALSA MIDI sequencer helper (`MidiOut` / `MidiIn`).
//!
//! Hardware/sequencer ports are NEVER opened automatically on construction or
//! during unit tests; callers explicitly invoke `MidiOut::open_named` or
//! `MidiIn::open` only in live interactive sessions.

use crate::keyboard::{KeyboardEvent, VelocityLayer};
use alsa::seq::{
    Addr, ClientIter, EvCtrl, EvNote, Event, EventType, PortCap, PortIter, PortSubscribe,
    PortSubscribeIter, PortType, QuerySubsType, Seq,
};
use std::ffi::CString;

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
                controller: 64,
                value: if down { 127 } else { 0 },
            },
        }
    }
}

/// Decode a raw MIDI 1.0 channel message packet (`2..=3` bytes) into a [`MidiMsg`].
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
            if d1 == 120 || d1 == 123 {
                Some(MidiMsg::AllNotesOff { channel })
            } else {
                Some(MidiMsg::Cc {
                    channel,
                    controller: d1,
                    value: d2,
                })
            }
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

/// Decode an ALSA sequencer [`Event`] into a [`MidiMsg`].
pub fn decode_alsa_event(ev: &Event<'_>) -> Option<MidiMsg> {
    match ev.get_type() {
        EventType::Noteon => {
            let note = ev.get_data::<EvNote>()?;
            let channel = note.channel & 0x0f;
            let pitch = note.note & 0x7f;
            let velocity = note.velocity & 0x7f;
            if velocity == 0 {
                Some(MidiMsg::NoteOff { channel, pitch })
            } else {
                Some(MidiMsg::NoteOn {
                    channel,
                    pitch,
                    velocity,
                })
            }
        }
        EventType::Noteoff => {
            let note = ev.get_data::<EvNote>()?;
            Some(MidiMsg::NoteOff {
                channel: note.channel & 0x0f,
                pitch: note.note & 0x7f,
            })
        }
        EventType::Controller => {
            let ctrl = ev.get_data::<EvCtrl>()?;
            let channel = ctrl.channel & 0x0f;
            let controller = (ctrl.param & 0x7f) as u8;
            let value = ctrl.value.clamp(0, 127) as u8;
            if controller == 120 || controller == 123 {
                Some(MidiMsg::AllNotesOff { channel })
            } else {
                Some(MidiMsg::Cc {
                    channel,
                    controller,
                    value,
                })
            }
        }
        EventType::Pitchbend => {
            let ctrl = ev.get_data::<EvCtrl>()?;
            Some(MidiMsg::PitchBend {
                channel: ctrl.channel & 0x0f,
                value: ctrl.value.clamp(-8192, 8191) as i16,
            })
        }
        _ => None,
    }
}

/// An external ALSA sequencer MIDI endpoint and subscription status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlsaRoute {
    pub addr: Addr,
    pub name: String,
    pub connected: bool,
}

fn c_string_clean(name: &str, fallback: &str) -> CString {
    let cleaned: String = name.chars().filter(|&c| c != '\0').collect();
    CString::new(if cleaned.is_empty() {
        fallback
    } else {
        &cleaned
    })
    .expect("cleaned string has no interior NUL")
}

/// Explicit opt-in virtual ALSA sequencer MIDI output port.
pub struct MidiOut {
    seq: Seq,
    source: Addr,
    client_name: String,
    port_name: String,
}

impl MidiOut {
    pub fn open() -> alsa::Result<Self> {
        Self::open_named("muz2 desk", "Keyboard Out")
    }

    pub fn open_named(client_name: &str, port_name: &str) -> alsa::Result<Self> {
        let seq = Seq::open(None, None, false)?;
        let c_client = c_string_clean(client_name, "muz2 desk");
        let c_port = c_string_clean(port_name, "Keyboard Out");
        seq.set_client_name(&c_client)?;
        let port = seq.create_simple_port(
            &c_port,
            PortCap::READ | PortCap::SUBS_READ,
            PortType::MIDI_GENERIC | PortType::APPLICATION,
        )?;
        let source = Addr {
            client: seq.client_id()?,
            port,
        };
        Ok(Self {
            seq,
            source,
            client_name: c_client.to_string_lossy().into_owned(),
            port_name: c_port.to_string_lossy().into_owned(),
        })
    }

    pub fn addr(&self) -> Addr {
        self.source
    }

    pub fn label(&self) -> String {
        format!("{} / {}", self.client_name, self.port_name)
    }

    pub fn send_event(&self, ev: KeyboardEvent) -> alsa::Result<()> {
        self.send(MidiMsg::from(ev))
    }

    pub fn send(&self, msg: MidiMsg) -> alsa::Result<()> {
        match msg {
            MidiMsg::NoteOn {
                channel,
                pitch,
                velocity,
            } => {
                let data = EvNote {
                    channel: channel & 0x0f,
                    note: pitch & 0x7f,
                    velocity: velocity & 0x7f,
                    ..Default::default()
                };
                let mut event = Event::new(
                    if velocity > 0 {
                        EventType::Noteon
                    } else {
                        EventType::Noteoff
                    },
                    &data,
                );
                self.send_alsa_event(&mut event)
            }
            MidiMsg::NoteOff { channel, pitch } => {
                let data = EvNote {
                    channel: channel & 0x0f,
                    note: pitch & 0x7f,
                    velocity: 0,
                    ..Default::default()
                };
                let mut event = Event::new(EventType::Noteoff, &data);
                self.send_alsa_event(&mut event)
            }
            MidiMsg::Cc {
                channel,
                controller,
                value,
            } => {
                let data = EvCtrl {
                    channel: channel & 0x0f,
                    param: (controller & 0x7f) as u32,
                    value: (value & 0x7f) as i32,
                };
                let mut event = Event::new(EventType::Controller, &data);
                self.send_alsa_event(&mut event)
            }
            MidiMsg::PitchBend { channel, value } => {
                let data = EvCtrl {
                    channel: channel & 0x0f,
                    param: 0,
                    value: value.clamp(-8192, 8191) as i32,
                };
                let mut event = Event::new(EventType::Pitchbend, &data);
                self.send_alsa_event(&mut event)
            }
            MidiMsg::AllNotesOff { channel } => {
                let data = EvCtrl {
                    channel: channel & 0x0f,
                    param: 123,
                    value: 0,
                };
                let mut event = Event::new(EventType::Controller, &data);
                self.send_alsa_event(&mut event)
            }
        }
    }

    pub fn note(&self, pitch: u8, on: bool) -> alsa::Result<()> {
        self.send(if on {
            MidiMsg::NoteOn {
                channel: 0,
                pitch,
                velocity: VelocityLayer::Mf.velocity(),
            }
        } else {
            MidiMsg::NoteOff { channel: 0, pitch }
        })
    }

    pub fn routes(&self) -> Vec<AlsaRoute> {
        let subs: Vec<_> = PortSubscribeIter::new(&self.seq, self.source, QuerySubsType::READ)
            .map(|s| s.get_dest())
            .collect();
        let mut routes = Vec::new();
        for client in ClientIter::new(&self.seq) {
            let id = client.get_client();
            if id == self.source.client || id == 0 {
                continue;
            }
            for port in PortIter::new(&self.seq, id) {
                let cap = port.get_capability();
                if !cap.contains(PortCap::WRITE | PortCap::SUBS_WRITE)
                    || cap.contains(PortCap::NO_EXPORT)
                {
                    continue;
                }
                let addr = Addr {
                    client: id,
                    port: port.get_port(),
                };
                let name = format!(
                    "{} - {}",
                    client.get_name().unwrap_or("MIDI"),
                    port.get_name().unwrap_or("Input")
                );
                routes.push(AlsaRoute {
                    addr,
                    name,
                    connected: subs.contains(&addr),
                });
            }
        }
        routes.sort_by(|a, b| a.name.cmp(&b.name));
        routes
    }

    pub fn subscribe(&self, dest: Addr) -> alsa::Result<()> {
        let sub = PortSubscribe::empty()?;
        sub.set_sender(self.source);
        sub.set_dest(dest);
        self.seq.subscribe_port(&sub)
    }

    fn send_alsa_event(&self, event: &mut Event<'_>) -> alsa::Result<()> {
        event.set_source(self.source.port);
        event.set_subs();
        event.set_direct();
        self.seq.event_output_direct(event).map(|_| ())
    }
}

/// Explicit opt-in non-blocking ALSA sequencer MIDI input port.
pub struct MidiIn {
    seq: Seq,
    dest: Addr,
    client_name: String,
    port_name: String,
}

impl MidiIn {
    pub fn open(client_name: &str, port_name: &str) -> alsa::Result<Self> {
        let seq = Seq::open(None, None, true)?;
        let c_client = c_string_clean(client_name, "muz2 desk");
        let c_port = c_string_clean(port_name, "Keyboard In");
        seq.set_client_name(&c_client)?;
        let port = seq.create_simple_port(
            &c_port,
            PortCap::WRITE | PortCap::SUBS_WRITE,
            PortType::MIDI_GENERIC | PortType::APPLICATION,
        )?;
        let dest = Addr {
            client: seq.client_id()?,
            port,
        };
        Ok(Self {
            seq,
            dest,
            client_name: c_client.to_string_lossy().into_owned(),
            port_name: c_port.to_string_lossy().into_owned(),
        })
    }

    pub fn addr(&self) -> Addr {
        self.dest
    }

    pub fn label(&self) -> String {
        format!("{} / {}", self.client_name, self.port_name)
    }

    pub fn poll(&self) -> Vec<MidiMsg> {
        let mut out = Vec::new();
        let mut input = self.seq.input();
        for _ in 0..4096 {
            match input.event_input_pending(true) {
                Ok(0) => break,
                Ok(_) => match input.event_input() {
                    Ok(ev) => {
                        if let Some(msg) = decode_alsa_event(&ev) {
                            out.push(msg);
                        }
                    }
                    Err(_) => break,
                },
                Err(_) => break,
            }
        }
        out
    }
}
