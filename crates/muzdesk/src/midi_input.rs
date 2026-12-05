//! Hardware MIDI input for the desk keyboard path.
//!
//! Opened only when the session asks for it (`DeskLaunchOptions::midi_input`) and never in
//! silent or check-render runs. An ALSA sequencer port named "mz desk / Keyboard In" is
//! created, subscribed to the requested source ports, and read on its own thread; decoded
//! messages are queued for the UI thread, which routes them through
//! [`muz_kb::MidiInputRouter`] into the same [`muz_kb::KeyboardEvent`] path the QWERTY and
//! pointer keyboard use.

use muz_kb::midi::{MidiIn, MidiReader, MidiReaderError, MidiReaderEvent};
use muz_kb::{MidiInputOptions, MidiMsg};
use rune::Waker;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

pub const MIDI_CLIENT_NAME: &str = "mz desk";
pub const MIDI_PORT_NAME: &str = "Keyboard In";

/// Why hardware MIDI input could not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MidiInputError {
    /// The sequencer could not be opened or the input port created.
    Open { func: &'static str, errno: i32 },
    /// The sequencer opened, but no source port matched the request.
    NoSource {
        requested: String,
        available: Vec<String>,
    },
    /// Subscribing to a matched source failed.
    Connect {
        source: String,
        func: &'static str,
        errno: i32,
    },
    /// The reader thread could not be spawned.
    Thread(String),
}

impl std::fmt::Display for MidiInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open { func, errno } => {
                write!(f, "MIDI input unavailable: {func} failed (errno {errno})")
            }
            Self::NoSource {
                requested,
                available,
            } => {
                write!(f, "no MIDI source matches {requested}")?;
                if available.is_empty() {
                    write!(f, " (no sources found)")
                } else {
                    write!(f, " (found: {})", available.join(", "))
                }
            }
            Self::Connect {
                source,
                func,
                errno,
            } => write!(
                f,
                "could not connect MIDI source `{source}`: {func} failed (errno {errno})"
            ),
            Self::Thread(e) => write!(f, "could not start the MIDI reader: {e}"),
        }
    }
}

impl std::error::Error for MidiInputError {}

/// What the reader thread hands the UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MidiInputEvent {
    Message(MidiMsg),
    /// The sequencer failed and the reader stopped.
    Failed(MidiReaderError),
}

impl From<MidiReaderEvent> for MidiInputEvent {
    fn from(ev: MidiReaderEvent) -> Self {
        match ev {
            MidiReaderEvent::Message(m) => Self::Message(m),
            MidiReaderEvent::Failed(e) => Self::Failed(e),
        }
    }
}

struct LinkInner {
    rx: Mutex<mpsc::Receiver<MidiInputEvent>>,
    /// Dropped with the link, which stops and joins the reader thread.
    _reader: Option<MidiReader>,
    label: String,
    sources: Vec<String>,
}

/// A running hardware MIDI input. Cloning shares the same reader.
#[derive(Clone)]
pub struct MidiInputLink {
    inner: Arc<LinkInner>,
}

impl std::fmt::Debug for MidiInputLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MidiInputLink")
            .field("label", &self.inner.label)
            .field("sources", &self.inner.sources)
            .finish_non_exhaustive()
    }
}

impl MidiInputLink {
    /// Open the sequencer port, subscribe it to the sources `opts` selects and start the
    /// reader thread. Every failure is returned; nothing falls back to a different source.
    pub fn open(opts: &MidiInputOptions, waker: Option<Waker>) -> Result<Self, MidiInputError> {
        let input =
            MidiIn::open(MIDI_CLIENT_NAME, MIDI_PORT_NAME).map_err(|e| MidiInputError::Open {
                func: e.func(),
                errno: e.errno(),
            })?;
        let ports = input.sources();
        let chosen = opts.connect.select(&ports);
        if chosen.is_empty() {
            return Err(MidiInputError::NoSource {
                requested: match &opts.connect {
                    muz_kb::MidiConnect::AllHardware => "any hardware port".into(),
                    muz_kb::MidiConnect::NameContains(n) => format!("`{n}`"),
                },
                available: ports.iter().map(|p| p.name.clone()).collect(),
            });
        }
        let mut sources = Vec::new();
        for port in chosen {
            input
                .connect_from(port)
                .map_err(|e| MidiInputError::Connect {
                    source: port.name.clone(),
                    func: e.func(),
                    errno: e.errno(),
                })?;
            sources.push(port.name.clone());
        }
        let label = input.label();
        let (tx, rx) = mpsc::channel();
        let reader = input
            .spawn_reader(move |ev| {
                if tx.send(MidiInputEvent::from(ev)).is_ok()
                    && let Some(w) = &waker
                {
                    w();
                }
            })
            .map_err(|e| MidiInputError::Thread(e.to_string()))?;
        Ok(Self {
            inner: Arc::new(LinkInner {
                rx: Mutex::new(rx),
                _reader: Some(reader),
                label,
                sources,
            }),
        })
    }

    /// A link fed by `rx` instead of a sequencer, for routing tests that open no device.
    pub fn from_receiver(rx: mpsc::Receiver<MidiInputEvent>, sources: Vec<String>) -> Self {
        Self {
            inner: Arc::new(LinkInner {
                rx: Mutex::new(rx),
                _reader: None,
                label: format!("{MIDI_CLIENT_NAME} / {MIDI_PORT_NAME}"),
                sources,
            }),
        }
    }

    /// Everything the reader queued since the last call, in arrival order.
    pub fn drain(&self) -> Vec<MidiInputEvent> {
        match self.inner.rx.lock() {
            Ok(rx) => rx.try_iter().collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn label(&self) -> &str {
        &self.inner.label
    }

    /// Names of the source ports this input is subscribed to.
    pub fn sources(&self) -> &[String] {
        &self.inner.sources
    }
}
