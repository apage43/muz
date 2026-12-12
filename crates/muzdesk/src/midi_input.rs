//! Hardware MIDI belongs to the live engine. Its ALSA reader routes gestures
//! directly into the engine command queue. Desk receives a monitor feed for
//! keyboard highlighting and rolling capture, independent of audio delivery.

use crate::engine::{EngineCmd, SharedTelemetry};
use crate::noodle::{HeldNote, paused_tick};
use crate::state::DeskState;
pub use muz_kb::midi::MidiReaderEvent as MidiInputEvent;
use muz_kb::midi::{MidiIn, MidiReader};
use muz_kb::{KeyboardEvent, MidiInputOptions, MidiInputRouter, MidiMsg, MidiRoute};
use muz_types::{NodeId, ScoreTick};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct MidiRouting {
    instrument: Option<NodeId>,
    bpm: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum MidiCommand {
    /// The latest configuration can be replayed after the worker restarts.
    Configure {
        options: MidiInputOptions,
        route: MidiRouting,
    },
    Panic,
    ClearClock,
}

impl MidiCommand {
    pub(crate) fn is_config(&self) -> bool {
        matches!(self, Self::Configure { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum MidiStatus {
    Connected {
        label: String,
        sources: Vec<String>,
    },
    Attack {
        pitch: u8,
        note: HeldNote,
        playing: bool,
    },
    Release {
        pitch: u8,
        tick: ScoreTick,
        playing: bool,
    },
    Unsupported(String),
    Reset {
        overflow: bool,
    },
    /// Temporary worker loss. The new worker will reopen the requested sources.
    Disconnected,
    /// A terminal source or reader error ends the request.
    Failed(String),
}

// Queued monitor updates have a hard limit. A slow client can miss capture
// history, but never delays the next note while waiting for IPC.
const MONITOR_CAPACITY: usize = 512;

#[derive(Debug, Default)]
struct Performance {
    route: MidiRouting,
    router: MidiInputRouter,
    sequence: u64,
    paused: Option<(Instant, ScoreTick)>,
    held: BTreeMap<u8, HeldNote>,
    pending: Vec<MidiStatus>,
}

impl Performance {
    fn receive(
        &mut self,
        event: MidiInputEvent,
        transport_tick: ScoreTick,
        playing: bool,
        now: Instant,
        mut send: impl FnMut(EngineCmd),
    ) {
        // Make room for even a simultaneous release of all 128 keys.
        if self.pending.len() > MONITOR_CAPACITY - 130 {
            self.pending.clear();
            self.pending.push(MidiStatus::Reset { overflow: true });
            self.pending
                .extend(self.held.iter().map(|(&pitch, &note)| MidiStatus::Attack {
                    pitch,
                    note,
                    playing,
                }));
        }
        let events = match event {
            MidiInputEvent::Message(msg) => match self.router.route(msg) {
                MidiRoute::Events(events) => events,
                MidiRoute::OtherChannel => return,
                MidiRoute::Unsupported(msg) => {
                    let kind = match msg {
                        MidiMsg::PitchBend { .. } => "pitch bend".to_owned(),
                        MidiMsg::Cc { controller, .. } => format!("controller {controller}"),
                        _ => "message".to_owned(),
                    };
                    self.pending.push(MidiStatus::Unsupported(kind));
                    return;
                }
            },
            MidiInputEvent::Failed(_) => self.router.release_all(),
        };
        for event in events {
            let tick = if playing {
                self.paused = None;
                transport_tick
            } else {
                let (anchor, base) = *self.paused.get_or_insert((now, transport_tick));
                paused_tick(base, now.saturating_duration_since(anchor), self.route.bpm)
            };
            match event {
                KeyboardEvent::NoteOn { pitch, velocity } => {
                    let Some(node) = self.route.instrument else {
                        continue;
                    };
                    self.sequence = self.sequence.wrapping_add(1);
                    let note = HeldNote::midi(node, pitch, velocity, tick, self.sequence);
                    self.held.insert(pitch, note);
                    send(note.attack(pitch));
                    self.pending.push(MidiStatus::Attack {
                        pitch,
                        note,
                        playing,
                    });
                }
                KeyboardEvent::NoteOff { pitch } => {
                    // Sustain, a changed selection and a disappearing source
                    // must all release the original node, slot and tone.
                    if let Some(note) = self.held.remove(&pitch) {
                        send(note.release());
                        self.pending.push(MidiStatus::Release {
                            pitch,
                            tick,
                            playing,
                        });
                    }
                }
                KeyboardEvent::SustainPedal { .. } => {}
            }
        }
        if let MidiInputEvent::Failed(e) = event {
            self.pending.push(MidiStatus::Failed(format!(
                "MIDI input stopped: {} failed (errno {})",
                e.func, e.errno
            )));
        }
    }

    fn panic(&mut self, mut send: impl FnMut(EngineCmd)) {
        self.router.release_all();
        for note in std::mem::take(&mut self.held).into_values() {
            send(note.release());
        }
        self.paused = None;
        self.pending
            .retain(|s| matches!(s, MidiStatus::Connected { .. } | MidiStatus::Failed(_)));
        self.pending.push(MidiStatus::Reset { overflow: false });
    }
}

/// Lives on the worker's control thread. Neither this thread nor ALSA
/// shares a lock with the audio callback.
pub(crate) struct MidiWorker {
    tx: mpsc::Sender<EngineCmd>,
    telemetry: Arc<SharedTelemetry>,
    input: Option<(MidiInputOptions, MidiReader)>,
    performance: Arc<Mutex<Performance>>,
}

impl MidiWorker {
    pub(crate) fn new(tx: mpsc::Sender<EngineCmd>, telemetry: Arc<SharedTelemetry>) -> Self {
        Self {
            tx,
            telemetry,
            input: None,
            performance: Arc::default(),
        }
    }

    pub(crate) fn command(&mut self, command: MidiCommand) {
        match command {
            MidiCommand::Configure { options, route } => {
                if self.input.as_ref().is_some_and(|(old, _)| old == &options) {
                    self.performance.lock().unwrap().route = route;
                    return;
                }
                self.stop();
                match self.open(&options, route) {
                    Ok(reader) => self.input = Some((options, reader)),
                    Err(error) => self
                        .performance
                        .lock()
                        .unwrap()
                        .pending
                        .push(MidiStatus::Failed(error.to_string())),
                }
            }
            MidiCommand::Panic => self.panic(),
            MidiCommand::ClearClock => self.performance.lock().unwrap().paused = None,
        }
    }

    pub(crate) fn drain(&self) -> Vec<MidiStatus> {
        std::mem::take(&mut self.performance.lock().unwrap().pending)
    }

    fn panic(&self) {
        self.performance.lock().unwrap().panic(|cmd| {
            let _ = self.tx.send(cmd);
        });
    }

    fn stop(&mut self) {
        // Drop joins the reader. Never hold its routing lock across join.
        if self.input.take().is_some() {
            self.panic();
        }
    }

    fn open(
        &self,
        opts: &MidiInputOptions,
        route: MidiRouting,
    ) -> Result<MidiReader, MidiInputError> {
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
        let tx = self.tx.clone();
        let telemetry = self.telemetry.clone();
        let performance = self.performance.clone();
        let mut state = self.performance.lock().unwrap();
        state.router = MidiInputRouter::new(opts.channel);
        state.route = route;
        let label = input.label();
        let reader = input
            .spawn_reader(move |event| {
                let now = Instant::now();
                let clock = telemetry.read();
                performance.lock().unwrap().receive(
                    event,
                    ScoreTick(clock.current_tick.max(0)),
                    clock.playing != 0,
                    now,
                    |cmd| {
                        let _ = tx.send(cmd);
                    },
                );
            })
            .map_err(|e| MidiInputError::Thread(e.to_string()))?;
        state.pending.push(MidiStatus::Connected { label, sources });
        Ok(reader)
    }
}

impl Drop for MidiWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Desk owns a subscription and the last sent selection, never a sequencer.
#[derive(Clone, Debug)]
pub struct MidiInputLink {
    route: MidiRouting,
    label: String,
    sources: Vec<String>,
    #[cfg(test)]
    fake: Option<Arc<Mutex<FakeInput>>>,
}

#[cfg(test)]
#[derive(Debug)]
struct FakeInput {
    rx: mpsc::Receiver<MidiInputEvent>,
    state: Performance,
}

impl MidiInputLink {
    fn pending(route: MidiRouting) -> Self {
        Self {
            route,
            label: format!("{MIDI_CLIENT_NAME} / {MIDI_PORT_NAME}"),
            sources: Vec::new(),
            #[cfg(test)]
            fake: None,
        }
    }

    #[cfg(test)]
    pub fn from_receiver(rx: mpsc::Receiver<MidiInputEvent>, sources: Vec<String>) -> Self {
        Self {
            sources,
            fake: Some(Arc::new(Mutex::new(FakeInput {
                rx,
                state: Performance::default(),
            }))),
            ..Self::pending(MidiRouting::default())
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn sources(&self) -> &[String] {
        &self.sources
    }
}

impl DeskState {
    fn midi_routing(&self) -> MidiRouting {
        MidiRouting {
            instrument: self.selected_instrument_node(),
            bpm: self.active_bpm(),
        }
    }

    pub fn ensure_midi_input(&mut self) {
        let Some(options) = self.services.midi_input_request.clone() else {
            return;
        };
        if self.services.midi_input.is_some() {
            return;
        }
        if self.silent {
            self.services.midi_input_request = None;
            self.set_error("Hardware MIDI input is off in a silent session");
            return;
        }
        if let Some(engine) = &self.services.engine {
            let route = self.midi_routing();
            engine.send_midi(MidiCommand::Configure { options, route });
            self.services.midi_input = Some(MidiInputLink::pending(route));
        }
    }

    /// The live process already played each note. Only mirror its keyboard
    /// state and original capture times, even when a whole phrase arrives at once.
    pub fn poll_midi_input(&mut self) -> bool {
        if self.services.midi_input.is_none() {
            return false;
        }
        let route = self.midi_routing();
        #[cfg(test)]
        if let Some(fake) = self
            .services
            .midi_input
            .as_ref()
            .and_then(|link| link.fake.clone())
        {
            let mut input = fake.lock().unwrap();
            input.state.route = route;
            while let Ok(event) = input.rx.try_recv() {
                input.state.receive(
                    event,
                    self.playhead_tick(),
                    self.transport.playing,
                    Instant::now(),
                    |_| {},
                );
                if matches!(event, MidiInputEvent::Failed(_)) {
                    break;
                }
            }
            return self.monitor_midi(std::mem::take(&mut input.state.pending));
        }
        let Some(engine) = &self.services.engine else {
            return false;
        };
        if let Some(link) = self.services.midi_input.as_mut()
            && link.route != route
            && let Some(options) = self.services.midi_input_request.clone()
        {
            engine.send_midi(MidiCommand::Configure { options, route });
            link.route = route;
        }
        let updates = engine.drain_midi();
        self.monitor_midi(updates)
    }

    fn monitor_midi(&mut self, updates: Vec<MidiStatus>) -> bool {
        if updates.is_empty() {
            return false;
        }
        for update in updates {
            match update {
                MidiStatus::Connected { label, sources } => {
                    self.set_status(format!("MIDI input from {}", sources.join(", ")));
                    if let Some(link) = &mut self.services.midi_input {
                        link.label = label;
                        link.sources = sources;
                    }
                }
                MidiStatus::Attack {
                    pitch,
                    note,
                    playing,
                } => {
                    self.keyboard.set_external_note(pitch, true);
                    self.noodle.midi_attack(pitch, note, playing);
                }
                MidiStatus::Release {
                    pitch,
                    tick,
                    playing,
                } => {
                    self.keyboard.set_external_note(pitch, false);
                    self.noodle.midi_release(pitch, tick, playing);
                }
                MidiStatus::Unsupported(kind) => {
                    self.services.midi_ignored += 1;
                    if self.services.midi_ignored == 1 {
                        self.set_status(format!("MIDI {kind} is not played by the desk keyboard"));
                    }
                }
                MidiStatus::Failed(error) => {
                    self.reset_midi_monitor();
                    self.services.midi_input = None;
                    self.services.midi_input_request = None;
                    self.set_error(error);
                    break;
                }
                MidiStatus::Disconnected | MidiStatus::Reset { overflow: false } => {
                    self.reset_midi_monitor();
                }
                MidiStatus::Reset { overflow: true } => {
                    self.reset_midi_monitor();
                    self.set_error("MIDI capture fell behind. Some notes are missing.");
                }
            }
        }
        true
    }

    pub(crate) fn reset_midi_monitor(&mut self) {
        self.keyboard.external_held.clear();
        self.noodle.reset_midi();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noodle::NoodleBuffer;
    use muz_kb::{MidiChannelFilter, decode_raw_bytes};
    use muz_types::{CANONICAL_PPQ, GestureKind};
    use std::time::Duration;

    fn session() -> Performance {
        Performance {
            route: MidiRouting {
                instrument: Some(NodeId(10)),
                bpm: 120.0,
            },
            router: MidiInputRouter::new(MidiChannelFilter::Channel(1)),
            ..Performance::default()
        }
    }

    fn input(bytes: &[u8]) -> MidiInputEvent {
        MidiInputEvent::Message(decode_raw_bytes(bytes).unwrap())
    }

    #[test]
    fn midi_plays_without_ui_poll_and_releases_original_tone_after_selection_change() {
        let mut perf = session();
        let mut played = vec![];
        let now = Instant::now();
        let mut dispatch = |p: &mut Performance, bytes: &[u8], tick| {
            p.receive(input(bytes), ScoreTick(tick), true, now, |cmd| {
                played.push(cmd)
            });
        };
        dispatch(&mut perf, &[0x90, 60, 90], 1);
        dispatch(&mut perf, &[0x91, 60, 100], 20);
        dispatch(&mut perf, &[0xb1, 64, 127], 21);
        perf.route.instrument = Some(NodeId(11));
        dispatch(&mut perf, &[0x81, 60, 0], 22);
        dispatch(&mut perf, &[0xb1, 64, 0], 500);
        let [
            EngineCmd::LiveGesture {
                node_id: NodeId(10),
                kind:
                    GestureKind::NoteOn {
                        voice_slot: start_slot,
                        tone_id: start,
                        ..
                    },
            },
            EngineCmd::LiveGesture {
                node_id: NodeId(10),
                kind:
                    GestureKind::NoteOff {
                        voice_slot: end_slot,
                        tone_id: end,
                        ..
                    },
            },
        ] = played.as_slice()
        else {
            panic!("expected one attack and release")
        };
        assert_eq!((start_slot, start), (end_slot, end));
        assert!(matches!(
            perf.pending.as_slice(),
            [
                MidiStatus::Attack {
                    pitch: 60,
                    playing: true,
                    ..
                },
                MidiStatus::Release {
                    pitch: 60,
                    tick: ScoreTick(500),
                    playing: true
                },
            ]
        ));
    }

    #[test]
    fn paused_capture_keeps_worker_timing_and_does_not_release_qwerty() {
        let mut perf = session();
        let now = Instant::now();
        let mut commands = 0;
        for (status, ms) in [(0x91, 0), (0x81, 500)] {
            perf.receive(
                input(&[status, 64, 110]),
                ScoreTick(123),
                false,
                now + Duration::from_millis(ms),
                |_| commands += 1,
            );
        }
        assert_eq!(commands, 2);
        let mut noodle = NoodleBuffer::default();
        noodle.note_on(None, NodeId(10), 64, 90, ScoreTick(0));
        // Deliver both monitor messages at once, after the worker played both.
        for status in perf.pending {
            match status {
                MidiStatus::Attack {
                    pitch,
                    note,
                    playing,
                } => noodle.midi_attack(pitch, note, playing),
                MidiStatus::Release {
                    pitch,
                    tick,
                    playing,
                } => noodle.midi_release(pitch, tick, playing),
                _ => panic!("unexpected monitor event"),
            }
        }
        assert_eq!(noodle.captured.len(), 1);
        assert_eq!(noodle.captured[0].start_tick, ScoreTick(123));
        assert_eq!(noodle.captured[0].dur_ticks, ScoreTick(CANONICAL_PPQ));
        assert_eq!(noodle.held_preview_notes(ScoreTick(456)).len(), 1);
        noodle.note_off(None, NodeId(10), 64, ScoreTick(789));
        assert_eq!(noodle.captured.len(), 2);
    }

    #[test]
    fn monitor_backpressure_resyncs_held_notes_and_panic_ends_them() {
        let mut perf = session();
        let now = Instant::now();
        let mut commands = 0;
        perf.receive(input(&[0x91, 62, 90]), ScoreTick(0), true, now, |_| {
            commands += 1
        });
        for _ in 0..MONITOR_CAPACITY {
            perf.receive(input(&[0xe1, 0, 0]), ScoreTick(1), true, now, |_| {
                commands += 1
            });
        }
        assert!(perf.pending.len() <= MONITOR_CAPACITY);
        assert!(matches!(
            perf.pending.as_slice(),
            [
                MidiStatus::Reset { overflow: true },
                MidiStatus::Attack { pitch: 62, .. },
                ..
            ]
        ));
        assert_eq!(commands, 1);
        perf.panic(|_| commands += 1);
        assert_eq!(commands, 2);
        assert!(perf.router.sounding().is_empty());
        assert!(perf.held.is_empty());
        assert_eq!(perf.pending, [MidiStatus::Reset { overflow: false }]);
    }
}
