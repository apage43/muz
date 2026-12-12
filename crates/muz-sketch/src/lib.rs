//! `FormSpine`-backed piano & harmonic-degree sketch roll (`Chromatic`,
//! `ScaleDegree`, `ChordDegree`) for `mz desk`.
//!
//! Resolves live chord tones and scale degrees directly from
//! [`muz_types::FormSpine::chord_at`] and [`muz_types::FormSpine::key`],
//! performs exact [`ScoreTick`] (`960,000` PPQ) snap-to-grid quantization,
//! tracks incoming sustain boundary crossings, and converts losslessly to and
//! from [`muz_proto::ScoreOverrideOp`].

use muz_proto::{ChangeMutation, ChangeRecord, ScoreOverrideMode, ScoreOverrideOp, SketchNoteAtom};
use muz_score::{PartScore, ScoreEvent, resolve_pitch};
use muz_types::{
    BoundaryPolicy, CANONICAL_PPQ, ChordSpec, DefId, FormSpine, KeySignature, OccurrencePath,
    ScoreTick, SemanticHash, TickSpan,
};
use serde::{Deserialize, Serialize};
use std::fmt;

pub use muz_proto::SketchCoordinateSpace;

const NOTE_NAMES_SHARP: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

const NOTE_NAMES_MZ: [&str; 12] = [
    "c", "c#", "d", "eb", "e", "f", "f#", "g", "ab", "a", "bb", "b",
];

/// Typed error returned by sketch resolution, editing, and override export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SketchError {
    NoActiveChord {
        part_id: String,
        tick: ScoreTick,
    },
    NoKeySignature,
    EmptyChordIntervals,
    CrossingSustainsForbidden {
        count: usize,
    },
    InvalidDuration(ScoreTick),
    NoteNotFound(u64),
    MissingAssetPath(ScoreOverrideMode),
    /// The language has no construct that binds a recorded take to a part, so a take cannot be
    /// staged as a source edit.
    AssetTakeUnsupported(ScoreOverrideMode),
}

impl fmt::Display for SketchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoActiveChord { part_id, tick } => {
                write!(f, "no active chord for part `{part_id}` at tick {}", tick.0)
            }
            Self::NoKeySignature => write!(f, "FormSpine has no key signature for ScaleDegree"),
            Self::EmptyChordIntervals => write!(f, "active chord has no pitch classes"),
            Self::CrossingSustainsForbidden { count } => write!(
                f,
                "{count} incoming sustain(s) cross the edit start boundary under ForbidCrossingSustains"
            ),
            Self::InvalidDuration(d) => write!(f, "note duration must be positive, got {}", d.0),
            Self::NoteNotFound(id) => write!(f, "sketch note {id} not found"),
            Self::MissingAssetPath(mode) => {
                write!(f, "override mode {mode:?} requires an asset_rel_path")
            }
            Self::AssetTakeUnsupported(mode) => {
                write!(f, "override mode {mode:?} cannot be written to source yet")
            }
        }
    }
}

impl std::error::Error for SketchError {}

/// Exact rhythmic snap grid backed by `CANONICAL_PPQ` (`960,000` ticks/quarter).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GridDivision {
    Whole,
    Half,
    Quarter,
    Eighth,
    Sixteenth,
    ThirtySecond,
    TripletQuarter,
    TripletEighth,
}

impl GridDivision {
    pub const ALL: [Self; 8] = [
        Self::Whole,
        Self::Half,
        Self::Quarter,
        Self::Eighth,
        Self::Sixteenth,
        Self::ThirtySecond,
        Self::TripletQuarter,
        Self::TripletEighth,
    ];

    /// Exact number of `ScoreTick`s per grid step (zero floating-point drift).
    pub const fn ticks(self) -> ScoreTick {
        match self {
            Self::Whole => ScoreTick(CANONICAL_PPQ * 4),
            Self::Half => ScoreTick(CANONICAL_PPQ * 2),
            Self::Quarter => ScoreTick(CANONICAL_PPQ),
            Self::Eighth => ScoreTick(CANONICAL_PPQ / 2),
            Self::Sixteenth => ScoreTick(CANONICAL_PPQ / 4),
            Self::ThirtySecond => ScoreTick(CANONICAL_PPQ / 8),
            Self::TripletQuarter => ScoreTick((CANONICAL_PPQ * 2) / 3),
            Self::TripletEighth => ScoreTick(CANONICAL_PPQ / 3),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Whole => "1/1",
            Self::Half => "1/2",
            Self::Quarter => "1/4",
            Self::Eighth => "1/8",
            Self::Sixteenth => "1/16",
            Self::ThirtySecond => "1/32",
            Self::TripletQuarter => "1/4T",
            Self::TripletEighth => "1/8T",
        }
    }

    /// Snap `tick` to the nearest grid line relative to `origin`.
    pub const fn snap_tick(self, tick: ScoreTick, origin: ScoreTick) -> ScoreTick {
        let step = self.ticks().0;
        let rel = tick.0 - origin.0;
        let rounded = if rel >= 0 {
            ((rel + step / 2) / step) * step
        } else {
            ((rel - step / 2) / step) * step
        };
        ScoreTick(origin.0 + rounded)
    }

    /// Snap a positive duration to the nearest grid multiple, clamped to at least one step.
    pub const fn snap_duration(self, dur: ScoreTick) -> ScoreTick {
        let step = self.ticks().0;
        if dur.0 <= step {
            return ScoreTick(step);
        }
        let rounded = ((dur.0 + step / 2) / step) * step;
        ScoreTick(if rounded < step { step } else { rounded })
    }
}

/// Format a MIDI pitch (`0..=127`) for UI readouts (e.g. `"E4"`, `"F#5"`).
pub fn format_midi_name(midi: f64) -> String {
    let m = midi.round().clamp(0.0, 127.0) as i32;
    let pc = m.rem_euclid(12) as usize;
    let oct = m / 12 - 1;
    format!("{}{oct}", NOTE_NAMES_SHARP[pc])
}

/// Format a MIDI pitch as a `.mz` scientific pitch token (e.g. `"e4"`, `"f#5"`).
pub fn format_midi_mz(midi: f64) -> String {
    let m = midi.round().clamp(0.0, 127.0) as i32;
    let pc = m.rem_euclid(12) as usize;
    let oct = m / 12 - 1;
    format!("{}{oct}", NOTE_NAMES_MZ[pc])
}

/// Format a chord-degree atom as a `.mz` degree token (e.g. `"^1"`, `"^3"`, `"#^5"`).
pub fn format_chord_degree_mz(
    coordinate: i16,
    accidental_semitones: i8,
    chord: Option<&ChordSpec>,
) -> String {
    let acc = match accidental_semitones {
        a if a > 0 => "#".repeat(a as usize),
        a if a < 0 => "b".repeat((-a) as usize),
        _ => String::new(),
    };
    let deg_num = chord
        .and_then(|c| {
            let len = c.intervals_semitones.len() as isize;
            if len == 0 {
                return None;
            }
            let idx = (coordinate as isize).rem_euclid(len) as usize;
            Some(interval_to_degree_number(c.intervals_semitones[idx]))
        })
        .unwrap_or_else(|| (coordinate.rem_euclid(7) + 1) as u8);
    format!("{acc}^{deg_num}")
}

fn interval_to_degree_number(semitones: u8) -> u8 {
    match semitones {
        0 => 1,
        1 | 2 => 2,
        3 | 4 => 3,
        5 | 6 => 4,
        7 => 5,
        8 | 9 => 6,
        10 | 11 => 7,
        12 => 8,
        13 | 14 => 9,
        17 | 18 => 11,
        20 | 21 => 13,
        other => (other % 12) + 1,
    }
}

/// Resolve a [`SketchNoteAtom`] into an exact MIDI pitch using `FormSpine`.
pub fn resolve_atom_midi(
    atom: &SketchNoteAtom,
    space: SketchCoordinateSpace,
    part_id: &str,
    spine: &FormSpine,
) -> Result<f64, SketchError> {
    match space {
        SketchCoordinateSpace::Chromatic => {
            Ok((atom.coordinate as i32 + atom.accidental_semitones as i32) as f64)
        }
        SketchCoordinateSpace::ScaleDegree => {
            let key = spine.key.ok_or(SketchError::NoKeySignature)?;
            Ok(key.degree_to_midi(atom.coordinate, atom.accidental_semitones, atom.octave))
        }
        SketchCoordinateSpace::ChordDegree => {
            let chord =
                spine
                    .chord_at(part_id, atom.at)
                    .ok_or_else(|| SketchError::NoActiveChord {
                        part_id: part_id.to_owned(),
                        tick: atom.at,
                    })?;
            let pcs = chord.pitch_classes();
            if pcs.is_empty() {
                return Err(SketchError::EmptyChordIntervals);
            }
            let idx = (atom.coordinate as isize).rem_euclid(pcs.len() as isize) as usize;
            let oct_shift = (atom.coordinate as isize).div_euclid(pcs.len() as isize) as i32;
            let midi = (atom.octave as i32 + 1 + oct_shift) * 12
                + pcs[idx] as i32
                + atom.accidental_semitones as i32;
            Ok(midi as f64)
        }
    }
}

/// Encode a MIDI pitch into a [`SketchNoteAtom`] in `space`, guaranteeing exact
/// round-trip resolution under [`resolve_atom_midi`].
#[allow(clippy::too_many_arguments)] // each argument is an independent part of the note
pub fn encode_midi_to_atom(
    midi: f64,
    at: ScoreTick,
    dur: ScoreTick,
    velocity: f32,
    space: SketchCoordinateSpace,
    part_id: &str,
    spine: &FormSpine,
    origin_hash: Option<SemanticHash>,
) -> SketchNoteAtom {
    let target = midi.round().clamp(0.0, 127.0) as i32;
    let vel = velocity.clamp(0.01, 1.0);
    match space {
        SketchCoordinateSpace::Chromatic => SketchNoteAtom {
            at,
            dur,
            coordinate: target as i16,
            accidental_semitones: 0,
            octave: (target.div_euclid(12) - 1) as i8,
            velocity: vel,
            origin_hash,
        },
        SketchCoordinateSpace::ScaleDegree => {
            if let Some(key) = spine.key {
                let (coordinate, accidental, octave) = encode_in_key(target, key);
                SketchNoteAtom {
                    at,
                    dur,
                    coordinate,
                    accidental_semitones: accidental,
                    octave,
                    velocity: vel,
                    origin_hash,
                }
            } else {
                SketchNoteAtom {
                    at,
                    dur,
                    coordinate: target as i16,
                    accidental_semitones: 0,
                    octave: (target.div_euclid(12) - 1) as i8,
                    velocity: vel,
                    origin_hash,
                }
            }
        }
        SketchCoordinateSpace::ChordDegree => {
            if let Some(chord) = spine.chord_at(part_id, at)
                && !chord.intervals_semitones.is_empty()
            {
                let (coordinate, accidental, octave) = encode_in_chord(target, chord);
                SketchNoteAtom {
                    at,
                    dur,
                    coordinate,
                    accidental_semitones: accidental,
                    octave,
                    velocity: vel,
                    origin_hash,
                }
            } else {
                SketchNoteAtom {
                    at,
                    dur,
                    coordinate: target as i16,
                    accidental_semitones: 0,
                    octave: (target.div_euclid(12) - 1) as i8,
                    velocity: vel,
                    origin_hash,
                }
            }
        }
    }
}

fn encode_in_key(target_midi: i32, key: KeySignature) -> (i16, i8, i8) {
    let approx_oct = (target_midi.div_euclid(12) - 1).clamp(-1, 9);
    let mut best: Option<(i32, i16, i8, i8)> = None;
    for oct in (approx_oct - 1)..=(approx_oct + 1) {
        if !(-1..=9).contains(&oct) {
            continue;
        }
        for deg in 0..7i16 {
            let base = key.degree_to_midi(deg, 0, oct as i8) as i32;
            let diff = target_midi - base;
            if (-2..=2).contains(&diff) {
                let score = diff.abs() * 10 + if diff < 0 { 1 } else { 0 };
                let better = best.is_none_or(|(b_score, _, _, _)| score < b_score);
                if better {
                    best = Some((score, deg, diff as i8, oct as i8));
                }
            }
        }
    }
    if let Some((_, deg, acc, oct)) = best {
        (deg, acc, oct)
    } else {
        (0, 0, approx_oct as i8)
    }
}

fn encode_in_chord(target_midi: i32, chord: &ChordSpec) -> (i16, i8, i8) {
    let pcs = chord.pitch_classes();
    let approx_oct = (target_midi.div_euclid(12) - 1).clamp(-1, 9);
    let mut best: Option<(i32, i16, i8, i8)> = None;
    for oct in (approx_oct - 1)..=(approx_oct + 1) {
        if !(-1..=9).contains(&oct) {
            continue;
        }
        for (idx, &pc) in pcs.iter().enumerate() {
            let base = (oct + 1) * 12 + pc as i32;
            let diff = target_midi - base;
            if (-6..=6).contains(&diff) {
                let score = diff.abs() * 16 + (idx as i32) * 2 + if diff < 0 { 1 } else { 0 };
                let better = best.is_none_or(|(b_score, _, _, _)| score < b_score);
                if better {
                    best = Some((score, idx as i16, diff as i8, oct as i8));
                }
            }
        }
    }
    if let Some((_, deg, acc, oct)) = best {
        (deg, acc, oct)
    } else {
        (0, 0, approx_oct as i8)
    }
}

/// Visual gutter descriptor for one pitch/degree row in the sketch roll.
#[derive(Clone, Debug, PartialEq)]
pub struct RowDescriptor {
    pub row_index: i16,
    pub label: String,
    pub midi_hint: f64,
    pub is_root: bool,
    pub is_chord_tone: bool,
    pub is_scale_tone: bool,
    pub is_black_key: bool,
}

/// A sustaining tone from before `span.start` that crosses into the edited window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IncomingSustain {
    pub tone_id: DefId,
    pub pitch_midi: f64,
    pub started_at: ScoreTick,
    pub ends_at: ScoreTick,
    pub label: String,
}

/// Detect all tones in `part_score` that begin strictly before `span.start` and
/// ring past `span.start`, by their length or through a tie into a note at or after
/// `span.start` (the compiler splits a tied note into one event per segment). For a tie,
/// `ends_at` is the end of the segment the tie continues into.
pub fn detect_incoming_sustains(
    part_score: &PartScore,
    span: TickSpan,
    spine: &FormSpine,
) -> Vec<IncomingSustain> {
    let mut out: Vec<IncomingSustain> = Vec::new();
    let mut before = std::collections::BTreeMap::new();
    for ev in &part_score.events {
        let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
        let ends_at = ScoreTick(at.0 + dur.0);
        if *at >= span.start {
            continue;
        }
        for tone in tones {
            let Ok(midi) = resolve_pitch(&tone.pitch, &part_score.part_id, *at, spine) else {
                continue;
            };
            let sustain = IncomingSustain {
                tone_id: tone.id,
                pitch_midi: midi,
                started_at: *at,
                ends_at,
                label: format_midi_name(midi),
            };
            if ends_at > span.start {
                out.push(sustain);
            } else {
                before.insert(tone.id, sustain);
            }
        }
    }
    for ev in &part_score.events {
        let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
        if *at < span.start {
            continue;
        }
        for tone in tones {
            if let Some(tie) = tone.tie_from
                && let Some(mut sustain) = before.remove(&tie.prev_tone)
            {
                sustain.ends_at = ScoreTick(at.0 + dur.0);
                out.push(sustain);
            }
        }
    }
    out
}

/// One editable note inside [`SketchRoll`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SketchNote {
    pub id: u64,
    pub atom: SketchNoteAtom,
    pub selected: bool,
}

#[derive(Clone, Debug)]
struct RollSnapshot {
    space: SketchCoordinateSpace,
    notes: Vec<SketchNote>,
}

/// Interactive `FormSpine`-backed piano & harmonic-degree sketch roll.
#[derive(Clone, Debug)]
pub struct SketchRoll {
    pub part_id: String,
    pub occurrence: OccurrencePath,
    pub span: TickSpan,
    pub spine: FormSpine,
    pub space: SketchCoordinateSpace,
    pub mode: ScoreOverrideMode,
    pub boundary_policy: BoundaryPolicy,
    pub grid: GridDivision,
    pub notes: Vec<SketchNote>,
    pub incoming_sustains: Vec<IncomingSustain>,
    pub asset_rel_path: Option<String>,
    next_id: u64,
    edit_version: u64,
    undo_stack: Vec<RollSnapshot>,
    redo_stack: Vec<RollSnapshot>,
}

impl SketchRoll {
    /// Part-local beat grid intersecting this half-open edit window.
    /// Retain the original start so panning cannot move a beat.
    pub fn visible_bars(&self) -> Vec<muz_types::NumberedBar> {
        self.spine
            .bar_map(Some(&self.part_id))
            .entries()
            .iter()
            .copied()
            .filter(|entry| entry.bar.start < self.span.end && entry.bar.end > self.span.start)
            .collect()
    }

    pub fn new(
        part_id: impl Into<String>,
        occurrence: OccurrencePath,
        span: TickSpan,
        spine: FormSpine,
        space: SketchCoordinateSpace,
    ) -> Self {
        Self {
            part_id: part_id.into(),
            occurrence,
            span,
            spine,
            space,
            mode: ScoreOverrideMode::QuantizedScore,
            boundary_policy: BoundaryPolicy::ForbidCrossingSustains,
            grid: GridDivision::Sixteenth,
            notes: Vec::new(),
            incoming_sustains: Vec::new(),
            asset_rel_path: None,
            next_id: 1,
            edit_version: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    /// Hydrate a [`SketchRoll`] from a compiled [`PartScore`] slice and `FormSpine`,
    /// automatically detecting incoming crossing sustains and preserving `origin_hash`.
    pub fn from_part_score(
        part_score: &PartScore,
        occurrence: OccurrencePath,
        span: TickSpan,
        spine: FormSpine,
        space: SketchCoordinateSpace,
    ) -> Self {
        let mut roll = Self::new(part_score.part_id.clone(), occurrence, span, spine, space);
        roll.incoming_sustains = detect_incoming_sustains(part_score, span, &roll.spine);

        for ev in &part_score.events {
            let origin = Some(ev.semantic_hash());
            match ev {
                ScoreEvent::Voicing { at, dur, tones, .. } => {
                    if *at >= span.start && *at < span.end {
                        for tone in tones {
                            if let Ok(midi) =
                                resolve_pitch(&tone.pitch, &part_score.part_id, *at, &roll.spine)
                            {
                                let atom = encode_midi_to_atom(
                                    midi,
                                    *at,
                                    *dur,
                                    tone.velocity,
                                    space,
                                    &part_score.part_id,
                                    &roll.spine,
                                    origin,
                                );
                                let id = roll.next_id;
                                roll.next_id += 1;
                                roll.notes.push(SketchNote {
                                    id,
                                    atom,
                                    selected: false,
                                });
                            }
                        }
                    }
                }
            }
        }
        roll.sort_notes();
        roll
    }

    /// Losslessly reconstruct a [`SketchRoll`] from a [`ScoreOverrideOp`].
    pub fn from_score_override_op(op: &ScoreOverrideOp, spine: FormSpine) -> Self {
        let mut roll = Self::new(
            op.part_id.clone(),
            op.occurrence.clone(),
            op.span,
            spine,
            op.space,
        );
        roll.mode = op.mode;
        roll.boundary_policy = op.boundary_policy;
        roll.asset_rel_path = op.asset_rel_path.clone();
        for atom in &op.notes {
            let id = roll.next_id;
            roll.next_id += 1;
            roll.notes.push(SketchNote {
                id,
                atom: atom.clone(),
                selected: false,
            });
        }
        roll
    }

    /// Export this roll as a [`ScoreOverrideOp`], enforcing `BoundaryPolicy` and
    /// `ScoreOverrideMode` invariants.
    pub fn to_score_override_op(&self) -> Result<ScoreOverrideOp, SketchError> {
        if !self.incoming_sustains.is_empty()
            && self.boundary_policy == BoundaryPolicy::ForbidCrossingSustains
        {
            return Err(SketchError::CrossingSustainsForbidden {
                count: self.incoming_sustains.len(),
            });
        }
        if matches!(
            self.mode,
            ScoreOverrideMode::AssetMidiTake | ScoreOverrideMode::AssetAudioTake
        ) && self.asset_rel_path.as_deref().is_none_or(str::is_empty)
        {
            return Err(SketchError::MissingAssetPath(self.mode));
        }
        if self.mode != ScoreOverrideMode::QuantizedScore {
            return Err(SketchError::AssetTakeUnsupported(self.mode));
        }

        Ok(ScoreOverrideOp {
            part_id: self.part_id.clone(),
            occurrence: self.occurrence.clone(),
            span: self.span,
            space: self.space,
            mode: self.mode,
            boundary_policy: self.boundary_policy,
            notes: self.notes.iter().map(|n| n.atom.clone()).collect(),
            asset_rel_path: self.asset_rel_path.clone(),
        })
    }

    /// Wrap this roll's override as a staged [`ChangeRecord`] for `.muzdesk/changes/`.
    pub fn to_change_record(
        &self,
        ulid: impl Into<String>,
        base_revision: u64,
        base_tree_digest: impl Into<String>,
        summary: impl Into<String>,
    ) -> Result<ChangeRecord, SketchError> {
        self.to_change_record_for(ulid, base_revision, base_tree_digest, summary, None)
    }

    /// [`Self::to_change_record`] anchored to `target_file`, the entry `.mz` file or project
    /// directory (relative to the collaboration root, `.` for the root) whose compile this roll
    /// was hydrated from.
    pub fn to_change_record_for(
        &self,
        ulid: impl Into<String>,
        base_revision: u64,
        base_tree_digest: impl Into<String>,
        summary: impl Into<String>,
        target_file: Option<String>,
    ) -> Result<ChangeRecord, SketchError> {
        let op = self.to_score_override_op()?;
        let mut record = ChangeRecord::new(
            ulid,
            base_revision,
            base_tree_digest,
            summary,
            vec![ChangeMutation::Score(op)],
        );
        record.target_file = target_file;
        Ok(record)
    }

    pub fn edit_version(&self) -> u64 {
        self.edit_version
    }

    fn push_undo(&mut self) {
        self.edit_version += 1;
        self.undo_stack.push(RollSnapshot {
            space: self.space,
            notes: self.notes.clone(),
        });
        self.redo_stack.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.edit_version += 1;
        self.redo_stack.push(RollSnapshot {
            space: self.space,
            notes: self.notes.clone(),
        });
        self.space = prev.space;
        self.notes = prev.notes;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.edit_version += 1;
        self.undo_stack.push(RollSnapshot {
            space: self.space,
            notes: self.notes.clone(),
        });
        self.space = next.space;
        self.notes = next.notes;
        true
    }

    fn sort_notes(&mut self) {
        self.notes
            .sort_by_key(|n| (n.atom.at.0, n.atom.octave, n.atom.coordinate, n.id));
    }

    /// Add an exact [`SketchNoteAtom`], optionally snapping onset and duration to `self.grid`.
    pub fn add_note_atom(
        &mut self,
        mut atom: SketchNoteAtom,
        snap: bool,
    ) -> Result<u64, SketchError> {
        if atom.dur.0 <= 0 {
            return Err(SketchError::InvalidDuration(atom.dur));
        }
        if snap {
            atom.at = self.grid.snap_tick(atom.at, self.span.start);
            atom.dur = self.grid.snap_duration(atom.dur);
        }
        atom.velocity = atom.velocity.clamp(0.01, 1.0);
        self.push_undo();
        let id = self.next_id;
        self.next_id += 1;
        self.notes.push(SketchNote {
            id,
            atom,
            selected: false,
        });
        self.sort_notes();
        Ok(id)
    }

    /// Add a note by MIDI pitch, automatically encoding it in `self.space` against `FormSpine`.
    pub fn add_note_midi(
        &mut self,
        midi: f64,
        at: ScoreTick,
        dur: ScoreTick,
        velocity: f32,
        snap: bool,
    ) -> Result<u64, SketchError> {
        if dur.0 <= 0 {
            return Err(SketchError::InvalidDuration(dur));
        }
        let snapped_at = if snap {
            self.grid.snap_tick(at, self.span.start)
        } else {
            at
        };
        let snapped_dur = if snap {
            self.grid.snap_duration(dur)
        } else {
            dur
        };
        let atom = encode_midi_to_atom(
            midi,
            snapped_at,
            snapped_dur,
            velocity,
            self.space,
            &self.part_id,
            &self.spine,
            None,
        );
        self.add_note_atom(atom, false)
    }

    pub fn delete_note(&mut self, id: u64) -> Result<SketchNote, SketchError> {
        let idx = self
            .notes
            .iter()
            .position(|n| n.id == id)
            .ok_or(SketchError::NoteNotFound(id))?;
        self.push_undo();
        Ok(self.notes.remove(idx))
    }

    pub fn delete_selected(&mut self) -> usize {
        let count = self.notes.iter().filter(|n| n.selected).count();
        if count == 0 {
            return 0;
        }
        self.push_undo();
        self.notes.retain(|n| !n.selected);
        count
    }

    pub fn clear_selection(&mut self) {
        for n in &mut self.notes {
            n.selected = false;
        }
    }

    pub fn select_all(&mut self) -> usize {
        for n in &mut self.notes {
            n.selected = true;
        }
        self.notes.len()
    }

    pub fn is_selected(&self, id: u64) -> bool {
        self.notes.iter().any(|n| n.id == id && n.selected)
    }

    pub fn selected_count(&self) -> usize {
        self.notes.iter().filter(|n| n.selected).count()
    }

    pub fn selected_ids(&self) -> Vec<u64> {
        self.notes
            .iter()
            .filter(|n| n.selected)
            .map(|n| n.id)
            .collect()
    }

    pub fn select_ids(&mut self, ids: &[u64]) -> usize {
        let mut selected = 0;
        for n in &mut self.notes {
            n.selected = ids.contains(&n.id);
            if n.selected {
                selected += 1;
            }
        }
        selected
    }

    pub fn select_only(&mut self, id: u64) -> Result<(), SketchError> {
        if !self.notes.iter().any(|n| n.id == id) {
            return Err(SketchError::NoteNotFound(id));
        }
        for n in &mut self.notes {
            n.selected = n.id == id;
        }
        Ok(())
    }

    pub fn toggle_select(&mut self, id: u64) -> Result<bool, SketchError> {
        let note = self
            .notes
            .iter_mut()
            .find(|n| n.id == id)
            .ok_or(SketchError::NoteNotFound(id))?;
        note.selected = !note.selected;
        Ok(note.selected)
    }

    pub fn select_in_span(&mut self, span: TickSpan, midi_range: (f64, f64)) -> usize {
        self.select_in_span_with_base(span, midi_range, &[])
    }

    pub fn select_in_span_with_base(
        &mut self,
        span: TickSpan,
        midi_range: (f64, f64),
        base_ids: &[u64],
    ) -> usize {
        let lo = midi_range.0.min(midi_range.1);
        let hi = midi_range.0.max(midi_range.1);
        let mut selected = 0;
        for note in &mut self.notes {
            let end = ScoreTick(note.atom.at.0 + note.atom.dur.0);
            let overlaps = note.atom.at < span.end && end > span.start;
            let pitch_ok = resolve_atom_midi(&note.atom, self.space, &self.part_id, &self.spine)
                .is_ok_and(|m| m >= lo && m <= hi);
            note.selected = (overlaps && pitch_ok) || base_ids.contains(&note.id);
            if note.selected {
                selected += 1;
            }
        }
        selected
    }

    /// Drag a note by `(delta_ticks, delta_steps)` in the active coordinate space.
    pub fn drag_note(
        &mut self,
        id: u64,
        delta_ticks: i64,
        delta_steps: i16,
        snap: bool,
    ) -> Result<(), SketchError> {
        let idx = self
            .notes
            .iter()
            .position(|n| n.id == id)
            .ok_or(SketchError::NoteNotFound(id))?;
        self.push_undo();
        self.apply_drag_to_index(idx, delta_ticks, delta_steps, snap);
        self.sort_notes();
        Ok(())
    }

    /// Drag all selected notes together by `(delta_ticks, delta_steps)`.
    pub fn drag_selected(&mut self, delta_ticks: i64, delta_steps: i16, snap: bool) -> usize {
        let indices: Vec<usize> = self
            .notes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| n.selected.then_some(i))
            .collect();
        if indices.is_empty() {
            return 0;
        }
        self.push_undo();
        for idx in &indices {
            self.apply_drag_to_index(*idx, delta_ticks, delta_steps, snap);
        }
        self.sort_notes();
        indices.len()
    }

    fn apply_drag_to_index(&mut self, idx: usize, delta_ticks: i64, delta_steps: i16, snap: bool) {
        let origin = self.span.start;
        let max_start = self
            .span
            .end
            .0
            .saturating_sub(self.grid.ticks().0)
            .max(origin.0);
        let note = &mut self.notes[idx];
        let raw_at = ScoreTick((note.atom.at.0 + delta_ticks).clamp(origin.0, max_start));
        note.atom.at = if snap {
            self.grid.snap_tick(raw_at, origin).max(origin)
        } else {
            raw_at
        };

        match self.space {
            SketchCoordinateSpace::Chromatic => {
                let next = (note.atom.coordinate as i32 + delta_steps as i32).clamp(0, 127);
                note.atom.coordinate = next as i16;
                note.atom.octave = (next.div_euclid(12) - 1) as i8;
            }
            SketchCoordinateSpace::ScaleDegree => {
                let combined =
                    note.atom.octave as i32 * 7 + note.atom.coordinate as i32 + delta_steps as i32;
                let oct = combined.div_euclid(7).clamp(-1, 9);
                let deg = combined.rem_euclid(7);
                note.atom.octave = oct as i8;
                note.atom.coordinate = deg as i16;
            }
            SketchCoordinateSpace::ChordDegree => {
                let chord_len = self
                    .spine
                    .chord_at(&self.part_id, note.atom.at)
                    .map(|c| c.intervals_semitones.len().max(1) as i32)
                    .unwrap_or(4);
                let combined = note.atom.octave as i32 * chord_len
                    + note.atom.coordinate as i32
                    + delta_steps as i32;
                let oct = combined.div_euclid(chord_len).clamp(-1, 9);
                let deg = combined.rem_euclid(chord_len);
                note.atom.octave = oct as i8;
                note.atom.coordinate = deg as i16;
            }
        }
    }

    /// Resize a note's duration, optionally snapping to `self.grid`.
    pub fn resize_note(
        &mut self,
        id: u64,
        new_dur: ScoreTick,
        snap: bool,
    ) -> Result<ScoreTick, SketchError> {
        if new_dur.0 <= 0 {
            return Err(SketchError::InvalidDuration(new_dur));
        }
        let idx = self
            .notes
            .iter()
            .position(|n| n.id == id)
            .ok_or(SketchError::NoteNotFound(id))?;
        self.push_undo();
        let dur = if snap {
            self.grid.snap_duration(new_dur)
        } else {
            new_dur
        };
        self.notes[idx].atom.dur = dur;
        Ok(dur)
    }

    /// Set a single note's velocity (clamped to `0.01..=1.0`).
    pub fn set_velocity(&mut self, id: u64, velocity: f32) -> Result<f32, SketchError> {
        let idx = self
            .notes
            .iter()
            .position(|n| n.id == id)
            .ok_or(SketchError::NoteNotFound(id))?;
        self.push_undo();
        let clamped = velocity.clamp(0.01, 1.0);
        self.notes[idx].atom.velocity = clamped;
        Ok(clamped)
    }

    /// Adjust velocity on all selected notes by `delta` (clamped to `0.01..=1.0`).
    pub fn adjust_selected_velocity(&mut self, delta: f32) -> usize {
        let count = self.notes.iter().filter(|n| n.selected).count();
        if count == 0 {
            return 0;
        }
        self.push_undo();
        for note in &mut self.notes {
            if note.selected {
                note.atom.velocity = (note.atom.velocity + delta).clamp(0.01, 1.0);
            }
        }
        count
    }

    /// Quantize all notes in the roll onto `self.grid` relative to `self.span.start`.
    pub fn quantize_all(&mut self) {
        if self.notes.is_empty() {
            return;
        }
        self.push_undo();
        let origin = self.span.start;
        for note in &mut self.notes {
            note.atom.at = self.grid.snap_tick(note.atom.at, origin).max(origin);
            note.atom.dur = self.grid.snap_duration(note.atom.dur);
        }
        self.sort_notes();
    }

    /// Switch coordinate space and re-project every note through `FormSpine` so
    /// sounding MIDI pitches remain unchanged.
    pub fn switch_space(&mut self, target: SketchCoordinateSpace) -> Result<(), SketchError> {
        if self.space == target {
            return Ok(());
        }
        if target == SketchCoordinateSpace::ScaleDegree && self.spine.key.is_none() {
            return Err(SketchError::NoKeySignature);
        }
        let mut resolved = Vec::with_capacity(self.notes.len());
        for note in &self.notes {
            let midi = resolve_atom_midi(&note.atom, self.space, &self.part_id, &self.spine)?;
            resolved.push(midi);
        }
        self.push_undo();
        for (note, midi) in self.notes.iter_mut().zip(resolved) {
            note.atom = encode_midi_to_atom(
                midi,
                note.atom.at,
                note.atom.dur,
                note.atom.velocity,
                target,
                &self.part_id,
                &self.spine,
                note.atom.origin_hash,
            );
        }
        self.space = target;
        Ok(())
    }

    /// Resolve a note's sounding MIDI pitch in the active `FormSpine`.
    pub fn resolve_note_midi(&self, note: &SketchNote) -> Result<f64, SketchError> {
        resolve_atom_midi(&note.atom, self.space, &self.part_id, &self.spine)
    }

    /// Short display label for a note bar inside the roll (`"E4"`, `"3"`, `"^5"`).
    pub fn note_label(&self, note: &SketchNote) -> String {
        match self.space {
            SketchCoordinateSpace::Chromatic => {
                let midi = resolve_atom_midi(&note.atom, self.space, &self.part_id, &self.spine)
                    .unwrap_or(60.0);
                format_midi_name(midi)
            }
            SketchCoordinateSpace::ScaleDegree => {
                let acc = match note.atom.accidental_semitones {
                    a if a > 0 => "#".repeat(a as usize),
                    a if a < 0 => "b".repeat((-a) as usize),
                    _ => String::new(),
                };
                format!("{acc}{}", note.atom.coordinate.rem_euclid(7) + 1)
            }
            SketchCoordinateSpace::ChordDegree => {
                let chord = self.spine.chord_at(&self.part_id, note.atom.at);
                format_chord_degree_mz(note.atom.coordinate, note.atom.accidental_semitones, chord)
            }
        }
    }

    /// Compute the MIDI pitch range `[lo, hi]` across loaded notes and incoming sustains.
    pub fn pitch_range_midi(&self) -> Option<(i16, i16)> {
        let mut lo = i16::MAX;
        let mut hi = i16::MIN;
        for note in &self.notes {
            if let Ok(midi) = self.resolve_note_midi(note) {
                let m = midi.round().clamp(0.0, 127.0) as i16;
                lo = lo.min(m);
                hi = hi.max(m);
            }
        }
        for sus in &self.incoming_sustains {
            let m = sus.pitch_midi.round().clamp(0.0, 127.0) as i16;
            lo = lo.min(m);
            hi = hi.max(m);
        }
        if lo <= hi { Some((lo, hi)) } else { None }
    }

    /// Compute the median sounding MIDI pitch across loaded notes (falling back to
    /// incoming sustains) for centering tall piano-roll viewports on actual note density.
    pub fn median_midi(&self) -> Option<f64> {
        let mut pitches: Vec<f64> = self
            .notes
            .iter()
            .filter_map(|n| self.resolve_note_midi(n).ok())
            .collect();
        if pitches.is_empty() {
            pitches = self
                .incoming_sustains
                .iter()
                .map(|s| s.pitch_midi)
                .collect();
        }
        if pitches.is_empty() {
            return None;
        }
        pitches.sort_by(|a, b| a.total_cmp(b));
        let mid = pitches.len() / 2;
        if pitches.len() % 2 == 1 {
            Some(pitches[mid])
        } else {
            Some((pitches[mid - 1] + pitches[mid]) * 0.5)
        }
    }

    /// Scale degree label (`"1"`, `"3"`, `"5"`, ...) if `midi` belongs to the active key.
    pub fn scale_degree_label_for_midi(&self, midi: i16) -> Option<String> {
        let key = self.spine.key?;
        let pc = midi.rem_euclid(12) as u8;
        let root_pc = key.root.semitone();
        let rel = (pc + 12 - root_pc) % 12;
        key.mode
            .intervals_semitones()
            .iter()
            .position(|&iv| iv % 12 == rel)
            .map(|deg| format!("{}", deg + 1))
    }

    /// Chord tone label (`"root"`, `"3rd"`, `"5th"`, `"7th"`, ...) if `midi` is in the active chord.
    pub fn chord_tone_label_for_midi(&self, ref_tick: ScoreTick, midi: i16) -> Option<String> {
        let chord = self.spine.chord_at(&self.part_id, ref_tick)?;
        let pc = midi.rem_euclid(12) as u8;
        let root_pc = chord.root.semitone();
        let rel = (pc + 12 - root_pc) % 12;
        chord
            .intervals_semitones
            .iter()
            .find(|&&iv| iv % 12 == rel)
            .map(|&iv| match interval_to_degree_number(iv) {
                1 => "root".to_owned(),
                2 => "2nd".to_owned(),
                3 => "3rd".to_owned(),
                n => format!("{n}th"),
            })
    }

    /// Build a fitted chromatic piano-roll gutter covering every loaded note's actual pitch
    /// range `± pad_semitones` (at least `min_rows` semitones), highest pitch first.
    ///
    /// Scale and chord memberships are annotated on each [`RowDescriptor`] so UI overlays
    /// can tint and badge rows without ever folding or removing chromatic semitones.
    pub fn describe_chromatic_rows_fitted(
        &self,
        ref_tick: ScoreTick,
        pad_semitones: i16,
        min_rows: usize,
    ) -> Vec<RowDescriptor> {
        let chord = self.spine.chord_at(&self.part_id, ref_tick);
        let chord_pcs: Vec<u8> = chord.map(ChordSpec::pitch_classes).unwrap_or_default();
        let chord_root = chord.map(|c| c.root.semitone());
        let scale_pcs: Vec<u8> = self
            .spine
            .key
            .map(|k| {
                k.mode
                    .intervals_semitones()
                    .iter()
                    .map(|iv| (k.root.semitone() + iv) % 12)
                    .collect()
            })
            .unwrap_or_default();

        let pad = pad_semitones.max(0);
        let min_span = min_rows.max(1) as i16;
        let (mut lo, mut hi) = if let Some((n_lo, n_hi)) = self.pitch_range_midi() {
            ((n_lo - pad).clamp(0, 127), (n_hi + pad).clamp(0, 127))
        } else {
            (60, 75) // C4..D#5 default when empty
        };

        let cur_count = hi - lo + 1;
        if cur_count < min_span {
            let deficit = min_span - cur_count;
            let add_lo = deficit / 2;
            let add_hi = deficit - add_lo;
            lo = (lo - add_lo).clamp(0, 127);
            hi = (hi + add_hi).clamp(0, 127);
            let after = hi - lo + 1;
            if after < min_span {
                if lo == 0 {
                    hi = (min_span - 1).min(127);
                } else if hi == 127 {
                    lo = (127 - (min_span - 1)).max(0);
                }
            }
        }

        let mut rows = Vec::with_capacity((hi - lo + 1).max(1) as usize);
        for midi in (lo..=hi).rev() {
            let pc = midi.rem_euclid(12) as u8;
            let is_black = matches!(pc, 1 | 3 | 6 | 8 | 10);
            rows.push(RowDescriptor {
                row_index: midi,
                label: format_midi_name(midi as f64),
                midi_hint: midi as f64,
                is_root: chord_root == Some(pc),
                is_chord_tone: chord_pcs.contains(&pc),
                is_scale_tone: scale_pcs.contains(&pc),
                is_black_key: is_black,
            });
        }
        rows
    }

    /// Build labeled gutter rows (highest pitch/degree first) for UI rendering.
    pub fn describe_rows(&self, ref_tick: ScoreTick, row_count: usize) -> Vec<RowDescriptor> {
        let chord = self.spine.chord_at(&self.part_id, ref_tick);
        let chord_pcs: Vec<u8> = chord.map(ChordSpec::pitch_classes).unwrap_or_default();
        let chord_root = chord.map(|c| c.root.semitone());
        let scale_pcs: Vec<u8> = self
            .spine
            .key
            .map(|k| {
                k.mode
                    .intervals_semitones()
                    .iter()
                    .map(|iv| (k.root.semitone() + iv) % 12)
                    .collect()
            })
            .unwrap_or_default();

        let mut rows = Vec::with_capacity(row_count);
        match self.space {
            SketchCoordinateSpace::Chromatic => {
                let hi = if let Some((n_lo, n_hi)) = self.pitch_range_midi() {
                    let mid = (n_lo + n_hi) / 2;
                    let target_hi = (mid + row_count as i16 / 2).max(n_hi + 3);
                    target_hi.clamp((row_count as i16 - 1).max(0), 127)
                } else {
                    76i16 // E5 down
                };
                for i in 0..row_count {
                    let midi = (hi - i as i16).clamp(0, 127);
                    let pc = (midi.rem_euclid(12)) as u8;
                    let is_black = matches!(pc, 1 | 3 | 6 | 8 | 10);
                    rows.push(RowDescriptor {
                        row_index: midi,
                        label: format_midi_name(midi as f64),
                        midi_hint: midi as f64,
                        is_root: chord_root == Some(pc),
                        is_chord_tone: chord_pcs.contains(&pc),
                        is_scale_tone: scale_pcs.contains(&pc),
                        is_black_key: is_black,
                    });
                }
            }
            SketchCoordinateSpace::ScaleDegree => {
                let key = self.spine.key.unwrap_or(KeySignature {
                    root: muz_types::PitchClass::C,
                    mode: muz_types::KeyMode::Major,
                });
                let top_deg = row_count as i16 - 1;
                for i in 0..row_count {
                    let linear = top_deg - i as i16;
                    let deg = linear.rem_euclid(7);
                    let oct = 3 + linear.div_euclid(7) as i8;
                    let midi = key.degree_to_midi(deg, 0, oct);
                    let pc = (midi.round() as i32).rem_euclid(12) as u8;
                    rows.push(RowDescriptor {
                        row_index: linear,
                        label: format!("{} ({})", deg + 1, format_midi_name(midi)),
                        midi_hint: midi,
                        is_root: deg == 0,
                        is_chord_tone: chord_pcs.contains(&pc),
                        is_scale_tone: true,
                        is_black_key: false,
                    });
                }
            }
            SketchCoordinateSpace::ChordDegree => {
                let len = chord_pcs.len().max(1) as i16;
                let top_deg = row_count as i16 - 1;
                for i in 0..row_count {
                    let linear = top_deg - i as i16;
                    let deg = linear.rem_euclid(len);
                    let oct = 3 + linear.div_euclid(len) as i8;
                    let pc = chord_pcs.get(deg as usize).copied().unwrap_or(0);
                    let midi = ((oct as i32 + 1) * 12 + pc as i32) as f64;
                    let deg_lbl = format_chord_degree_mz(deg, 0, chord);
                    rows.push(RowDescriptor {
                        row_index: linear,
                        label: format!("{deg_lbl} ({})", format_midi_name(midi)),
                        midi_hint: midi,
                        is_root: deg == 0,
                        is_chord_tone: true,
                        is_scale_tone: scale_pcs.contains(&pc),
                        is_black_key: false,
                    });
                }
            }
        }
        rows
    }

    /// The exact `override` block applying this roll writes (see
    /// [`muz_score::render_score_override`]), or why it cannot be staged or written.
    pub fn try_preview_mz_override(&self) -> Result<String, String> {
        let op = self.to_score_override_op().map_err(|e| e.to_string())?;
        muz_score::render_score_override(&op, &self.spine).map_err(|e| e.to_string())
    }

    /// Preview text for the inspector rail: the block apply writes, or a `//` comment saying why
    /// this roll cannot be written.
    pub fn preview_mz_override(&self) -> String {
        match self.try_preview_mz_override() {
            Ok(text) => text.trim_end().to_owned(),
            Err(reason) => format!("// cannot write this edit: {reason}"),
        }
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod D_store_lens_sketch;

#[cfg(test)]
mod tests {
    use super::*;
    use muz_score::{PitchSpec, ToneAtom};
    use muz_types::{KeyMode, LocalTonalScope, Meter, PitchClass, SectionSpine, TempoCurve};
    use std::collections::BTreeMap;

    fn sample_spine() -> FormSpine {
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        let em7 = ChordSpec {
            symbol: "Em7".into(),
            root: PitchClass::E,
            intervals_semitones: vec![0, 3, 7, 10],
            bass: PitchClass::E,
        };
        let cmaj7 = ChordSpec {
            symbol: "Cmaj7".into(),
            root: PitchClass::C,
            intervals_semitones: vec![0, 4, 7, 11],
            bass: PitchClass::C,
        };
        let bm7 = ChordSpec {
            symbol: "Bm7".into(),
            root: PitchClass::B,
            intervals_semitones: vec![0, 3, 7, 10],
            bass: PitchClass::B,
        };
        let mut part_overrides = BTreeMap::new();
        part_overrides.insert(
            ("chorus#1".into(), "poly_synth".into()),
            LocalTonalScope {
                local_meter: Some(Meter { beats: 7, unit: 8 }),
                local_harmony: vec![(ScoreTick(0), Some(bm7))],
            },
        );
        FormSpine {
            key: Some(KeySignature {
                root: PitchClass::E,
                mode: KeyMode::Minor,
            }),
            sections: vec![SectionSpine {
                id: "chorus#1".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(bar * 4),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(124.0),
                harmony: vec![(ScoreTick(0), Some(em7)), (ScoreTick(bar), Some(cmaj7))],
                meter_changes: Vec::new(),
            }],
            part_overrides,
            section_keys: BTreeMap::new(),
            pickup_ticks: ScoreTick::ZERO,
            tail_s: None,
        }
    }

    #[test]
    fn resolves_all_three_coordinate_spaces_and_local_overrides() {
        let spine = sample_spine();
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;

        // Chromatic: E4 = 64
        let chrom = SketchNoteAtom {
            at: ScoreTick(0),
            dur: GridDivision::Quarter.ticks(),
            coordinate: 64,
            accidental_semitones: 0,
            octave: 4,
            velocity: 0.8,
            origin_hash: None,
        };
        assert_eq!(
            resolve_atom_midi(&chrom, SketchCoordinateSpace::Chromatic, "gtr", &spine).unwrap(),
            64.0
        );

        // ScaleDegree in E minor: degree 0 oct 4 = E4 (64), degree 2 oct 4 = G4 (67)
        let scale = SketchNoteAtom {
            at: ScoreTick(0),
            dur: GridDivision::Quarter.ticks(),
            coordinate: 2,
            accidental_semitones: 0,
            octave: 4,
            velocity: 0.8,
            origin_hash: None,
        };
        assert_eq!(
            resolve_atom_midi(&scale, SketchCoordinateSpace::ScaleDegree, "gtr", &spine).unwrap(),
            67.0
        );

        // ChordDegree on Em7 (bar 1) vs Cmaj7 (bar 2) vs local override Bm7
        let deg0_bar1 = SketchNoteAtom {
            at: ScoreTick(0),
            dur: GridDivision::Quarter.ticks(),
            coordinate: 0,
            accidental_semitones: 0,
            octave: 4,
            velocity: 0.85,
            origin_hash: None,
        };
        assert_eq!(
            resolve_atom_midi(
                &deg0_bar1,
                SketchCoordinateSpace::ChordDegree,
                "gtr",
                &spine
            )
            .unwrap(),
            64.0 // E4
        );
        assert_eq!(
            resolve_atom_midi(
                &deg0_bar1,
                SketchCoordinateSpace::ChordDegree,
                "poly_synth",
                &spine
            )
            .unwrap(),
            71.0 // B4 from local Bm7 override
        );

        let deg1_bar2 = SketchNoteAtom {
            at: ScoreTick(bar),
            dur: GridDivision::Quarter.ticks(),
            coordinate: 1,
            accidental_semitones: 0,
            octave: 4,
            velocity: 0.85,
            origin_hash: None,
        };
        assert_eq!(
            resolve_atom_midi(
                &deg1_bar2,
                SketchCoordinateSpace::ChordDegree,
                "gtr",
                &spine
            )
            .unwrap(),
            64.0 // E4 (major 3rd of Cmaj7)
        );
    }

    #[test]
    fn exact_quantization_at_960k_ppq_including_tuplets() {
        assert_eq!(GridDivision::Quarter.ticks(), ScoreTick(960_000));
        assert_eq!(GridDivision::Sixteenth.ticks(), ScoreTick(240_000));
        assert_eq!(GridDivision::TripletEighth.ticks(), ScoreTick(320_000));
        assert_eq!(GridDivision::TripletQuarter.ticks(), ScoreTick(640_000));

        // 3 triplet eighths == 1 quarter note with zero rounding error
        assert_eq!(GridDivision::TripletEighth.ticks().0 * 3, CANONICAL_PPQ);

        let origin = ScoreTick(960_000 * 4);
        let slightly_late = ScoreTick(origin.0 + 240_000 + 35_000);
        assert_eq!(
            GridDivision::Sixteenth.snap_tick(slightly_late, origin),
            ScoreTick(origin.0 + 240_000)
        );
        let slightly_early = ScoreTick(origin.0 + 480_000 - 40_000);
        assert_eq!(
            GridDivision::Sixteenth.snap_tick(slightly_early, origin),
            ScoreTick(origin.0 + 480_000)
        );
    }

    #[test]
    fn note_entry_drag_resize_velocity_space_switch_and_undo() {
        let spine = sample_spine();
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        let mut roll = SketchRoll::new(
            "gtr",
            OccurrencePath(vec!["chorus#1".into()]),
            TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(bar * 2),
            },
            spine,
            SketchCoordinateSpace::Chromatic,
        );

        let id1 = roll
            .add_note_midi(64.0, ScoreTick(10_000), ScoreTick(400_000), 0.75, true)
            .unwrap();
        assert_eq!(roll.notes[0].atom.at, ScoreTick(0));
        assert_eq!(roll.notes[0].atom.dur, ScoreTick(480_000)); // snapped to 2x 16th

        // Drag +2 sixteenth steps forward and +3 semitones up (E4 -> G4 = 67)
        roll.drag_note(id1, 480_000, 3, true).unwrap();
        assert_eq!(roll.notes[0].atom.at, ScoreTick(480_000));
        assert_eq!(roll.resolve_note_midi(&roll.notes[0]).unwrap(), 67.0);

        // Resize & velocity edit
        roll.resize_note(id1, ScoreTick(950_000), true).unwrap();
        assert_eq!(roll.notes[0].atom.dur, ScoreTick(960_000));
        roll.set_velocity(id1, 0.92).unwrap();
        assert!((roll.notes[0].atom.velocity - 0.92).abs() < 1e-6);

        // Switch Chromatic -> ChordDegree -> ScaleDegree -> Chromatic preserving MIDI pitch 67.0
        roll.switch_space(SketchCoordinateSpace::ChordDegree)
            .unwrap();
        assert_eq!(roll.resolve_note_midi(&roll.notes[0]).unwrap(), 67.0);
        assert_eq!(roll.note_label(&roll.notes[0]), "^3"); // G is minor 3rd of Em7

        roll.switch_space(SketchCoordinateSpace::ScaleDegree)
            .unwrap();
        assert_eq!(roll.resolve_note_midi(&roll.notes[0]).unwrap(), 67.0);
        assert_eq!(roll.note_label(&roll.notes[0]), "3");

        roll.switch_space(SketchCoordinateSpace::Chromatic).unwrap();
        assert_eq!(roll.resolve_note_midi(&roll.notes[0]).unwrap(), 67.0);

        // Undo returns to ScaleDegree
        assert!(roll.undo());
        assert_eq!(roll.space, SketchCoordinateSpace::ScaleDegree);
        assert!(roll.redo());
        assert_eq!(roll.space, SketchCoordinateSpace::Chromatic);
    }

    #[test]
    fn incoming_sustains_and_lossless_score_override_roundtrip() {
        let spine = sample_spine();
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        let part = PartScore {
            part_id: "gtr".into(),
            events: vec![
                // Starts in bar 1, crosses into bar 2
                ScoreEvent::Voicing {
                    voicing_id: DefId(1),
                    at: ScoreTick(bar - CANONICAL_PPQ),
                    dur: ScoreTick(CANONICAL_PPQ * 2),
                    tones: vec![ToneAtom {
                        id: DefId(10),
                        pitch: PitchSpec::Midi(64.0),
                        velocity: 0.8,
                        tie_from: None,
                    }],
                    gate: 1.0,
                },
                // Inside bar 2
                ScoreEvent::Voicing {
                    voicing_id: DefId(2),
                    at: ScoreTick(bar),
                    dur: ScoreTick(CANONICAL_PPQ),
                    tones: vec![ToneAtom {
                        id: DefId(11),
                        pitch: PitchSpec::ChordDegree {
                            degree: 0,
                            octave: 4,
                        },
                        velocity: 0.85,
                        tie_from: None,
                    }],
                    gate: 0.9,
                },
            ],
            syllables: Vec::new(),
        };

        let span = TickSpan {
            start: ScoreTick(bar),
            end: ScoreTick(bar * 2),
        };
        let mut roll = SketchRoll::from_part_score(
            &part,
            OccurrencePath(vec!["chorus#1".into()]),
            span,
            spine.clone(),
            SketchCoordinateSpace::ChordDegree,
        );
        assert_eq!(roll.incoming_sustains.len(), 1);
        assert_eq!(roll.incoming_sustains[0].tone_id, DefId(10));
        assert_eq!(roll.notes.len(), 1);
        assert!(roll.notes[0].atom.origin_hash.is_some());

        // ForbidCrossingSustains rejects export while incoming sustain exists
        assert_eq!(
            roll.to_score_override_op(),
            Err(SketchError::CrossingSustainsForbidden { count: 1 })
        );

        // ClipIncomingSustainsAtStart permits export and round-trips losslessly
        roll.boundary_policy = BoundaryPolicy::ClipIncomingSustainsAtStart;
        let op = roll.to_score_override_op().unwrap();
        let restored = SketchRoll::from_score_override_op(&op, spine.clone());
        let op2 = restored.to_score_override_op().unwrap();
        assert_eq!(op, op2);

        // AssetMidiTake and AssetAudioTake require asset_rel_path
        roll.mode = ScoreOverrideMode::AssetMidiTake;
        assert_eq!(
            roll.to_score_override_op(),
            Err(SketchError::MissingAssetPath(
                ScoreOverrideMode::AssetMidiTake
            ))
        );
        // With a path, takes are still refused: the language cannot bind a take to a part.
        roll.asset_rel_path = Some("takes/gtr_chorus_01.mid".into());
        assert_eq!(
            roll.to_score_override_op(),
            Err(SketchError::AssetTakeUnsupported(
                ScoreOverrideMode::AssetMidiTake
            ))
        );
        roll.mode = ScoreOverrideMode::AssetAudioTake;
        assert_eq!(
            roll.to_score_override_op(),
            Err(SketchError::AssetTakeUnsupported(
                ScoreOverrideMode::AssetAudioTake
            ))
        );
        assert!(
            roll.preview_mz_override()
                .starts_with("// cannot write this edit")
        );
        let _ = spine;
    }

    #[test]
    fn preview_mz_override_renders_clean_syntax() {
        let spine = sample_spine();
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        let mut roll = SketchRoll::new(
            "gtr_rhythm",
            OccurrencePath(vec!["chorus#1".into()]),
            TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(bar * 2),
            },
            spine,
            SketchCoordinateSpace::ChordDegree,
        );
        roll.add_note_midi(64.0, ScoreTick(0), ScoreTick(CANONICAL_PPQ), 0.8, true)
            .unwrap();
        let preview = roll.preview_mz_override();
        assert_eq!(
            preview,
            "override chorus#1 / gtr_rhythm [bars 1..3] {\n  score {\n    | ^1_4:q r:h. |\n    | r:w |\n  }\n}"
        );
    }

    #[test]
    fn chromatic_rows_fit_low_bass_part_without_collapsing() {
        let spine = sample_spine();
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        let mut roll = SketchRoll::new(
            "bass",
            OccurrencePath(vec!["chorus#1".into()]),
            TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(bar * 2),
            },
            spine,
            SketchCoordinateSpace::Chromatic,
        );
        // E1 (28), G1 (31), B1 (35), E2 (40)
        for (i, midi) in [28.0, 31.0, 35.0, 40.0].into_iter().enumerate() {
            roll.add_note_midi(
                midi,
                ScoreTick(i as i64 * CANONICAL_PPQ),
                ScoreTick(CANONICAL_PPQ),
                0.85,
                true,
            )
            .unwrap();
        }
        let rows = roll.describe_chromatic_rows_fitted(ScoreTick(0), 3, 12);
        // Must cover [25..=43] -> 19 semitones, highest first
        assert_eq!(rows.first().unwrap().row_index, 43);
        assert_eq!(rows.last().unwrap().row_index, 25);
        assert_eq!(rows.len(), 19);
        // Every note sits on its exact MIDI row (zero collapsing!)
        for note in &roll.notes {
            let m = roll.resolve_note_midi(note).unwrap().round() as i16;
            assert!(
                rows.iter().any(|r| r.row_index == m),
                "missing exact chromatic row for MIDI {m}"
            );
        }
        // Chord root (E) is annotated cleanly without removing non-chord rows
        let e1 = rows.iter().find(|r| r.row_index == 28).unwrap();
        assert!(e1.is_root && e1.is_chord_tone);
        assert_eq!(
            roll.chord_tone_label_for_midi(ScoreTick(0), 28).as_deref(),
            Some("root")
        );
        assert_eq!(
            roll.chord_tone_label_for_midi(ScoreTick(0), 31).as_deref(),
            Some("3rd")
        );
        assert_eq!(
            roll.chord_tone_label_for_midi(ScoreTick(0), 35).as_deref(),
            Some("5th")
        );
    }

    #[test]
    fn median_midi_centers_on_note_density_despite_high_outlier() {
        let spine = sample_spine();
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        let mut roll = SketchRoll::new(
            "cello",
            OccurrencePath(vec!["chorus#1".into()]),
            TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(bar * 4),
            },
            spine,
            SketchCoordinateSpace::Chromatic,
        );
        for (i, midi) in [48.0, 50.0, 52.0, 50.0, 76.0].into_iter().enumerate() {
            roll.add_note_midi(
                midi,
                ScoreTick(i as i64 * CANONICAL_PPQ),
                ScoreTick(CANONICAL_PPQ),
                0.8,
                true,
            )
            .unwrap();
        }
        assert_eq!(roll.median_midi(), Some(50.0));
    }
}
