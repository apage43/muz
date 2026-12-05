//! Optional Linux ALSA MIDI sequencer helper (`MidiOut` / `MidiIn`).
//!
//! Hardware/sequencer ports are NEVER opened automatically on construction or
//! during unit tests; callers explicitly invoke `MidiOut::open_named` or
//! `MidiIn::open` only in live interactive sessions.

use crate::keyboard::{KeyboardEvent, VelocityLayer};
use crate::midi_route::control_change;
pub use crate::midi_route::{MidiMsg, MidiSourcePort, decode_raw_bytes};
use alsa::Direction;
use alsa::poll::Descriptors;
use alsa::seq::{
    Addr, ClientIter, EvCtrl, EvNote, Event, EventType, PortCap, PortIter, PortSubscribe,
    PortSubscribeIter, PortType, QuerySubsType, Seq,
};
use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
            Some(control_change(channel, controller, value))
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

    /// Readable sequencer ports of other clients (keyboards, controllers, software
    /// sources), sorted by name. Listing opens nothing beyond this client's own sequencer.
    pub fn sources(&self) -> Vec<MidiSourcePort> {
        let mut out = Vec::new();
        for client in ClientIter::new(&self.seq) {
            let id = client.get_client();
            if id == self.dest.client || id == 0 {
                continue;
            }
            for port in PortIter::new(&self.seq, id) {
                let cap = port.get_capability();
                if !cap.contains(PortCap::READ | PortCap::SUBS_READ)
                    || cap.contains(PortCap::NO_EXPORT)
                {
                    continue;
                }
                out.push(MidiSourcePort {
                    client: id,
                    port: port.get_port(),
                    name: format!(
                        "{} - {}",
                        client.get_name().unwrap_or("MIDI"),
                        port.get_name().unwrap_or("Output")
                    ),
                    hardware: port.get_type().contains(PortType::HARDWARE),
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Subscribe this input port to `source`, so its events arrive here.
    pub fn connect_from(&self, source: &MidiSourcePort) -> alsa::Result<()> {
        let sub = PortSubscribe::empty()?;
        sub.set_sender(Addr {
            client: source.client,
            port: source.port,
        });
        sub.set_dest(self.dest);
        self.seq.subscribe_port(&sub)
    }

    /// Move this port onto a reader thread that waits on the sequencer and hands every
    /// decoded message to `on_event`. The thread stops when the returned [`MidiReader`] is
    /// dropped (within [`READER_WAKE_MS`]), or after reporting a sequencer failure.
    pub fn spawn_reader<F>(self, mut on_event: F) -> std::io::Result<MidiReader>
    where
        F: FnMut(MidiReaderEvent) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let label = self.label();
        let thread = std::thread::Builder::new()
            .name("mz-midi-in".into())
            .spawn(move || {
                let mut fds = match (&self.seq, Some(Direction::Capture)).get() {
                    Ok(fds) if !fds.is_empty() => fds,
                    Ok(_) => {
                        on_event(MidiReaderEvent::Failed(MidiReaderError {
                            func: "snd_seq_poll_descriptors",
                            errno: 0,
                        }));
                        return;
                    }
                    Err(e) => {
                        on_event(MidiReaderEvent::Failed(MidiReaderError::from_alsa(&e)));
                        return;
                    }
                };
                while !thread_stop.load(Ordering::Relaxed) {
                    match alsa::poll::poll(&mut fds, READER_WAKE_MS) {
                        Ok(0) => {}
                        Ok(_) => {
                            for msg in self.poll() {
                                on_event(MidiReaderEvent::Message(msg));
                            }
                        }
                        Err(e) if e.errno() == EINTR => {}
                        Err(e) => {
                            on_event(MidiReaderEvent::Failed(MidiReaderError::from_alsa(&e)));
                            return;
                        }
                    }
                }
            })?;
        Ok(MidiReader {
            stop,
            thread: Some(thread),
            label,
        })
    }
}

/// Linux `EINTR`: a wait interrupted by a signal is retried, not reported.
const EINTR: i32 = 4;

/// How long the reader thread waits on the sequencer before rechecking its stop flag.
pub const READER_WAKE_MS: i32 = 50;

/// A sequencer failure that ended a [`MidiReader`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidiReaderError {
    pub func: &'static str,
    pub errno: i32,
}

impl MidiReaderError {
    fn from_alsa(e: &alsa::Error) -> Self {
        Self {
            func: e.func(),
            errno: e.errno(),
        }
    }
}

/// What a [`MidiReader`] thread reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MidiReaderEvent {
    Message(MidiMsg),
    /// The sequencer failed; the reader has stopped.
    Failed(MidiReaderError),
}

/// A running [`MidiIn`] reader thread; dropping it stops and joins the thread.
pub struct MidiReader {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    label: String,
}

impl MidiReader {
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl std::fmt::Debug for MidiReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MidiReader")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl Drop for MidiReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
