//! Core virtual keyboard state machine, piano & isomorphic layouts, velocity
//! layers, sustain pedal, chord-degree latch, `FormSpine` scale/chord guides,
//! and visual key-cap layout model.

use muz_types::{ChordSpec, FormSpine, KeyMode, KeySignature, PitchClass, ScoreTick};
use rune::{Color, Key, KeyEvent, PhysicalInput, PhysicalKeyCode as Code, Tx};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Default base octave (`C4` = MIDI `60`).
pub const DEFAULT_BASE_OCTAVE: i8 = 4;

/// Default QWERTY bindings for the 18 chromatic keys in Piano layout (`A`..`'`).
pub const PIANO_BINDINGS: [char; 18] = [
    'a', 'w', 's', 'e', 'd', 'f', 't', 'g', 'y', 'h', 'u', 'j', 'k', 'o', 'l', 'p', ';', '\'',
];

/// Physical key codes corresponding 1:1 with [`PIANO_BINDINGS`].
pub const PIANO_KEYS: [Code; 18] = [
    Code::KeyA,
    Code::KeyW,
    Code::KeyS,
    Code::KeyE,
    Code::KeyD,
    Code::KeyF,
    Code::KeyT,
    Code::KeyG,
    Code::KeyY,
    Code::KeyH,
    Code::KeyU,
    Code::KeyJ,
    Code::KeyK,
    Code::KeyO,
    Code::KeyL,
    Code::KeyP,
    Code::Semicolon,
    Code::Quote,
];

/// 3-row 4ths isomorphic QWERTY layout (`2..9`, `Q..I`, `A..K`) — 24 pads with
/// `+1` semitone horizontally and `+5` semitones (perfect 4th) per row up.
pub const ISO_KEYS: [(Code, &'static str, u8, u8, u8); 24] = [
    // Bottom row (row 2 visually, base offsets 0..7)
    (Code::KeyA, "A", 2, 0, 0),
    (Code::KeyS, "S", 2, 1, 1),
    (Code::KeyD, "D", 2, 2, 2),
    (Code::KeyF, "F", 2, 3, 3),
    (Code::KeyG, "G", 2, 4, 4),
    (Code::KeyH, "H", 2, 5, 5),
    (Code::KeyJ, "J", 2, 6, 6),
    (Code::KeyK, "K", 2, 7, 7),
    // Middle row (row 1 visually, +5 semitones)
    (Code::KeyQ, "Q", 1, 0, 5),
    (Code::KeyW, "W", 1, 1, 6),
    (Code::KeyE, "E", 1, 2, 7),
    (Code::KeyR, "R", 1, 3, 8),
    (Code::KeyT, "T", 1, 4, 9),
    (Code::KeyY, "Y", 1, 5, 10),
    (Code::KeyU, "U", 1, 6, 11),
    (Code::KeyI, "I", 1, 7, 12),
    // Top row (row 0 visually, +10 semitones)
    (Code::Digit2, "2", 0, 0, 10),
    (Code::Digit3, "3", 0, 1, 11),
    (Code::Digit4, "4", 0, 2, 12),
    (Code::Digit5, "5", 0, 3, 13),
    (Code::Digit6, "6", 0, 4, 14),
    (Code::Digit7, "7", 0, 5, 15),
    (Code::Digit8, "8", 0, 6, 16),
    (Code::Digit9, "9", 0, 7, 17),
];

/// Pitch-class names starting at C (`0..12`).
pub const NOTE_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// Maximum number of tracked local input sources (24 pads + 1 pointer source).
pub const MAX_SOURCES: usize = 25;
/// Input source index reserved for pointer/mouse drag interaction.
pub const MOUSE_SOURCE: usize = 24;

/// Format a MIDI pitch (`0..=127`) as a note name such as `"C4"` or `"F#3"`.
pub fn note_name(pitch: u8) -> String {
    format!(
        "{}{}",
        NOTE_NAMES[(pitch % 12) as usize],
        pitch as i16 / 12 - 1
    )
}

/// Base octave wrapper clamped safely to `-1..=8` (MIDI `0..=108`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BaseOctave(pub i8);

impl Default for BaseOctave {
    fn default() -> Self {
        Self(DEFAULT_BASE_OCTAVE)
    }
}

impl BaseOctave {
    pub fn new(octave: i8) -> Self {
        Self(octave.clamp(-1, 8))
    }

    pub fn midi_root(self) -> u8 {
        ((self.0 as i16 + 1) * 12).clamp(0, 108) as u8
    }

    pub fn shift(&mut self, delta: i8) {
        self.0 = (self.0 as i16 + delta as i16).clamp(-1, 8) as i8;
    }

    pub fn label(self) -> String {
        note_name(self.midi_root())
    }
}

/// Keyboard input & visual geometry layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KeyboardLayout {
    #[default]
    Piano,
    Isomorphic,
}

impl KeyboardLayout {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Piano => "Piano",
            Self::Isomorphic => "Iso 4ths",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Piano => Self::Isomorphic,
            Self::Isomorphic => Self::Piano,
        }
    }
}

/// Dynamic velocity layer presets plus custom 1..=127 velocity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VelocityLayer {
    Pp,
    Mp,
    #[default]
    Mf,
    Ff,
    Custom(u8),
}

impl VelocityLayer {
    pub const fn velocity(self) -> u8 {
        match self {
            Self::Pp => 36,
            Self::Mp => 64,
            Self::Mf => 96,
            Self::Ff => 120,
            Self::Custom(v) => {
                if v == 0 {
                    1
                } else if v > 127 {
                    127
                } else {
                    v
                }
            }
        }
    }

    pub fn normalized(self) -> f32 {
        self.velocity() as f32 / 127.0
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Pp => "PP",
            Self::Mp => "MP",
            Self::Mf => "MF",
            Self::Ff => "FF",
            Self::Custom(_) => "VEL",
        }
    }

    pub const fn step_up(self) -> Self {
        match self {
            Self::Pp => Self::Mp,
            Self::Mp => Self::Mf,
            Self::Mf => Self::Ff,
            Self::Ff => Self::Ff,
            Self::Custom(v) => Self::Custom(if v + 12 > 127 { 127 } else { v + 12 }),
        }
    }

    pub const fn step_down(self) -> Self {
        match self {
            Self::Pp => Self::Pp,
            Self::Mp => Self::Pp,
            Self::Mf => Self::Mp,
            Self::Ff => Self::Mf,
            Self::Custom(v) => Self::Custom(if v <= 13 { 1 } else { v - 12 }),
        }
    }
}

/// Note or controller event emitted by [`KeyboardState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyboardEvent {
    NoteOn { pitch: u8, velocity: u8 },
    NoteOff { pitch: u8 },
    SustainPedal { down: bool },
}

/// Result of handling a keyboard or physical input event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputOutcome {
    pub handled: bool,
    pub events: Vec<KeyboardEvent>,
}

/// Scale & live chord-tone highlight guide backed directly by `muz_types`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleGuide {
    pub key: Option<KeySignature>,
    pub active_chord_symbol: Option<String>,
    pub chord_root_pc: Option<u8>,
    pub chord_mask: Option<u16>,
    pub chord_intervals: Vec<u8>,
}

impl ScaleGuide {
    pub fn off() -> Self {
        Self::default()
    }

    pub fn from_key(key: KeySignature) -> Self {
        Self {
            key: Some(key),
            ..Self::default()
        }
    }

    pub fn sync_from_spine(&mut self, spine: &FormSpine, part_id: &str, tick: ScoreTick) {
        self.key = spine.key;
        if let Some(chord) = spine.chord_at(part_id, tick) {
            self.set_chord(chord);
        } else {
            self.clear_chord();
        }
    }

    pub fn set_chord(&mut self, chord: &ChordSpec) {
        let mut mask = 0u16;
        for pc in chord.pitch_classes() {
            mask |= 1u16 << (pc % 12);
        }
        self.active_chord_symbol = Some(chord.symbol.clone());
        self.chord_root_pc = Some(chord.root.semitone());
        self.chord_mask = (mask != 0).then_some(mask & 0x0FFF);
        self.chord_intervals = chord.intervals_semitones.clone();
    }

    pub fn clear_chord(&mut self) {
        self.active_chord_symbol = None;
        self.chord_root_pc = None;
        self.chord_mask = None;
        self.chord_intervals.clear();
    }

    pub fn scale_mask(&self) -> u16 {
        let Some(key) = self.key else {
            return 0;
        };
        let root = key.root.semitone();
        let mut mask = 0u16;
        for &iv in key.mode.intervals_semitones() {
            mask |= 1u16 << ((root + iv) % 12);
        }
        mask & 0x0FFF
    }

    pub fn in_scale(&self, pitch: u8) -> bool {
        (self.scale_mask() & (1u16 << (pitch % 12))) != 0
    }

    pub fn in_chord(&self, pitch: u8) -> bool {
        self.chord_mask
            .is_some_and(|m| (m & (1u16 << (pitch % 12))) != 0)
    }

    pub fn is_chord_root(&self, pitch: u8) -> bool {
        self.chord_root_pc == Some(pitch % 12)
    }

    pub fn key_label(&self) -> String {
        match self.key {
            Some(k) => format!("{} {}", pitch_class_name(k.root), key_mode_name(k.mode)),
            None => "Chromatic".into(),
        }
    }
}

pub const fn pitch_class_name(pc: PitchClass) -> &'static str {
    match pc {
        PitchClass::C => "C",
        PitchClass::Cs => "C#",
        PitchClass::D => "D",
        PitchClass::Eb => "Eb",
        PitchClass::E => "E",
        PitchClass::F => "F",
        PitchClass::Fs => "F#",
        PitchClass::G => "G",
        PitchClass::Ab => "Ab",
        PitchClass::A => "A",
        PitchClass::Bb => "Bb",
        PitchClass::B => "B",
    }
}

pub const fn key_mode_name(mode: KeyMode) -> &'static str {
    match mode {
        KeyMode::Major => "Major",
        KeyMode::Minor => "minor",
        KeyMode::Dorian => "Dorian",
        KeyMode::Phrygian => "Phrygian",
        KeyMode::Lydian => "Lydian",
        KeyMode::Mixolydian => "Mixolydian",
        KeyMode::Locrian => "Locrian",
    }
}

/// Chord-degree latch controller: voices full chords from active harmony on a
/// single trigger or holds latched tones across transitions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChordLatch {
    pub enabled: bool,
    pub latched_pitches: BTreeSet<u8>,
    pub active_inversion: usize,
}

/// Visual geometry and state of one key cap for `muzdesk` and Rune rendering.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyCapRect {
    pub index: usize,
    pub keycap: &'static str,
    pub note_name: String,
    pub pitch: Option<u8>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub is_black: bool,
    pub is_active: bool,
    pub is_sustained: bool,
    pub is_latched: bool,
    pub in_scale: bool,
    pub in_chord: bool,
    pub is_chord_root: bool,
    pub disabled: bool,
}

/// Full visual layout snapshot for the active [`KeyboardLayout`].
#[derive(Clone, Debug, PartialEq)]
pub struct KeyCapLayout {
    pub layout: KeyboardLayout,
    pub width: f32,
    pub height: f32,
    pub caps: Vec<KeyCapRect>,
}

impl KeyCapLayout {
    /// Hit-test local `(x, y)` coordinates, checking black keys before white keys.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<usize> {
        if !(0.0..self.width).contains(&x) || !(0.0..self.height).contains(&y) {
            return None;
        }
        // Check foreground (black) keys first in Piano layout.
        if let Some(cap) = self
            .caps
            .iter()
            .rev()
            .find(|c| c.is_black && x >= c.x && x < c.x + c.w && y >= c.y && y < c.y + c.h)
        {
            return Some(cap.index);
        }
        self.caps
            .iter()
            .find(|c| !c.is_black && x >= c.x && x < c.x + c.w && y >= c.y && y < c.y + c.h)
            .map(|c| c.index)
    }
}

/// Dark/light visual palette for `muz-kb` Rune components.
#[derive(Clone, Copy, Debug)]
pub struct KeyboardTheme {
    pub bg: Color,
    pub surface: Color,
    pub surface_hover: Color,
    pub line: Color,
    pub ink: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_lip: Color,
    pub accent_ink: Color,
    pub sustain_badge: Color,
    pub latch_badge: Color,
    pub bed: Color,
    pub white_face: Color,
    pub white_lip: Color,
    pub white_ink: Color,
    pub white_sub: Color,
    pub black_face: Color,
    pub black_lip: Color,
    pub black_ink: Color,
    pub black_sub: Color,
    pub white_scale_face: Color,
    pub white_scale_lip: Color,
    pub white_scale_dot: Color,
    pub black_scale_face: Color,
    pub black_scale_lip: Color,
    pub black_scale_dot: Color,
    pub white_chord_face: Color,
    pub white_chord_lip: Color,
    pub white_chord_dot: Color,
    pub black_chord_face: Color,
    pub black_chord_lip: Color,
    pub black_chord_dot: Color,
    pub disabled_face: Color,
    pub disabled_lip: Color,
}

fn hex(s: &str) -> Color {
    rune::color::hex(s).expect("valid hex color")
}

impl Default for KeyboardTheme {
    fn default() -> Self {
        Self::dark()
    }
}

impl KeyboardTheme {
    pub fn dark() -> Self {
        Self {
            bg: hex("#171920"),
            surface: hex("#232630"),
            surface_hover: hex("#2e3240"),
            line: hex("#353947"),
            ink: hex("#eceef4"),
            muted: hex("#949aa8"),
            accent: hex("#66a6ff"),
            accent_lip: hex("#3b6db8"),
            accent_ink: hex("#0e131c"),
            sustain_badge: hex("#57c98d"),
            latch_badge: hex("#e8ad52"),
            bed: hex("#101218"),
            white_face: hex("#d7dae2"),
            white_lip: hex("#9ba0ad"),
            white_ink: hex("#1a1e26"),
            white_sub: hex("#4f5564"),
            black_face: hex("#21242d"),
            black_lip: hex("#0d0f14"),
            black_ink: hex("#e4e7f0"),
            black_sub: hex("#9ba2b2"),
            white_scale_face: hex("#c3e0d2"),
            white_scale_lip: hex("#81ae98"),
            white_scale_dot: hex("#2b8a5b"),
            black_scale_face: hex("#253c33"),
            black_scale_lip: hex("#12211b"),
            black_scale_dot: hex("#61d49c"),
            white_chord_face: hex("#ebd9b4"),
            white_chord_lip: hex("#bfa268"),
            white_chord_dot: hex("#c97b1e"),
            black_chord_face: hex("#423521"),
            black_chord_lip: hex("#211a0f"),
            black_chord_dot: hex("#f0b557"),
            disabled_face: hex("#444752"),
            disabled_lip: hex("#2e313a"),
        }
    }
}

/// Core performance keyboard state machine (independent of hardware audio/MIDI).
#[derive(Clone, Debug)]
pub struct KeyboardState {
    pub base_octave: BaseOctave,
    pub layout: KeyboardLayout,
    pub velocity_layer: VelocityLayer,
    pub sustain_down: bool,
    pub chord_latch: ChordLatch,
    pub guide: ScaleGuide,
    /// Active pitch owned by each input source (`0..24` keys, `24` pointer).
    pub held: [Option<u8>; MAX_SOURCES],
    /// Pitches held sounding solely by the sustain pedal after key release.
    pub sustained_pitches: BTreeSet<u8>,
    /// External pitches (e.g. hardware MIDI or playback mirror) shown visually.
    pub external_held: BTreeSet<u8>,
    /// Most recently triggered pitch.
    pub last_pitch: Option<u8>,
}

impl Default for KeyboardState {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardState {
    pub fn new() -> Self {
        Self {
            base_octave: BaseOctave::default(),
            layout: KeyboardLayout::Piano,
            velocity_layer: VelocityLayer::Mf,
            sustain_down: false,
            chord_latch: ChordLatch::default(),
            guide: ScaleGuide::off(),
            held: [None; MAX_SOURCES],
            sustained_pitches: BTreeSet::new(),
            external_held: BTreeSet::new(),
            last_pitch: None,
        }
    }

    pub fn base_midi(&self) -> u8 {
        self.base_octave.midi_root()
    }

    pub fn velocity(&self) -> u8 {
        self.velocity_layer.velocity()
    }

    pub fn shift_octave(&mut self, delta: i8) {
        self.base_octave.shift(delta);
    }

    pub fn set_layout(&mut self, layout: KeyboardLayout) -> Vec<KeyboardEvent> {
        if self.layout == layout {
            return Vec::new();
        }
        let events = self.release_all();
        self.layout = layout;
        events
    }

    pub fn sync_from_spine(&mut self, spine: &FormSpine, part_id: &str, tick: ScoreTick) {
        self.guide.sync_from_spine(spine, part_id, tick);
    }

    /// Semitone offset from `base_midi()` for key index `idx` in the active layout.
    pub fn key_semitone_offset(&self, idx: usize) -> Option<u8> {
        match self.layout {
            KeyboardLayout::Piano => (idx < PIANO_KEYS.len()).then_some(idx as u8),
            KeyboardLayout::Isomorphic => ISO_KEYS.get(idx).map(|entry| entry.4),
        }
    }

    /// Press input source `source` at key index `key_idx`.
    pub fn press(&mut self, source: usize, key_idx: usize) -> Vec<KeyboardEvent> {
        if source >= self.held.len() || self.held[source].is_some() {
            return Vec::new();
        }
        let Some(offset) = self.key_semitone_offset(key_idx) else {
            return Vec::new();
        };
        let Some(pitch) = self.base_midi().checked_add(offset).filter(|&p| p <= 127) else {
            return Vec::new();
        };

        if self.chord_latch.enabled {
            return self.latch_chord_around(pitch);
        }

        let mut events = Vec::new();
        let already_held = self.held.contains(&Some(pitch));
        self.held[source] = Some(pitch);
        self.last_pitch = Some(pitch);
        if self.sustained_pitches.remove(&pitch) && !already_held {
            events.push(KeyboardEvent::NoteOff { pitch });
        }
        if !already_held {
            events.push(KeyboardEvent::NoteOn {
                pitch,
                velocity: self.velocity(),
            });
        }
        events
    }

    /// Release input source `source`. Respects sustain pedal and octave-shift ownership.
    pub fn release(&mut self, source: usize) -> Vec<KeyboardEvent> {
        if source >= self.held.len() {
            return Vec::new();
        }
        let Some(pitch) = self.held[source].take() else {
            return Vec::new();
        };
        if self.held.contains(&Some(pitch)) || self.chord_latch.latched_pitches.contains(&pitch) {
            return Vec::new();
        }
        if self.sustain_down {
            self.sustained_pitches.insert(pitch);
            return Vec::new();
        }
        vec![KeyboardEvent::NoteOff { pitch }]
    }

    /// Engage or release the sustain pedal, flushing sustained notes on release.
    pub fn set_sustain(&mut self, down: bool) -> Vec<KeyboardEvent> {
        if self.sustain_down == down {
            return Vec::new();
        }
        self.sustain_down = down;
        let mut events = vec![KeyboardEvent::SustainPedal { down }];
        if !down {
            let drained: Vec<u8> = std::mem::take(&mut self.sustained_pitches)
                .into_iter()
                .collect();
            for pitch in drained {
                if !self.held.contains(&Some(pitch))
                    && !self.chord_latch.latched_pitches.contains(&pitch)
                {
                    events.push(KeyboardEvent::NoteOff { pitch });
                }
            }
        }
        events
    }

    /// Toggle chord-degree latch mode. Disabling releases any currently latched chord.
    pub fn set_chord_latch(&mut self, enabled: bool) -> Vec<KeyboardEvent> {
        if self.chord_latch.enabled == enabled {
            return Vec::new();
        }
        self.chord_latch.enabled = enabled;
        if !enabled {
            self.release_chord_latch()
        } else {
            Vec::new()
        }
    }

    /// Latch a voicing built from the active `FormSpine` chord (or major triad fallback)
    /// rooted near `root_midi`.
    pub fn latch_chord_around(&mut self, root_midi: u8) -> Vec<KeyboardEvent> {
        let mut events = self.release_chord_latch();
        let intervals: Vec<u8> = if !self.guide.chord_intervals.is_empty() {
            self.guide.chord_intervals.clone()
        } else {
            vec![0, 4, 7]
        };
        let vel = self.velocity();
        for iv in intervals {
            if let Some(pitch) = root_midi.checked_add(iv).filter(|&p| p <= 127) {
                if self.chord_latch.latched_pitches.insert(pitch)
                    && !self.held.contains(&Some(pitch))
                {
                    self.last_pitch = Some(pitch);
                    events.push(KeyboardEvent::NoteOn {
                        pitch,
                        velocity: vel,
                    });
                }
            }
        }
        events
    }

    /// Trigger the active `FormSpine` chord at inversion `inversion` (`0` = root position).
    pub fn trigger_chord_degree(&mut self, inversion: usize) -> Vec<KeyboardEvent> {
        let mut events = self.release_chord_latch();
        let root_pc = self.guide.chord_root_pc.unwrap_or(0);
        let base_root =
            self.base_midi() + ((12 + root_pc as i16 - (self.base_midi() % 12) as i16) % 12) as u8;
        let intervals: Vec<u8> = if !self.guide.chord_intervals.is_empty() {
            self.guide.chord_intervals.clone()
        } else {
            vec![0, 4, 7]
        };
        self.chord_latch.active_inversion = inversion % intervals.len().max(1);
        let vel = self.velocity();
        for (i, &iv) in intervals.iter().enumerate() {
            let oct_bump = if i < self.chord_latch.active_inversion {
                12
            } else {
                0
            };
            if let Some(pitch) = base_root
                .checked_add(iv)
                .and_then(|p| p.checked_add(oct_bump))
                .filter(|&p| p <= 127)
            {
                if self.chord_latch.latched_pitches.insert(pitch)
                    && !self.held.contains(&Some(pitch))
                {
                    self.last_pitch = Some(pitch);
                    events.push(KeyboardEvent::NoteOn {
                        pitch,
                        velocity: vel,
                    });
                }
            }
        }
        events
    }

    /// Release all latched chord tones.
    pub fn release_chord_latch(&mut self) -> Vec<KeyboardEvent> {
        let mut events = Vec::new();
        let latched: Vec<u8> = std::mem::take(&mut self.chord_latch.latched_pitches)
            .into_iter()
            .collect();
        for pitch in latched {
            if !self.held.contains(&Some(pitch)) && !self.sustained_pitches.contains(&pitch) {
                events.push(KeyboardEvent::NoteOff { pitch });
            }
        }
        events
    }

    /// Panic / release every local key, sustained note, and latched chord tone.
    pub fn release_all(&mut self) -> Vec<KeyboardEvent> {
        let mut events = Vec::new();
        let was_sustain = self.sustain_down;
        self.sustain_down = false;
        for src in 0..self.held.len() {
            if let Some(p) = self.held[src].take() {
                if !self.held.contains(&Some(p)) {
                    events.push(KeyboardEvent::NoteOff { pitch: p });
                }
            }
        }
        for p in std::mem::take(&mut self.sustained_pitches) {
            if !events.contains(&KeyboardEvent::NoteOff { pitch: p }) {
                events.push(KeyboardEvent::NoteOff { pitch: p });
            }
        }
        for p in std::mem::take(&mut self.chord_latch.latched_pitches) {
            if !events.contains(&KeyboardEvent::NoteOff { pitch: p }) {
                events.push(KeyboardEvent::NoteOff { pitch: p });
            }
        }
        if was_sustain {
            events.push(KeyboardEvent::SustainPedal { down: false });
        }
        events
    }

    /// Pointer drag over key index `key_idx` (`None` on pointer up / outside bed).
    pub fn set_mouse_key(&mut self, key_idx: Option<usize>) -> Vec<KeyboardEvent> {
        let next_pitch = key_idx
            .and_then(|i| self.key_semitone_offset(i))
            .and_then(|off| self.base_midi().checked_add(off))
            .filter(|&p| p <= 127);
        if !self.chord_latch.enabled && next_pitch == self.held[MOUSE_SOURCE] {
            return Vec::new();
        }
        let mut events = self.release(MOUSE_SOURCE);
        if let Some(idx) = key_idx {
            events.extend(self.press(MOUSE_SOURCE, idx));
        }
        events
    }

    pub fn set_external_note(&mut self, pitch: u8, on: bool) {
        if pitch > 127 {
            return;
        }
        if on {
            self.external_held.insert(pitch);
            self.last_pitch = Some(pitch);
        } else {
            self.external_held.remove(&pitch);
        }
    }

    pub fn is_active(&self, pitch: u8) -> bool {
        self.held.contains(&Some(pitch))
            || self.sustained_pitches.contains(&pitch)
            || self.chord_latch.latched_pitches.contains(&pitch)
            || self.external_held.contains(&pitch)
    }

    pub fn active_pitches(&self) -> BTreeSet<u8> {
        self.held
            .iter()
            .flatten()
            .copied()
            .chain(self.sustained_pitches.iter().copied())
            .chain(self.chord_latch.latched_pitches.iter().copied())
            .chain(self.external_held.iter().copied())
            .collect()
    }

    /// Build the visual key-cap layout geometry for `width x height` logical points.
    pub fn visual_layout(&self, width: f32, height: f32) -> KeyCapLayout {
        let mut caps = Vec::new();
        match self.layout {
            KeyboardLayout::Piano => {
                const WHITE: [usize; 11] = [0, 2, 4, 5, 7, 9, 11, 12, 14, 16, 17];
                const BLACK: [(usize, usize); 7] =
                    [(1, 1), (3, 2), (6, 4), (8, 5), (10, 6), (13, 8), (15, 9)];
                let unit = width / 11.0;

                for (wi, &idx) in WHITE.iter().enumerate() {
                    let pitch = self
                        .base_midi()
                        .checked_add(idx as u8)
                        .filter(|&p| p <= 127);
                    caps.push(self.make_cap(
                        idx,
                        piano_cap_label(idx),
                        pitch,
                        unit * wi as f32 + 1.0,
                        0.0,
                        (unit - 2.0).max(1.0),
                        (height - 1.0).max(1.0),
                        false,
                    ));
                }
                for &(idx, boundary) in &BLACK {
                    let pitch = self
                        .base_midi()
                        .checked_add(idx as u8)
                        .filter(|&p| p <= 127);
                    caps.push(self.make_cap(
                        idx,
                        piano_cap_label(idx),
                        pitch,
                        unit * (boundary as f32 - 0.295),
                        0.0,
                        unit * 0.59,
                        height * 0.60,
                        true,
                    ));
                }
            }
            KeyboardLayout::Isomorphic => {
                let cols = 8.0;
                let rows = 3.0;
                let gap = 3.0;
                let cell_w = ((width - gap * (cols - 1.0)) / cols).max(8.0);
                let cell_h = ((height - gap * (rows - 1.0)) / rows).max(8.0);
                for (idx, &(_, label, row, col, offset)) in ISO_KEYS.iter().enumerate() {
                    let pitch = self.base_midi().checked_add(offset).filter(|&p| p <= 127);
                    let is_black = pitch.is_some_and(|p| matches!(p % 12, 1 | 3 | 6 | 8 | 10));
                    caps.push(self.make_cap(
                        idx,
                        label,
                        pitch,
                        col as f32 * (cell_w + gap),
                        row as f32 * (cell_h + gap),
                        cell_w,
                        cell_h,
                        is_black,
                    ));
                }
            }
        }
        KeyCapLayout {
            layout: self.layout,
            width,
            height,
            caps,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_cap(
        &self,
        index: usize,
        keycap: &'static str,
        pitch: Option<u8>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        is_black: bool,
    ) -> KeyCapRect {
        KeyCapRect {
            index,
            keycap,
            note_name: pitch.map(note_name).unwrap_or_else(|| "-".into()),
            pitch,
            x,
            y,
            w,
            h,
            is_black,
            is_active: pitch.is_some_and(|p| self.is_active(p)),
            is_sustained: pitch.is_some_and(|p| self.sustained_pitches.contains(&p)),
            is_latched: pitch.is_some_and(|p| self.chord_latch.latched_pitches.contains(&p)),
            in_scale: pitch.is_some_and(|p| self.guide.in_scale(p)),
            in_chord: pitch.is_some_and(|p| self.guide.in_chord(p)),
            is_chord_root: pitch.is_some_and(|p| self.guide.is_chord_root(p)),
            disabled: pitch.is_none(),
        }
    }

    pub fn handle_physical_input(&mut self, input: &PhysicalInput) -> InputOutcome {
        handle_physical_input(self, input)
    }

    pub fn handle_key_event(&mut self, ev: &KeyEvent, tx: &Tx, down: bool) -> InputOutcome {
        handle_key_event_parts(self, ev, tx.physical_key(), tx.key_repeat(), down)
    }
}

fn piano_cap_label(idx: usize) -> &'static str {
    const LABELS: [&str; 18] = [
        "A", "W", "S", "E", "D", "F", "T", "G", "Y", "H", "U", "J", "K", "O", "L", "P", ";", "'",
    ];
    LABELS.get(idx).copied().unwrap_or("")
}

/// Process a physical key transition (`Z`/`X` octave, `C`/`V` velocity, `ShiftLeft`/`Space` sustain, note keys).
pub fn handle_code(kb: &mut KeyboardState, code: Code, down: bool, repeat: bool) -> InputOutcome {
    match code {
        Code::KeyZ => {
            if down && !repeat {
                kb.shift_octave(-1);
            }
            return InputOutcome {
                handled: true,
                events: Vec::new(),
            };
        }
        Code::KeyX => {
            if down && !repeat {
                kb.shift_octave(1);
            }
            return InputOutcome {
                handled: true,
                events: Vec::new(),
            };
        }
        Code::KeyC => {
            if down && !repeat {
                kb.velocity_layer = kb.velocity_layer.step_down();
            }
            return InputOutcome {
                handled: true,
                events: Vec::new(),
            };
        }
        Code::KeyV => {
            if down && !repeat {
                kb.velocity_layer = kb.velocity_layer.step_up();
            }
            return InputOutcome {
                handled: true,
                events: Vec::new(),
            };
        }
        Code::Tab => {
            if down && !repeat {
                let events = kb.set_sustain(!kb.sustain_down);
                return InputOutcome {
                    handled: true,
                    events,
                };
            }
            return InputOutcome {
                handled: true,
                events: Vec::new(),
            };
        }
        _ => {}
    }

    let key_idx = match kb.layout {
        KeyboardLayout::Piano => PIANO_KEYS.iter().position(|&k| k == code),
        KeyboardLayout::Isomorphic => ISO_KEYS.iter().position(|entry| entry.0 == code),
    };
    if let Some(idx) = key_idx {
        let events = if down {
            if !repeat {
                kb.press(idx, idx)
            } else {
                Vec::new()
            }
        } else {
            kb.release(idx)
        };
        return InputOutcome {
            handled: true,
            events,
        };
    }

    InputOutcome::default()
}

pub fn handle_physical_input(kb: &mut KeyboardState, input: &PhysicalInput) -> InputOutcome {
    match input {
        PhysicalInput::Key {
            key,
            mods,
            pressed,
            repeat,
        } => {
            if *pressed && (mods.logo || mods.ctrl || mods.alt) {
                return InputOutcome::default();
            }
            handle_code(kb, *key, *pressed, *repeat)
        }
        PhysicalInput::FocusLost => InputOutcome {
            handled: false,
            events: kb.release_all(),
        },
        PhysicalInput::Modifiers(_) => InputOutcome::default(),
    }
}

pub fn handle_key_event_parts(
    kb: &mut KeyboardState,
    ev: &KeyEvent,
    physical_key: Option<Code>,
    repeat: bool,
    down: bool,
) -> InputOutcome {
    if down && (ev.mods.logo || ev.mods.ctrl || ev.mods.alt) {
        return InputOutcome::default();
    }
    if let Some(code) = physical_key {
        let outcome = handle_code(kb, code, down, repeat);
        if outcome.handled {
            return outcome;
        }
    }
    if down && ev.key == Key::Escape {
        return InputOutcome {
            handled: true,
            events: kb.release_all(),
        };
    }
    InputOutcome::default()
}
