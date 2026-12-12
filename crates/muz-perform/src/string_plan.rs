//! Deterministic phrase-bounded string performance planner.
//!
//! Runs after local `PerformProgram` modifiers (`MAX_RADIUS = 8`) and voice
//! allocation, before gesture lowering, when a part targets
//! `synth.string_instrument`.
//!
//! Responsibilities:
//! 1. Parse `TonePerformanceMeta.articulation` token strings (e.g.
//!    `"spiccato+down+sul_g+harm(2)"`) into typed [`StringTechnique`] values.
//! 2. Solve ergonomic assignments over the physically occupied strings, honoring
//!    the written constraints on each note.
//! 3. Plan `BowSpan` IDs across slurred/tied groups (`TieFrom`) and alternate
//!    `Down`/`Up` bow directions across detached strokes, honoring explicit
//!    `@down`/`@up`/`@retake` overrides and mid-hold bow reversals (`d3~ d3@up`).
//! 4. Lower measured bow turns on the score clock and vibrato on the owning tone.

use crate::{PerformWarning, PerformedPart, PerformedTone, TempoMap};
use muz_score::{PartPerformanceData, PerformModifier, TonePerformanceMeta};
use muz_types::devices::param::synth_string_instrument as p;
use muz_types::{
    BowDirection, CANONICAL_PPQ, DefId, DeviceInstanceSpec, FormSpine, GestureKind, ParamIdx,
    PitchClass, ScoreTick, Seconds, StringConstraint, StringContactZone, StringHarmonic,
    StringLaneTarget, StringMuteState, StringStroke, StringTechnique, StringVibratoMode,
};
use std::collections::BTreeMap;

/// Calibrated orchestral string family for physical string-layout planning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StringFamilyId {
    Violin = 0,
    Viola = 1,
    Cello = 2,
    Contrabass = 3,
}

impl StringFamilyId {
    pub fn from_param(value: f32) -> Self {
        match (value.round() as i32).clamp(0, 3) {
            0 => Self::Violin,
            1 => Self::Viola,
            2 => Self::Cello,
            _ => Self::Contrabass,
        }
    }

    /// Physical open-string MIDI pitches from lowest string (`0`) to highest.
    pub fn open_strings(self, low_extension: bool) -> &'static [u8] {
        match self {
            Self::Violin => &[55, 62, 69, 76], // G3, D4, A4, E5
            Self::Viola => &[48, 55, 62, 69],  // C3, G3, D4, A4
            Self::Cello => &[36, 43, 50, 57],  // C2, G2, D3, A3
            Self::Contrabass if low_extension => &[24, 28, 33, 38, 43], // C1, E1, A1, D2, G2
            Self::Contrabass => &[28, 33, 38, 43], // E1, A1, D2, G2
        }
    }

    /// Pitch-class names for each open string from lowest to highest (`sul_*`).
    pub fn string_pitch_classes(self, low_extension: bool) -> &'static [u8] {
        match self {
            Self::Violin => &[7, 2, 9, 4],                         // G, D, A, E
            Self::Viola => &[0, 7, 2, 9],                          // C, G, D, A
            Self::Cello => &[0, 7, 2, 9],                          // C, G, D, A
            Self::Contrabass if low_extension => &[0, 4, 9, 2, 7], // C, E, A, D, G
            Self::Contrabass => &[4, 9, 2, 7],                     // E, A, D, G
        }
    }

    /// Comfortable maximum semitones above open string on this family.
    pub fn max_reach_semitones(self) -> f64 {
        match self {
            Self::Violin => 31.0,
            Self::Viola => 28.0,
            Self::Cello => 30.0,
            Self::Contrabass => 26.0,
        }
    }
}

/// Target instrument configuration passed from the track/device graph into the
/// phrase-bounded string planner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StringPlanTarget {
    pub family: StringFamilyId,
    pub players: u16,
    pub low_extension: bool,
}

impl Default for StringPlanTarget {
    fn default() -> Self {
        Self {
            family: StringFamilyId::Violin,
            players: 1,
            low_extension: false,
        }
    }
}

/// Extracts a [`StringPlanTarget`] when `device` is a `synth.string_instrument`.
pub fn string_target_for_device(device: &DeviceInstanceSpec) -> Option<StringPlanTarget> {
    if device.spec.type_id != p::TYPE_ID {
        return None;
    }
    let param = |idx: usize, default: f32| {
        device
            .param_values
            .iter()
            .find(|(i, _)| i.0 as usize == idx)
            .map_or(default, |(_, v)| *v)
    };
    let family = StringFamilyId::from_param(param(p::FAMILY, 0.0));
    let players = (param(p::PLAYERS, 1.0).round() as i32).clamp(1, 16) as u16;
    Some(StringPlanTarget {
        family,
        players,
        low_extension: family == StringFamilyId::Contrabass,
    })
}

/// Planned realization of one tone, for inspection and tests.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PlannedStringNote {
    pub tone_id: DefId,
    pub string_idx: u8,
    pub hand_position: f64,
    pub bow_dir: BowDirection,
    pub bow_span_id: u32,
    pub technique: StringTechnique,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct StringPlanReport {
    pub notes: Vec<PlannedStringNote>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChordConstraint {
    OccupiedStrings,
    AdjacentStrings,
    TwoBowedNotes,
    Stroke,
    Direction,
    Contact,
    Rhythm,
    MeasuredTurn,
}

impl ChordConstraint {
    pub fn explanation(self) -> &'static str {
        match self {
            Self::OccupiedStrings => "every string is already occupied",
            Self::AdjacentStrings => "the bow needs two distinct adjacent strings",
            Self::TwoBowedNotes => "one bow can sustain at most two notes at once",
            Self::Stroke => "the strokes cannot share one bow",
            Self::Direction => "the notes request conflicting bow directions",
            Self::Contact => "the notes request different bow contact points",
            Self::Rhythm => "the tremolo rhythms require different bow turns",
            Self::MeasuredTurn => {
                "the requested bow direction conflicts with a measured tremolo already in progress"
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChordConflict {
    pub notes: Vec<(DefId, f64)>,
    pub at: Seconds,
    pub section_bar: Option<(String, u32)>,
    pub constraint: ChordConstraint,
}

struct WrittenPart<'a> {
    spine: &'a FormSpine,
    id: &'a str,
}

impl WrittenPart<'_> {
    fn conflict(
        &self,
        others: impl Iterator<Item = (DefId, f64)>,
        tone: &PerformedTone,
        constraint: ChordConstraint,
    ) -> StringPlanRejection {
        let tick = tone.tick_span.start;
        let section_bar = self.spine.section_at(tick).and_then(|section| {
            let (bar, _) = self.spine.bar_at(self.id, tick)?;
            Some((section.id.clone(), bar))
        });
        StringPlanRejection::ImpossibleChord(Box::new(ChordConflict {
            notes: others
                .chain(std::iter::once((tone.tone_id, tone.pitch_midi)))
                .collect(),
            at: tone.onset,
            section_bar,
            constraint,
        }))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum StringPlanRejection {
    ImpossibleConstraint {
        tone_id: DefId,
        pitch_midi: f64,
        constraint: StringConstraint,
        harmonic: StringHarmonic,
    },
    UnavailableString {
        tone_id: DefId,
        pitch_class: PitchClass,
        family: StringFamilyId,
    },
    ImpossibleChord(Box<ChordConflict>),
    InvalidMeasuredSubdivision {
        tone_id: DefId,
        value: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum StringPlanWarning {
    BowBudget {
        budget_s: f64,
    },
    ComfortableReach {
        string_idx: u8,
        position: f64,
        max_reach: f64,
    },
}

/// Parsed articulation payload from a `+`-joined `TonePerformanceMeta.articulation` string.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedStringArticulation {
    pub technique: StringTechnique,
    pub mute_grams: Option<f32>,
    pub measured_subdivision: Option<u8>,
    invalid_subdivision: Option<String>,
    pub unavailable_string: Option<PitchClass>,
}

/// Parses a `+`-joined articulation string (e.g. `"spiccato+down+sul_g+harm(2)"`)
/// into a typed [`StringTechnique`], resolving `@sul_*` against the target family.
pub fn parse_string_technique(
    raw: &str,
    family: StringFamilyId,
    low_extension: bool,
) -> ParsedStringArticulation {
    let mut out = ParsedStringArticulation::default();
    let pcs = family.string_pitch_classes(low_extension);

    let find_string_pc =
        |pc: u8| -> Option<u8> { pcs.iter().position(|&c| c == pc).map(|i| i as u8) };

    for tok in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = tok.to_ascii_lowercase();
        let (base, arg) = match lower.find('(') {
            Some(i) if lower.ends_with(')') => {
                (&lower[..i], Some(lower[i + 1..lower.len() - 1].trim()))
            }
            _ => (lower.as_str(), None),
        };
        match base {
            // Strokes
            "legato" | "slur" => out.technique.stroke = Some(StringStroke::Legato),
            "detache" => out.technique.stroke = Some(StringStroke::Detache),
            "martele" => out.technique.stroke = Some(StringStroke::Martele),
            "marcato" | "accent" => out.technique.stroke = Some(StringStroke::Marcato),
            "staccato" | "stacc" => out.technique.stroke = Some(StringStroke::Staccato),
            "spiccato" | "spicc" => out.technique.stroke = Some(StringStroke::Spiccato),
            "sautille" => out.technique.stroke = Some(StringStroke::Sautille),
            "ricochet" => {
                let n = arg
                    .and_then(|a| a.parse::<u8>().ok())
                    .unwrap_or(3)
                    .clamp(2, 8);
                out.technique.stroke = Some(StringStroke::Ricochet(n));
            }
            "loure" | "portato" | "tenuto" => out.technique.stroke = Some(StringStroke::Loure),
            "tremolo" => {
                out.measured_subdivision = None;
                out.invalid_subdivision = None;
                let stroke = match arg.filter(|a| !a.is_empty()) {
                    None => StringStroke::TremoloUnmeasured,
                    Some(a) => match a.parse::<u8>() {
                        Ok(0) => StringStroke::TremoloUnmeasured,
                        Ok(n @ 1..=64) => {
                            out.measured_subdivision = Some(n);
                            StringStroke::TremoloMeasured
                        }
                        _ => {
                            out.invalid_subdivision = Some(a.into());
                            StringStroke::TremoloMeasured
                        }
                    },
                };
                out.technique.stroke = Some(stroke);
            }
            "col_legno" | "clb" => out.technique.stroke = Some(StringStroke::ColLegnoBattuto),
            "clt" => out.technique.stroke = Some(StringStroke::ColLegnoTratto),
            "pizz" | "pizzicato" => out.technique.stroke = Some(StringStroke::Pizzicato),
            "snap" | "snap_pizz" | "bartok" => {
                out.technique.stroke = Some(StringStroke::SnapPizzicato);
            }
            "lh_pizz" => out.technique.stroke = Some(StringStroke::LeftHandPizzicato),

            // Bow direction
            "down" | "down_bow" => out.technique.bow_dir = BowDirection::Down,
            "up" | "up_bow" => out.technique.bow_dir = BowDirection::Up,
            "retake" => out.technique.bow_dir = BowDirection::Retake,

            // Contact zone
            "ord" | "ordinario" | "nat" => {
                out.technique.contact_zone = StringContactZone::Ordinario;
            }
            "pont" | "sul_pont" | "ponticello" | "sul_ponticello" => {
                out.technique.contact_zone = StringContactZone::SulPonticello;
            }
            "tasto" | "sul_tasto" => {
                out.technique.contact_zone = StringContactZone::SulTasto;
            }
            "flautando" => out.technique.contact_zone = StringContactZone::Flautando,

            // String constraints
            "open" | "stopped" => {
                out.technique.string_constraint = if base == "open" {
                    StringConstraint::Open
                } else {
                    StringConstraint::Stopped
                };
                out.unavailable_string = None;
            }
            "sul_c" | "sul_g" | "sul_d" | "sul_a" | "sul_e" => {
                let pc = match base {
                    "sul_c" => PitchClass::C,
                    "sul_g" => PitchClass::G,
                    "sul_d" => PitchClass::D,
                    "sul_a" => PitchClass::A,
                    _ => PitchClass::E,
                };
                let string = find_string_pc(pc.semitone());
                out.technique.string_constraint =
                    string.map_or(StringConstraint::Auto, StringConstraint::Required);
                out.unavailable_string = string.is_none().then_some(pc);
            }

            // Harmonics
            "harm" | "harmonic" => {
                out.technique.harmonic = match arg {
                    None => StringHarmonic::Natural(2),
                    Some(a) => {
                        if let Some(st) = a
                            .strip_suffix("st")
                            .and_then(|n| n.trim().parse::<u8>().ok())
                        {
                            StringHarmonic::Artificial(st.clamp(3, 7))
                        } else if let Some(rest) = a.strip_prefix("artificial,") {
                            let iv = rest.trim().parse::<u8>().unwrap_or(5).clamp(3, 7);
                            StringHarmonic::Artificial(iv)
                        } else if let Ok(n) = a.parse::<u8>() {
                            StringHarmonic::Natural(n.clamp(2, 8))
                        } else {
                            StringHarmonic::Natural(2)
                        }
                    }
                };
            }

            // Vibrato
            "non_vib" | "senza_vib" => out.technique.vibrato_mode = StringVibratoMode::Senza,
            "molto_vib" => out.technique.vibrato_mode = StringVibratoMode::Molto,
            "vib" => out.technique.vibrato_mode = StringVibratoMode::Auto,

            // Mute
            "sordino" | "con_sordino" => {
                out.technique.mute = StringMuteState::On;
                if let Some(g) = arg
                    .and_then(|a| a.parse::<f32>().ok())
                    .filter(|g| g.is_finite() && *g > 0.0)
                {
                    out.mute_grams = Some(g.clamp(0.0, 15.0));
                }
            }
            "senza_sordino" | "senza_sord" => {
                out.technique.mute = StringMuteState::Off;
            }
            _ => {}
        }
    }
    if out.technique.stroke != Some(StringStroke::TremoloMeasured) {
        out.measured_subdivision = None;
        out.invalid_subdivision = None;
    }
    out
}

/// Rest gap after which the previous hand position no longer affects the next attack.
const PHRASE_BREAK_S: f64 = 0.35;
/// Nominal finite bow duration in seconds at mf before a forced bow reversal note.
const MAX_BOW_SECONDS: f64 = 4.5;

#[derive(Clone, Copy)]
struct Candidate {
    string: u8,
    position: f64,
    cost: f64,
}

fn candidate(
    fundamental: f64,
    string: u8,
    open: u8,
    max_reach: f64,
    tech: StringTechnique,
) -> Option<Candidate> {
    let pos = fundamental - f64::from(open);
    let natural = matches!(tech.harmonic, StringHarmonic::Natural(_));
    let is_open = pos.abs() <= if natural { 0.45 } else { 0.0001 };
    if (natural && !is_open) || (!natural && pos < -0.0001) {
        return None;
    }
    let position = if natural { 0.0 } else { pos.max(0.0) };
    let unary = if position > max_reach {
        200.0 + (position - max_reach) * 20.0
    } else if position <= 7.0 {
        position * 0.08
    } else if position <= 14.0 {
        0.56 + (position - 7.0) * 0.25
    } else {
        2.31 + (position - 14.0) * 0.65
    };
    let bias = match tech.string_constraint {
        StringConstraint::Required(req) if req != string => return None,
        StringConstraint::Open if !is_open => return None,
        StringConstraint::Stopped if is_open => return None,
        StringConstraint::Open => -2.0,
        StringConstraint::Prefer(pref) if pref != string => 6.0,
        StringConstraint::Auto if is_open && string > 0 => 0.35,
        _ => 0.0,
    };
    Some(Candidate {
        string,
        position,
        cost: unary + bias,
    })
}

fn share_bow(stroke: Option<StringStroke>) -> bool {
    matches!(
        stroke,
        None | Some(
            StringStroke::Legato
                | StringStroke::Detache
                | StringStroke::Martele
                | StringStroke::Marcato
                | StringStroke::Loure
                | StringStroke::TremoloMeasured
                | StringStroke::TremoloUnmeasured
        )
    )
}

fn is_left_pizz(stroke: Option<StringStroke>) -> bool {
    stroke == Some(StringStroke::LeftHandPizzicato)
}

const MAX_STRINGS: usize = 5;
const WHOLE_NOTE_TICKS: i64 = CANONICAL_PPQ * 4;

#[derive(Clone, Copy)]
struct MeasuredGrid {
    subdivision: i64,
    start: ScoreTick,
    offset_s: f64,
}

impl MeasuredGrid {
    fn new(tempo: &TempoMap, at: Seconds, subdivision: u8) -> Self {
        let start = tempo.seconds_to_tick(at);
        Self {
            subdivision: i64::from(subdivision),
            start,
            offset_s: at.0 - tempo.seconds_at_tick(start).0,
        }
    }

    fn agrees(self, other: Self) -> bool {
        self.subdivision == other.subdivision
            && ((self.start.0 - other.start.0) * self.subdivision) % WHOLE_NOTE_TICKS == 0
            && (self.offset_s - other.offset_s).abs() <= 1e-12
    }

    fn turn_at(self, tempo: &TempoMap, turn: i64) -> Seconds {
        // Round each score position independently instead of accumulating
        // rounding error for subdivisions that don't divide the canonical ticks.
        let ticks = (turn * WHOLE_NOTE_TICKS + self.subdivision / 2) / self.subdivision;
        Seconds(tempo.seconds_at_tick(ScoreTick(self.start.0 + ticks)).0 + self.offset_s)
    }

    /// Turns through `at` when including the boundary; otherwise strictly before it.
    fn turns(self, tempo: &TempoMap, at: Seconds, inclusive: bool) -> i64 {
        let tick = tempo.seconds_to_tick(Seconds(at.0 - self.offset_s));
        let mut n = ((tick.0 - self.start.0) * self.subdivision / WHOLE_NOTE_TICKS).max(0);
        let before = |n| {
            let turn = self.turn_at(tempo, n).0;
            turn < at.0 || (inclusive && turn == at.0)
        };
        while n > 0 && !before(n) {
            n -= 1;
        }
        while before(n + 1) {
            n += 1;
        }
        n
    }
}

#[derive(Clone, Copy)]
struct MeasuredPhase {
    grid: MeasuredGrid,
    start_dir: BowDirection,
    end: Seconds,
    owner: DefId,
}

impl MeasuredPhase {
    fn direction(self, turn: i64) -> BowDirection {
        if turn % 2 == 0 {
            self.start_dir
        } else {
            opposite(self.start_dir)
        }
    }

    fn direction_at(self, tempo: &TempoMap, at: Seconds) -> BowDirection {
        let held = at.0 < self.end.0;
        self.direction(
            self.grid
                .turns(tempo, if held { at } else { self.end }, held),
        )
    }

    fn emit(self, tempo: &TempoMap, from: i64, gestures: &mut Vec<(Seconds, GestureKind)>) {
        for turn in from.. {
            let at = self.grid.turn_at(tempo, turn);
            if at.0 >= self.end.0 {
                break;
            }
            gestures.push((
                at,
                GestureKind::StringBowTurn {
                    tone_id: self.owner,
                    direction: self.direction(turn),
                },
            ));
        }
    }
}

#[derive(Clone, Copy)]
struct Lifetime {
    end: Seconds,
    successor: Option<usize>,
    predecessor: Option<usize>,
}

// A glide replaces its predecessor even if the written gate has not ended.
fn lifetimes(performed: &PerformedPart) -> Vec<Lifetime> {
    let mut lifetimes: Vec<_> = performed
        .tones
        .iter()
        .map(|tone| Lifetime {
            end: tone.release,
            successor: None,
            predecessor: None,
        })
        .collect();
    let by_tone: BTreeMap<_, _> = performed
        .tones
        .iter()
        .enumerate()
        .map(|(i, t)| (t.tone_id, i))
        .collect();
    for (i, (tone, &(_, glide))) in performed
        .tones
        .iter()
        .zip(&performed.allocations)
        .enumerate()
    {
        if glide
            && let Some(tie) = tone.tie_from
            && let Some(&prev) = by_tone.get(&tie.prev_tone)
        {
            lifetimes[prev].end = tone.onset;
            lifetimes[prev].successor = Some(i);
            lifetimes[i].predecessor = Some(prev);
        }
    }
    lifetimes
}

fn opposite(dir: BowDirection) -> BowDirection {
    match dir {
        BowDirection::Down | BowDirection::Retake => BowDirection::Up,
        BowDirection::Up | BowDirection::Auto => BowDirection::Down,
    }
}

/// Every frontier state fixes the string of *every* occupied tone. Equivalent
/// frontiers retain only their cheapest path, so long drones do not require
/// splitting the phrase or forgetting an earlier assignment.
fn solve_strings(
    part: &WrittenPart<'_>,
    tones: &[PerformedTone],
    parsed: &[ParsedStringArticulation],
    target: StringPlanTarget,
    lifetimes: &[Lifetime],
    tempo: Option<&TempoMap>,
) -> Result<Vec<Candidate>, StringPlanRejection> {
    #[derive(Clone, Copy)]
    struct State {
        strings: [u8; MAX_STRINGS],
        previous: usize,
        pose: Candidate,
        cost: f64,
    }

    if tones.is_empty() {
        return Ok(Vec::new());
    }
    let open = target.family.open_strings(target.low_extension);
    let max_reach = target.family.max_reach_semitones();

    let initial = State {
        strings: [0; MAX_STRINGS],
        previous: 0,
        pose: Candidate {
            string: 0,
            position: 0.0,
            cost: 0.0,
        },
        cost: 0.0,
    };
    let mut history = Vec::with_capacity(tones.len());
    history.push(initial);
    let mut previous = 0..1;
    let mut occupied: Vec<usize> = Vec::with_capacity(open.len());
    let measured_grid = |i: usize| {
        parsed[i]
            .measured_subdivision
            .map(|n| MeasuredGrid::new(tempo.unwrap(), tones[i].onset, n))
    };
    for (i, tone) in tones.iter().enumerate() {
        let p = &parsed[i];
        let tech = p.technique;
        let fundamental = tone.pitch_midi - 12.0 * f64::from(tech.harmonic.partial()).log2();
        if let Some(pitch_class) = p.unavailable_string {
            return Err(StringPlanRejection::UnavailableString {
                tone_id: tone.tone_id,
                pitch_class,
                family: target.family,
            });
        }
        if let Some(value) = &p.invalid_subdivision {
            return Err(StringPlanRejection::InvalidMeasuredSubdivision {
                tone_id: tone.tone_id,
                value: value.clone(),
            });
        }
        let candidates: [Option<Candidate>; MAX_STRINGS] = std::array::from_fn(|s| {
            candidate(fundamental, s as u8, *open.get(s)?, max_reach, tech)
        });
        if candidates.iter().all(Option::is_none) {
            return Err(StringPlanRejection::ImpossibleConstraint {
                tone_id: tone.tone_id,
                pitch_midi: tone.pitch_midi,
                constraint: tech.string_constraint,
                harmonic: tech.harmonic,
            });
        }

        // A glide replaces its predecessor at the onset, even if another
        // voice at that same instant happens to come first in score order.
        let mut retained = [0; MAX_STRINGS];
        let mut count = 0;
        for (s, &k) in occupied.iter().enumerate() {
            let prev = &tones[k];
            let survives = lifetimes[k].successor.map_or_else(
                || lifetimes[k].end.0 > tone.onset.0 || prev.onset == tone.onset,
                |next| tones[next].onset.0 > tone.onset.0,
            );
            if target.players == 1 && survives {
                retained[count] = s;
                count += 1;
            }
        }
        let reject_chord = |constraint| {
            part.conflict(
                retained[..count].iter().map(|&s| {
                    let old = &tones[occupied[s]];
                    (old.tone_id, old.pitch_midi)
                }),
                tone,
                constraint,
            )
        };
        if count == open.len() {
            return Err(reject_chord(ChordConstraint::OccupiedStrings));
        }
        let bowed = retained[..count]
            .iter()
            .filter(|&&s| !is_left_pizz(parsed[occupied[s]].technique.stroke))
            .count();
        let shares_hair =
            |old: usize| !is_left_pizz(tech.stroke) && !is_left_pizz(parsed[old].technique.stroke);
        for old in retained[..count]
            .iter()
            .map(|&s| occupied[s])
            .filter(|&k| shares_hair(k))
        {
            let old_tech = parsed[old].technique;
            let simultaneous = tones[old].onset == tone.onset;
            let dir_matches = if simultaneous {
                !matches!(
                    (old_tech.bow_dir, tech.bow_dir),
                    (BowDirection::Down | BowDirection::Retake, BowDirection::Up)
                        | (BowDirection::Up, BowDirection::Down | BowDirection::Retake)
                )
            } else {
                tech.bow_dir != BowDirection::Retake
            };
            let contacts_match = old_tech.contact_zone == StringContactZone::Auto
                || tech.contact_zone == StringContactZone::Auto
                || old_tech.contact_zone == tech.contact_zone;
            let rhythm_matches = match (measured_grid(old), measured_grid(i)) {
                (Some(a), Some(b)) => a.agrees(b),
                (Some(_), None) => tech.stroke != Some(StringStroke::TremoloUnmeasured),
                (None, Some(_)) => old_tech.stroke != Some(StringStroke::TremoloUnmeasured),
                (None, None) => true,
            };
            let constraint = if bowed >= 2 {
                ChordConstraint::TwoBowedNotes
            } else if !share_bow(old_tech.stroke) || !share_bow(tech.stroke) {
                ChordConstraint::Stroke
            } else if !dir_matches {
                ChordConstraint::Direction
            } else if !rhythm_matches {
                ChordConstraint::Rhythm
            } else if !contacts_match {
                ChordConstraint::Contact
            } else {
                continue;
            };
            return Err(reject_chord(constraint));
        }
        let compatible = |old: usize, old_string: u8, new_string: u8| {
            old_string != new_string && (!shares_hair(old) || old_string.abs_diff(new_string) == 1)
        };

        let mut next = BTreeMap::<[u8; MAX_STRINGS], State>::new();
        for prev_idx in previous.clone() {
            let prev = &history[prev_idx];
            let mut strings = [0; MAX_STRINGS];
            for (j, &s) in retained[..count].iter().enumerate() {
                strings[j] = prev.strings[s];
            }
            for &c in candidates.iter().flatten() {
                if !retained[..count]
                    .iter()
                    .all(|&s| compatible(occupied[s], prev.strings[s], c.string))
                {
                    continue;
                }
                let mut cost = prev.cost + c.cost;
                if i > 0 && count == 0 && tone.onset.0 - lifetimes[i - 1].end.0 <= PHRASE_BREAK_S {
                    let cross = f64::from(c.string.abs_diff(prev.pose.string));
                    cost += cross * 0.65
                        + (prev.pose.position - c.position).abs() * 0.45
                        + (cross - 1.0).max(0.0) * 1.2;
                }
                if c.string == prev.pose.string
                    && i > 0
                    && lifetimes[i].predecessor == Some(i - 1)
                    && tone.pitch_midi != tones[i - 1].pitch_midi
                {
                    cost -= 0.35;
                }
                strings[count] = c.string;
                let state = State {
                    strings,
                    pose: c,
                    previous: prev_idx,
                    cost,
                };
                let cheapest = next.entry(strings).or_insert(state);
                if cost < cheapest.cost {
                    *cheapest = state;
                }
            }
        }
        if next.is_empty() {
            return Err(reject_chord(ChordConstraint::AdjacentStrings));
        }
        for (j, &s) in retained[..count].iter().enumerate() {
            occupied[j] = occupied[s];
        }
        occupied.truncate(count);
        occupied.push(i);
        let start = history.len();
        history.extend(next.into_values());
        previous = start..history.len();
    }

    let mut state = previous
        .min_by(|&a, &b| history[a].cost.total_cmp(&history[b].cost))
        .unwrap();
    let mut assignment = Vec::with_capacity(tones.len());
    for _ in tones {
        let chosen = &history[state];
        assignment.push(chosen.pose);
        state = chosen.previous;
    }
    assignment.reverse();
    Ok(assignment)
}

fn is_plucked(stroke: Option<StringStroke>) -> bool {
    matches!(
        stroke,
        Some(
            StringStroke::Pizzicato | StringStroke::SnapPizzicato | StringStroke::LeftHandPizzicato
        )
    )
}

/// A rolling bow can keep the last two stops sounding. Restrict this to
/// explicit strums of one written chord. Independent lines, ties and
/// simultaneous attacks must still satisfy the normal occupancy checks.
pub(crate) fn roll_stops(
    tones: &mut [PerformedTone],
    meta: &BTreeMap<DefId, TonePerformanceMeta>,
    strummed: &std::collections::BTreeSet<DefId>,
    target: StringPlanTarget,
) {
    let tied: std::collections::BTreeSet<_> = tones
        .iter()
        .filter_map(|t| t.tie_from.map(|tie| tie.prev_tone))
        .collect();
    let mut groups = BTreeMap::<DefId, Vec<usize>>::new();
    for (i, tone) in tones.iter().enumerate() {
        if strummed.contains(&tone.tone_id) {
            groups.entry(tone.voicing_id).or_default().push(i);
        }
    }
    for indices in groups.values().filter(|g| g.len() > 2) {
        if indices.iter().any(|&i| {
            let t = &tones[i];
            let raw = meta
                .get(&t.tone_id)
                .and_then(|m| m.articulation.as_deref())
                .unwrap_or("");
            let tech = parse_string_technique(raw, target.family, target.low_extension).technique;
            t.tie_from.is_some() || tied.contains(&t.tone_id) || !share_bow(tech.stroke)
        }) || indices
            .windows(2)
            .any(|w| tones[w[0]].onset.0 >= tones[w[1]].onset.0)
        {
            continue;
        }
        for window in indices.windows(3) {
            let next = tones[window[2]].onset.0;
            let release = &mut tones[window[0]].release.0;
            *release = release.min(next);
        }
    }
}

/// Assigns physical strings and writes the authored tone's instrument gestures.
pub fn plan_string_performance(
    part_id: &str,
    performed: &mut PerformedPart,
    perf: Option<&PartPerformanceData>,
    target: StringPlanTarget,
    spine: &FormSpine,
) -> Result<StringPlanReport, StringPlanRejection> {
    let mut report = StringPlanReport::default();

    // 1. Parse per-tone articulation strings.
    let parsed: Vec<ParsedStringArticulation> = performed
        .tones
        .iter()
        .map(|t| {
            let raw = performed
                .tone_meta
                .get(&t.tone_id)
                .and_then(|m| m.articulation.as_deref())
                .unwrap_or("");
            parse_string_technique(raw, target.family, target.low_extension)
        })
        .collect();

    let lifetimes = lifetimes(performed);
    let tempo = parsed
        .iter()
        .any(|p| p.measured_subdivision.is_some())
        .then(|| TempoMap::new(spine));
    let part = WrittenPart { spine, id: part_id };
    let assignment = solve_strings(
        &part,
        &performed.tones,
        &parsed,
        target,
        &lifetimes,
        tempo.as_ref(),
    )?;
    let gestures = &mut performed.extra_gestures;
    let warnings = &mut performed.warnings;
    let initial_gestures = gestures.len();
    let initial_warnings = warnings.len();
    let max_reach = target.family.max_reach_semitones();
    let mut bowed_until: f64 = 0.0;
    let mut measured_phase: Option<MeasuredPhase> = None;
    let mut current_bow_dir = BowDirection::Down;
    let mut current_span_id = 0u32;
    let mut next_span_id = 1;
    let mut span_elapsed_s = 0.0f64;
    let mut last_bowed_voicing: Option<DefId> = None;
    let mut last_bowed_onset: Option<f64> = None;

    for (i, (placement, lifetime)) in assignment.into_iter().zip(&lifetimes).enumerate() {
        let tone = &performed.tones[i];
        let end = lifetime.end;
        let mut tech = parsed[i].technique;
        let Candidate {
            string: string_idx,
            position: hand_position,
            ..
        } = placement;
        let dur_s = (end.0 - tone.onset.0).max(0.0);
        tech.string_constraint = StringConstraint::Required(string_idx);
        if hand_position > max_reach {
            warnings.push(PerformWarning::StringPlan {
                tone_id: tone.tone_id,
                warning: StringPlanWarning::ComfortableReach {
                    string_idx,
                    position: hand_position,
                    max_reach,
                },
            });
        }
        if let Some(phase) = measured_phase {
            current_bow_dir = phase.direction_at(tempo.as_ref().unwrap(), tone.onset);
            if tone.onset.0 >= phase.end.0 {
                measured_phase = None;
            }
        }

        // A simultaneous explicit direction applies to both registers,
        // regardless of which attack comes first in the score's iteration order.
        if target.players == 1
            && share_bow(tech.stroke)
            && tech.bow_dir == BowDirection::Auto
            && tone.onset.0 >= bowed_until
        {
            tech.bow_dir = performed.tones[i + 1..]
                .iter()
                .zip(&parsed[i + 1..])
                .take_while(|(t, _)| t.onset == tone.onset)
                .map(|(_, p)| p.technique)
                .find(|t| share_bow(t.stroke) && t.bow_dir != BowDirection::Auto)
                .map_or(BowDirection::Auto, |t| t.bow_dir);
        }

        let explicit_bow_change = tech.bow_dir == BowDirection::Retake
            || (tech.bow_dir != BowDirection::Auto
                && (current_span_id == 0 || tech.bow_dir != current_bow_dir));
        let shared_bow = current_span_id > 0
            && if target.players == 1 {
                tone.onset.0 < bowed_until || last_bowed_onset == Some(tone.onset.0)
            } else {
                last_bowed_voicing == Some(tone.voicing_id)
                    || last_bowed_onset == Some(tone.onset.0)
            };
        let mut shared_turn = None;

        if tech.stroke == Some(StringStroke::LeftHandPizzicato) {
            // Left-hand pizzicato plucks its string without interrupting an active bow.
            tech.bow_span_id = 0;
            tech.bow_dir = BowDirection::Auto;
        } else if is_plucked(tech.stroke) {
            // Right-hand plucked notes break any active bow span.
            current_span_id = 0;
            span_elapsed_s = 0.0;
            last_bowed_voicing = None;
            last_bowed_onset = None;
            bowed_until = 0.0;
            measured_phase = None;
            tech.bow_span_id = 0;
            tech.bow_dir = BowDirection::Auto;
        } else if shared_bow
            && (target.players == 1
                || !explicit_bow_change
                || last_bowed_onset == Some(tone.onset.0))
        {
            let requested_dir = tech.bow_dir;
            // A joining note cannot reverse a bow whose measured phase is already
            // in force. Its marking describes the direction *at this onset*.
            if let Some(phase) = measured_phase
                && explicit_bow_change
                && last_bowed_onset != Some(tone.onset.0)
            {
                gestures.truncate(initial_gestures);
                warnings.truncate(initial_warnings);
                let owner = performed
                    .tones
                    .iter()
                    .find(|t| t.tone_id == phase.owner)
                    .expect("measured bow owner");
                return Err(part.conflict(
                    std::iter::once((owner.tone_id, owner.pitch_midi)),
                    tone,
                    ChordConstraint::MeasuredTurn,
                ));
            }
            tech.bow_span_id = current_span_id;
            tech.bow_dir = current_bow_dir;
            if explicit_bow_change && last_bowed_onset != Some(tone.onset.0) {
                current_bow_dir = requested_dir;
                shared_turn = Some(current_bow_dir);
            }
            span_elapsed_s += (end.0 - bowed_until).max(0.0);
            bowed_until = bowed_until.max(end.0);
            last_bowed_onset = Some(tone.onset.0);
        } else {
            let tied_to_prev = lifetime
                .predecessor
                .is_some_and(|prev| !is_plucked(parsed[prev].technique.stroke));
            let prev_legato_slur = i > 0
                && !is_plucked(parsed[i - 1].technique.stroke)
                && matches!(
                    tech.stroke,
                    Some(StringStroke::Legato | StringStroke::Loure)
                )
                && (tone.onset.0 - performed.tones[i - 1].release.0) <= 0.025;

            let budget = MAX_BOW_SECONDS / f64::from(tone.velocity.clamp(0.25, 1.0));
            // A written reversal already starts a fresh bow. Only an
            // unrequested break in a continuous slur merits a warning.
            let continuing =
                (tied_to_prev || prev_legato_slur) && !explicit_bow_change && current_span_id > 0;
            let over_budget = continuing && span_elapsed_s + dur_s > budget;

            if continuing && !over_budget {
                // Continue uninterrupted inside the active BowSpan!
                tech.bow_span_id = current_span_id;
                tech.bow_dir = BowDirection::Auto;
                span_elapsed_s += dur_s;
            } else {
                // Start a fresh BowSpan.
                current_span_id = next_span_id;
                next_span_id += 1;
                span_elapsed_s = dur_s;
                let dir = match tech.bow_dir {
                    BowDirection::Auto if last_bowed_onset.is_none() => BowDirection::Down,
                    BowDirection::Auto => opposite(current_bow_dir),
                    explicit => explicit,
                };
                if over_budget {
                    warnings.push(PerformWarning::StringPlan {
                        tone_id: tone.tone_id,
                        warning: StringPlanWarning::BowBudget { budget_s: budget },
                    });
                }
                measured_phase = None;
                tech.bow_dir = dir;
                tech.bow_span_id = current_span_id;
                current_bow_dir = match dir {
                    BowDirection::Retake => BowDirection::Down,
                    other => other,
                };
            }
            last_bowed_voicing = Some(tone.voicing_id);
            last_bowed_onset = Some(tone.onset.0);
            bowed_until = bowed_until.max(end.0);
        }

        // Emit explicit mute_grams ramp if `@sordino(g)` specified a mass.
        if let Some(grams) = parsed[i].mute_grams {
            gestures.push((
                tone.onset,
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::Tone(tone.tone_id),
                    param: ParamIdx(p::MUTE_GRAMS as u16),
                    value: grams,
                    duration_frames: 0,
                },
            ));
        }

        // Emit typed StringTechniqueSet gesture right at tone onset.
        gestures.push((
            tone.onset,
            GestureKind::StringTechniqueSet {
                tone_id: tone.tone_id,
                technique: tech,
            },
        ));

        if let Some(subdivision) = parsed[i].measured_subdivision {
            let tempo = tempo.as_ref().unwrap();
            if let Some(previous) = measured_phase {
                if end.0 > previous.end.0 {
                    // The first tone owns the overlapping turns. Transfer only
                    // the suffix after its release to the later held tone.
                    let phase = MeasuredPhase {
                        end,
                        owner: tone.tone_id,
                        ..previous
                    };
                    phase.emit(
                        tempo,
                        previous.grid.turns(tempo, previous.end, false) + 1,
                        gestures,
                    );
                    measured_phase = Some(phase);
                }
            } else {
                let phase = MeasuredPhase {
                    grid: MeasuredGrid::new(tempo, tone.onset, subdivision),
                    start_dir: current_bow_dir,
                    end,
                    owner: tone.tone_id,
                };
                phase.emit(tempo, 1, gestures);
                if target.players == 1 {
                    measured_phase = Some(phase);
                }
            }
        }
        if let Some(direction) = shared_turn {
            gestures.push((
                tone.onset,
                GestureKind::StringBowTurn {
                    tone_id: tone.tone_id,
                    direction,
                },
            ));
        }
        report.notes.push(PlannedStringNote {
            tone_id: tone.tone_id,
            string_idx,
            hand_position,
            bow_dir: tech.bow_dir,
            bow_span_id: tech.bow_span_id,
            technique: tech,
        });
    }
    performed.string_target = Some(target);

    // Native vibrato controls follow the logical note, including a delayed swell.
    if let Some(perf_data) = perf {
        emit_unified_string_vibrato(performed, perf_data, &report.notes, &lifetimes);
    }

    Ok(report)
}

fn find_vibrato_modifier_for_tone(
    modifiers: &[PerformModifier],
    meta: Option<&TonePerformanceMeta>,
) -> Option<(f64, f64, f64)> {
    fn extract(m: &PerformModifier, meta: Option<&TonePerformanceMeta>) -> Option<(f64, f64, f64)> {
        match m {
            PerformModifier::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } => Some((*rate_hz, *depth_cents, *delay_s)),
            PerformModifier::Filtered {
                modifier,
                except,
                only,
            } => {
                if crate::program::tone_passes_filter(meta, except, only) {
                    extract(modifier, meta)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
    modifiers.iter().rev().find_map(|m| extract(m, meta))
}

fn emit_unified_string_vibrato(
    performed: &mut PerformedPart,
    perf: &PartPerformanceData,
    planned: &[PlannedStringNote],
    lifetimes: &[Lifetime],
) {
    let mut tone_scope_idx: BTreeMap<DefId, usize> = BTreeMap::new();
    for (idx, scope) in perf.scopes.iter().enumerate() {
        for &tid in &scope.tones {
            tone_scope_idx.insert(tid, idx);
        }
    }

    for ((tone, plan), lifetime) in performed.tones.iter().zip(planned).zip(lifetimes) {
        let meta = perf.tone_meta.get(&tone.tone_id);
        let mut vib = None;
        if let Some(&start_idx) = tone_scope_idx.get(&tone.tone_id) {
            let mut cur = Some(start_idx);
            while let Some(s_idx) = cur {
                let s = &perf.scopes[s_idx];
                if let Some(found) = find_vibrato_modifier_for_tone(&s.modifiers, meta) {
                    vib = Some(found);
                }
                cur = s.parent;
            }
        }
        if let Some(found) = find_vibrato_modifier_for_tone(&perf.modifiers, meta) {
            vib = Some(found);
        }
        let Some((rate_hz, depth_cents, delay_s)) = vib else {
            continue;
        };
        if plan.technique.vibrato_mode == StringVibratoMode::Senza {
            continue;
        }
        let target = StringLaneTarget::Tone(tone.tone_id);
        let dur_s = (lifetime.end.0 - tone.onset.0).max(0.0);
        performed.extra_gestures.push((
            tone.onset,
            GestureKind::StringLaneRamp {
                target,
                param: ParamIdx(p::VIBRATO_RATE as u16),
                value: rate_hz.clamp(2.0, 9.0) as f32,
                duration_frames: 0,
            },
        ));
        if delay_s > 0.005 {
            performed.extra_gestures.push((
                tone.onset,
                GestureKind::StringLaneRamp {
                    target,
                    param: ParamIdx(p::VIBRATO_DEPTH as u16),
                    value: 0.0,
                    duration_frames: 0,
                },
            ));
            if dur_s <= delay_s {
                continue;
            }
            let swell_s = (dur_s - delay_s).clamp(0.02, 0.15);
            performed
                .extra_string_ramps
                .push(crate::program::TimedStringLaneRamp {
                    at: Seconds(tone.onset.0 + delay_s),
                    target,
                    param: ParamIdx(p::VIBRATO_DEPTH as u16),
                    value: depth_cents.clamp(0.0, 60.0) as f32,
                    duration: Seconds(swell_s),
                });
        } else {
            performed.extra_gestures.push((
                tone.onset,
                GestureKind::StringLaneRamp {
                    target,
                    param: ParamIdx(p::VIBRATO_DEPTH as u16),
                    value: depth_cents.clamp(0.0, 60.0) as f32,
                    duration_frames: 0,
                },
            ));
        }
    }
}

/// Checks if any tone metadata in `tone_meta` carries a non-empty articulation string.
pub fn has_string_articulations(tone_meta: &BTreeMap<DefId, TonePerformanceMeta>) -> bool {
    tone_meta
        .values()
        .any(|m| m.articulation.as_deref().is_some_and(|a| !a.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_score::{PartScore, PitchSpec, ScoreEvent, ToneAtom};
    use muz_types::{Meter, SectionSpine, TempoCurve, TickSpan, TieFrom};

    const CELLO: StringPlanTarget = StringPlanTarget {
        family: StringFamilyId::Cello,
        players: 1,
        low_extension: false,
    };

    fn metadata(id: u64, articulation: &str) -> (DefId, TonePerformanceMeta) {
        (
            DefId(id),
            TonePerformanceMeta {
                articulation: Some(articulation.into()),
                ..Default::default()
            },
        )
    }

    fn example(tones: Vec<PerformedTone>, marks: &[(u64, &str)]) -> PerformedPart {
        PerformedPart {
            allocations: crate::allocate_voices(&tones),
            tones,
            tone_meta: marks.iter().map(|&(id, name)| metadata(id, name)).collect(),
            ..Default::default()
        }
    }

    fn clock(tempo: TempoCurve) -> FormSpine {
        FormSpine {
            sections: vec![SectionSpine {
                id: "s".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(CANONICAL_PPQ * 4),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo,
                harmony: Vec::new(),
                meter_changes: Vec::new(),
            }],
            ..Default::default()
        }
    }

    fn tone(
        id: u64,
        voicing: u64,
        onset: f64,
        release: f64,
        midi: f64,
        tie: Option<u64>,
    ) -> PerformedTone {
        PerformedTone {
            tone_id: DefId(id),
            voicing_id: DefId(voicing),
            tick_span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(960_000),
            },
            onset: Seconds(onset),
            release: Seconds(release),
            pitch_midi: midi,
            velocity: 0.8,
            tie_from: tie.map(|prev| TieFrom {
                prev_tone: DefId(prev),
                glide: Seconds(0.0),
            }),
            phones: Vec::new(),
            lyric: String::new(),
        }
    }

    #[test]
    fn parses_compound_string_articulations() {
        let p = parse_string_technique(
            "spiccato+down+sul_g+harm(2)+pont+non_vib+sordino(3.2)",
            StringFamilyId::Violin,
            false,
        );
        assert_eq!(p.unavailable_string, None);
        assert_eq!(p.technique.stroke, Some(StringStroke::Spiccato));
        assert_eq!(p.technique.bow_dir, BowDirection::Down);
        assert_eq!(p.technique.string_constraint, StringConstraint::Required(0));
        assert_eq!(p.technique.harmonic, StringHarmonic::Natural(2));
        assert_eq!(p.technique.contact_zone, StringContactZone::SulPonticello);
        assert_eq!(p.technique.vibrato_mode, StringVibratoMode::Senza);
        assert_eq!(p.technique.mute, StringMuteState::On);
        assert_eq!(p.mute_grams, Some(3.2));

        let art =
            parse_string_technique("ricochet(4)+harm(5st)+sul_e", StringFamilyId::Cello, false);
        assert_eq!(art.technique.stroke, Some(StringStroke::Ricochet(4)));
        assert_eq!(art.technique.harmonic, StringHarmonic::Artificial(5));
        assert_eq!(art.unavailable_string, Some(PitchClass::E));
    }

    #[test]
    fn respects_open_stopped_sul_and_avoids_same_string_double_stops() {
        let mut part = PerformedPart {
            tones: vec![
                // Open D3 on cello (string 2 = MIDI 50)
                tone(1, 1, 0.0, 0.5, 50.0, None),
                // Stopped D3 on cello (forced to G string = string 1 = MIDI 43)
                tone(2, 2, 0.6, 1.1, 50.0, None),
                // Double stop A3 (57) + D3 (50) simultaneously on solo cello -> distinct strings!
                tone(3, 3, 1.2, 2.0, 50.0, None),
                tone(4, 3, 1.2, 2.0, 57.0, None),
            ],
            allocations: vec![(0, false), (0, false), (0, false), (1, false)],
            tone_meta: BTreeMap::from([
                (
                    DefId(1),
                    TonePerformanceMeta {
                        articulation: Some("open".into()),
                        ..Default::default()
                    },
                ),
                (
                    DefId(2),
                    TonePerformanceMeta {
                        articulation: Some("stopped".into()),
                        ..Default::default()
                    },
                ),
            ]),
            extra_gestures: Vec::new(),
            ..Default::default()
        };
        let report =
            plan_string_performance("strings", &mut part, None, CELLO, &FormSpine::default())
                .unwrap();
        assert_eq!(report.notes[0].string_idx, 2); // open D3
        assert_eq!(report.notes[1].string_idx, 1); // stopped D3 on G
        assert_ne!(report.notes[2].string_idx, report.notes[3].string_idx); // double stop on distinct strings
    }

    #[test]
    fn a_tie_frees_its_string_at_the_same_instant_in_either_score_order() {
        for reversed in [false, true] {
            let mut tones = vec![
                tone(1, 1, 0., 0.45, 50., None),
                tone(2, 2, 0.5, 1., 43., None),
                tone(3, 3, 0.5, 1., 48., Some(1)),
            ];
            if reversed {
                tones.swap(1, 2);
            }
            let mut part = example(tones, &[(1, "sul_g"), (2, "open"), (3, "sul_c")]);
            let plan =
                plan_string_performance("cello", &mut part, None, CELLO, &FormSpine::default())
                    .unwrap();
            let string = |id| {
                plan.notes
                    .iter()
                    .find(|n| n.tone_id == DefId(id))
                    .unwrap()
                    .string_idx
            };
            assert_eq!((string(1), string(2), string(3)), (1, 1, 0));
        }
    }

    #[test]
    fn a_written_reversal_resets_the_budget_and_an_exact_fit_needs_no_turn() {
        for (end, direction, warns, same) in [
            (4.5, "down", false, true),
            (4.501, "down", true, false),
            (4.501, "up", false, false),
            (4.501, "retake", false, false),
        ] {
            let mut part = example(
                vec![
                    tone(1, 1, 0., 2., 50., None),
                    tone(2, 2, 2., end, 51., Some(1)),
                ],
                &[(1, "down"), (2, direction)],
            );
            for t in &mut part.tones {
                t.velocity = 1.0;
            }
            let plan =
                plan_string_performance("cello", &mut part, None, CELLO, &FormSpine::default())
                    .unwrap();
            assert_eq!(
                plan.notes[0].bow_span_id == plan.notes[1].bow_span_id,
                same,
                "{direction} {end}"
            );
            assert_eq!(
                part.warnings.iter().any(|w| matches!(
                    w,
                    PerformWarning::StringPlan {
                        warning: StringPlanWarning::BowBudget { .. },
                        ..
                    }
                )),
                warns
            );
        }
    }

    #[test]
    fn only_a_rolled_solo_chord_releases_the_first_stops_early() {
        let ws = muz_score::compile_source_str(
            "roll.mz",
            r#"
piece roll
tempo 120bpm
form a:1
part cello in a : Poly {
    score { | [c2 g2 e3 c4]:w | }
    with strum(up 22ms)
}
"#,
        )
        .unwrap();
        let play = |target| {
            crate::lower_part_performed_for(
                &ws.parts["cello"].score,
                Some(&ws.parts["cello"].performance),
                &ws.topology.spine,
                target,
            )
            .unwrap()
        };
        let written = play(None);
        let solo = play(Some(CELLO));
        let section = play(Some(StringPlanTarget {
            players: 4,
            ..CELLO
        }));
        assert_eq!(written.tones, section.tones);
        for (i, n) in solo.tones.iter().enumerate() {
            assert_eq!(n.onset, written.tones[i].onset);
            assert_eq!(
                n.release,
                if i < 2 {
                    solo.tones[i + 2].onset
                } else {
                    written.tones[i].release
                }
            );
        }
    }

    #[test]
    fn reject_an_unrolled_chord_with_pitches_constraint_and_local_bar() {
        let ws = muz_score::compile_source_str(
            "chord.mz",
            r#"
piece held
tempo 120bpm
form phrase:2
part cello in phrase : Poly { score { | r:w | [c2 g2 e3]:w | } }
"#,
        )
        .unwrap();
        let error = crate::lower_part_performed_for(
            &ws.parts["cello"].score,
            Some(&ws.parts["cello"].performance),
            &ws.topology.spine,
            Some(CELLO),
        )
        .unwrap_err()
        .to_string();
        for expected in ["C2", "G2", "E3", "phrase#1", "bar 2", "at most two notes"] {
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn bow_span_shares_slurs_and_honors_mid_hold_reversal() {
        let mut part = PerformedPart {
            tones: vec![
                tone(1, 1, 0.0, 0.5, 50.0, None),
                tone(2, 2, 0.5, 1.0, 52.0, Some(1)), // tied slur -> same bow span
                tone(3, 3, 1.0, 1.5, 52.0, Some(2)), // explicit @up -> new bow span reversal!
                tone(4, 4, 1.6, 2.0, 55.0, None),    // detached -> alternates to Down
                tone(5, 5, 2.0, 2.5, 55.0, Some(4)), // tied same-direction @down -> same bow span!
            ],
            allocations: vec![(0, false), (0, true), (0, true), (0, false), (0, true)],
            tone_meta: BTreeMap::from([
                (
                    DefId(1),
                    TonePerformanceMeta {
                        articulation: Some("down".into()),
                        ..Default::default()
                    },
                ),
                (
                    DefId(3),
                    TonePerformanceMeta {
                        articulation: Some("up".into()),
                        ..Default::default()
                    },
                ),
                (
                    DefId(5),
                    TonePerformanceMeta {
                        articulation: Some("down".into()),
                        ..Default::default()
                    },
                ),
            ]),
            extra_gestures: Vec::new(),
            ..Default::default()
        };
        let report =
            plan_string_performance("strings", &mut part, None, CELLO, &FormSpine::default())
                .unwrap();
        assert_eq!(report.notes[0].bow_dir, BowDirection::Down);
        assert_eq!(report.notes[0].bow_span_id, report.notes[1].bow_span_id);
        assert_ne!(report.notes[1].bow_span_id, report.notes[2].bow_span_id);
        assert_eq!(report.notes[2].bow_dir, BowDirection::Up);
        assert_eq!(report.notes[3].bow_dir, BowDirection::Down);
        assert_eq!(report.notes[3].bow_span_id, report.notes[4].bow_span_id);
    }

    #[test]
    fn simultaneous_arco_and_lh_pizz_preserve_bow_span_in_both_orders() {
        for (lower_art, upper_art, bowed_idx, pizz_idx) in
            [("sul_d", "lh_pizz", 0, 1), ("lh_pizz", "sul_a", 1, 0)]
        {
            let mut part = PerformedPart {
                tones: vec![
                    tone(1, 1, 0.0, 1.0, 62.0, None),
                    tone(2, 1, 0.0, 1.0, 69.0, None),
                ],
                allocations: vec![(0, false), (1, false)],
                tone_meta: BTreeMap::from([
                    (
                        DefId(1),
                        TonePerformanceMeta {
                            articulation: Some(lower_art.into()),
                            ..Default::default()
                        },
                    ),
                    (
                        DefId(2),
                        TonePerformanceMeta {
                            articulation: Some(upper_art.into()),
                            ..Default::default()
                        },
                    ),
                ]),
                extra_gestures: Vec::new(),
                ..Default::default()
            };
            let report = plan_string_performance(
                "strings",
                &mut part,
                None,
                StringPlanTarget::default(),
                &FormSpine::default(),
            )
            .unwrap();
            assert_ne!(report.notes[0].string_idx, report.notes[1].string_idx);
            assert!(report.notes[bowed_idx].bow_span_id >= 1);
            assert_eq!(report.notes[pizz_idx].bow_span_id, 0);
            assert_eq!(
                report.notes[pizz_idx].technique.stroke,
                Some(StringStroke::LeftHandPizzicato)
            );
        }
    }

    #[test]
    fn vibrato_swell_scales_with_render_sample_rate() {
        let mut part = PerformedPart {
            tones: vec![tone(1, 1, 0.0, 1.0, 55.0, None)],
            allocations: vec![(0, false)],
            tone_meta: BTreeMap::new(),
            extra_gestures: Vec::new(),
            ..Default::default()
        };
        let perf = PartPerformanceData {
            modifiers: vec![PerformModifier::Vibrato {
                rate_hz: 5.5,
                depth_cents: 35.0,
                delay_s: 0.2,
            }],
            ..Default::default()
        };
        let _ = plan_string_performance(
            "strings",
            &mut part,
            Some(&perf),
            CELLO,
            &FormSpine::default(),
        )
        .unwrap();
        assert_eq!(part.extra_string_ramps.len(), 1);
        let spine = muz_types::FormSpine::default();
        for sr in [44_100u32, 48_000, 96_000] {
            let evs = crate::lower_performed_to_gestures(&part, &[], None, &spine, sr, 0, sr);
            let swell = evs
                .iter()
                .find_map(|e| match e.kind {
                    GestureKind::StringLaneRamp {
                        duration_frames, ..
                    } if duration_frames > 0 => Some(duration_frames),
                    _ => None,
                })
                .expect("swell ramp");
            let expected = (0.15 * f64::from(sr)).round() as u32;
            assert!(
                (i64::from(swell) - i64::from(expected)).abs() <= 1,
                "sr={sr}: {swell} vs {expected}"
            );
        }
    }

    #[test]
    fn a_held_register_stays_assigned_across_staggered_onsets() {
        let mut tones = vec![tone(1, 1, 0.0, 8.0, 50.0, None)];
        let mut marks = Vec::new();
        for i in 0..70 {
            let start = (i + 1) as f64 / 10.0;
            tones.push(tone(i + 2, i + 2, start, start + 0.05, 52.0, None));
            marks.push((i + 2, "sul_d"));
        }
        // To play with D and then C, the already-held drone must be on G,
        // even though D is a cheaper choice when its first attack is considered alone.
        tones.push(tone(72, 72, 7.2, 7.8, 40.0, None));
        marks.push((72, "sul_c"));
        let mut part = example(tones, &marks);
        let report =
            plan_string_performance("strings", &mut part, None, CELLO, &FormSpine::default())
                .unwrap();
        assert_eq!(report.notes[0].string_idx, 1);
        assert!(report.notes[1..71].iter().all(|n| n.string_idx == 2));
        assert_eq!(report.notes[71].string_idx, 0);
        assert_eq!(report.notes[0].bow_span_id, report.notes[71].bow_span_id);
    }

    #[test]
    fn a_same_pitch_open_and_stopped_pair_gets_distinct_registers() {
        let a = tone(1, 1, 0.0, 1.0, 50.0, None);
        let b = tone(2, 1, 0.0, 1.0, 50.0, None);
        for tones in [vec![a.clone(), b.clone()], vec![b.clone(), a.clone()]] {
            let mut part = example(tones, &[(1, "open"), (2, "stopped+up")]);
            plan_string_performance("strings", &mut part, None, CELLO, &FormSpine::default())
                .unwrap();
            let techniques: BTreeMap<_, _> = part
                .extra_gestures
                .iter()
                .filter_map(|&(_, event)| match event {
                    GestureKind::StringTechniqueSet { tone_id, technique } => {
                        Some((tone_id, technique))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                techniques[&DefId(1)].string_constraint,
                StringConstraint::Required(2)
            );
            assert_eq!(
                techniques[&DefId(2)].string_constraint,
                StringConstraint::Required(1)
            );
            assert!(techniques.values().all(|t| t.bow_dir == BowDirection::Up));
            assert_eq!(
                techniques[&DefId(1)].bow_span_id,
                techniques[&DefId(2)].bow_span_id
            );
        }
    }

    #[test]
    fn measured_strokes_schedule_the_exact_turns_across_tempo_changes() {
        for (tempo, expected, release) in [
            (
                TempoCurve::ConstantBpm(120.0),
                [125, 250, 375, 500, 625, 750, 875],
                1.0,
            ),
            (
                TempoCurve::ConstantBpm(60.0),
                [250, 500, 750, 1000, 1250, 1500, 1750],
                2.0,
            ),
            (
                TempoCurve::PiecewisePoints(vec![
                    (ScoreTick(0), 120.0, false),
                    (ScoreTick(CANONICAL_PPQ), 60.0, false),
                ]),
                [125, 250, 375, 500, 750, 1000, 1250],
                1.5,
            ),
            (
                TempoCurve::LinearRamp {
                    start_bpm: 120.0,
                    end_bpm: 60.0,
                },
                std::array::from_fn(|i| {
                    (-4000.0 * (1.0 - (i + 1) as f64 / 32.0).ln()).round() as u32
                }),
                -4.0 * 0.75f64.ln() - 1e-6,
            ),
        ] {
            let mut part = example(
                vec![tone(5, 1, 0.0, release, 52.0, None)],
                &[(5, "down+tremolo(16)")],
            );
            let spine = clock(tempo);
            plan_string_performance("strings", &mut part, None, CELLO, &spine).unwrap();
            let events =
                crate::lower_performed_to_gestures(&part, &[], None, &spine, 1000, 0, 2100);
            let turns: Vec<_> = events
                .iter()
                .filter_map(|event| match event.kind {
                    GestureKind::StringBowTurn {
                        tone_id: DefId(5),
                        direction,
                    } => Some((event.sample_offset, direction)),
                    _ => None,
                })
                .collect();
            let expected = expected
                .into_iter()
                .enumerate()
                .map(|(i, frame)| {
                    (
                        frame,
                        if i % 2 == 0 {
                            BowDirection::Up
                        } else {
                            BowDirection::Down
                        },
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(turns, expected);
        }
    }

    #[test]
    fn one_bow_rejects_incompatible_rhythms_contact_zones_and_nonadjacent_strings() {
        let spine = clock(TempoCurve::ConstantBpm(120.0));
        let a = tone(1, 1, 0.0, 1.0, 50.0, None);
        let b = tone(2, 2, 0.0, 1.0, 64.0, None);
        for (marks, constraint) in [
            (
                [(1, "sul_g"), (2, "sul_a")],
                ChordConstraint::AdjacentStrings,
            ),
            (
                [(1, "sul_d+tremolo(16)"), (2, "sul_a+tremolo(32)")],
                ChordConstraint::Rhythm,
            ),
            (
                [(1, "sul_d+pont"), (2, "sul_a+tasto")],
                ChordConstraint::Contact,
            ),
        ] {
            let mut part = example(vec![a.clone(), b.clone()], &marks);
            assert_eq!(
                plan_string_performance("strings", &mut part, None, CELLO, &spine),
                Err(StringPlanRejection::ImpossibleChord(Box::new(
                    ChordConflict {
                        notes: vec![(DefId(1), 50.0), (DefId(2), 64.0)],
                        at: Seconds(0.0),
                        section_bar: Some(("s".into(), 1)),
                        constraint,
                    }
                ))),
            );
        }
    }

    #[test]
    fn staggered_measured_dyad_keeps_one_timed_bow_phase_through_release() {
        let spine = clock(TempoCurve::ConstantBpm(120.0));
        for (at, authored, direction) in [
            (0.125, "up", BowDirection::Up),
            (0.250, "down", BowDirection::Down),
        ] {
            let mut part = example(
                vec![
                    tone(1, 1, 0.0, 0.5, 50.0, None),
                    tone(2, 2, at, 1.0, 64.0, None),
                ],
                &[
                    (1, "sul_d+tremolo(16)+down"),
                    (2, &format!("sul_a+tremolo(16)+{authored}")),
                ],
            );
            let report =
                plan_string_performance("strings", &mut part, None, CELLO, &spine).unwrap();
            assert_eq!(report.notes[0].bow_span_id, report.notes[1].bow_span_id);
            assert_eq!(report.notes[1].bow_dir, direction);
            let events =
                crate::lower_performed_to_gestures(&part, &[], None, &spine, 1000, 0, 1000);
            let turns: Vec<_> = events
                .iter()
                .filter_map(|e| match e.kind {
                    GestureKind::StringBowTurn { tone_id, direction } => {
                        Some((e.sample_offset, tone_id, direction))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                turns,
                [
                    (125, DefId(1), BowDirection::Up),
                    (250, DefId(1), BowDirection::Down),
                    (375, DefId(1), BowDirection::Up),
                    (500, DefId(2), BowDirection::Down),
                    (625, DefId(2), BowDirection::Up),
                    (750, DefId(2), BowDirection::Down),
                    (875, DefId(2), BowDirection::Up),
                ]
            );
        }
        for (at, authored) in [(0.125, "down"), (0.250, "up")] {
            let mut part = example(
                vec![
                    tone(1, 1, 0.0, 0.5, 50.0, None),
                    tone(2, 2, at, 1.0, 64.0, None),
                ],
                &[
                    (1, "sul_d+tremolo(16)"),
                    (2, &format!("sul_a+tremolo(16)+{authored}")),
                ],
            );
            assert_eq!(
                plan_string_performance("strings", &mut part, None, CELLO, &spine),
                Err(StringPlanRejection::ImpossibleChord(Box::new(
                    ChordConflict {
                        notes: vec![(DefId(1), 50.0), (DefId(2), 64.0)],
                        at: Seconds(at),
                        section_bar: Some(("s".into(), 1)),
                        constraint: ChordConstraint::MeasuredTurn,
                    }
                ))),
            );
        }
    }

    #[test]
    fn natural_and_artificial_touches_use_real_fundamentals() {
        let stopped = 51.0;
        let sounding = stopped + 12.0 * 3.0f64.log2();
        let mut part = example(
            vec![
                tone(4, 1, 0.0, 0.8, 62.0, None),
                tone(9, 2, 1.0, 1.8, sounding, None),
            ],
            &[(4, "harm(2)"), (9, "sul_d+harm(7st)")],
        );
        let report =
            plan_string_performance("strings", &mut part, None, CELLO, &FormSpine::default())
                .unwrap();
        assert_eq!(
            (report.notes[0].string_idx, report.notes[0].hand_position),
            (2, 0.0)
        );
        assert!((report.notes[1].hand_position - 1.0).abs() < 1e-6);
        assert!(part.extra_gestures.iter().any(|&(_, kind)| matches!(
            kind,
            GestureKind::StringTechniqueSet { tone_id: DefId(9), technique }
                if technique.harmonic == StringHarmonic::Artificial(7)
        )));
    }

    #[test]
    fn lowering_retains_authored_ids_in_constraint_chord_and_reach_diagnostics() {
        let spine = clock(TempoCurve::ConstantBpm(120.0));
        let atom = |id, midi| ToneAtom {
            id: DefId(id),
            pitch: PitchSpec::Midi(midi),
            velocity: 0.8,
            tie_from: None,
        };
        let voicing = |id, at, dur, tones| ScoreEvent::Voicing {
            voicing_id: DefId(id),
            at: ScoreTick(at),
            dur: ScoreTick(dur),
            tones,
            gate: 1.0,
        };
        let mut score = PartScore {
            part_id: "strings".into(),
            events: vec![voicing(31, 0, CANONICAL_PPQ, vec![atom(41, 45.0)])],
            syllables: Vec::new(),
        };
        let mut perf = PartPerformanceData {
            tone_meta: [metadata(41, "sul_d")].into(),
            ..Default::default()
        };
        assert!(matches!(
            crate::lower_part_performed_for(&score, Some(&perf), &spine, Some(CELLO)),
            Err(crate::PerformError::StringPlan(
                StringPlanRejection::ImpossibleConstraint {
                    tone_id: DefId(41),
                    constraint: StringConstraint::Required(2),
                    ..
                }
            ))
        ));
        perf.tone_meta = [metadata(41, "sul_e")].into();
        assert!(matches!(
            crate::lower_part_performed_for(&score, Some(&perf), &spine, Some(CELLO)),
            Err(crate::PerformError::StringPlan(
                StringPlanRejection::UnavailableString {
                    tone_id: DefId(41),
                    pitch_class: PitchClass::E,
                    ..
                }
            ))
        ));
        perf.tone_meta = [metadata(41, "tremolo(65)")].into();
        assert_eq!(
            crate::lower_part_performed_for(&score, Some(&perf), &spine, Some(CELLO)),
            Err(crate::PerformError::StringPlan(
                StringPlanRejection::InvalidMeasuredSubdivision {
                    tone_id: DefId(41),
                    value: "65".into(),
                }
            )),
        );

        score.events = vec![
            voicing(
                31,
                0,
                2 * CANONICAL_PPQ,
                vec![atom(41, 50.0), atom(42, 56.0)],
            ),
            voicing(32, CANONICAL_PPQ, CANONICAL_PPQ, vec![atom(43, 60.0)]),
        ];
        perf.tone_meta = [
            metadata(41, "sul_g"),
            metadata(42, "sul_d"),
            metadata(43, "sul_a"),
        ]
        .into();
        assert_eq!(
            crate::lower_part_performed_for(&score, Some(&perf), &spine, Some(CELLO)),
            Err(crate::PerformError::StringPlan(
                StringPlanRejection::ImpossibleChord(Box::new(ChordConflict {
                    notes: vec![(DefId(41), 50.0), (DefId(42), 56.0), (DefId(43), 60.0)],
                    at: Seconds(0.5),
                    section_bar: Some(("s".into(), 1)),
                    constraint: ChordConstraint::TwoBowedNotes,
                }))
            ))
        );

        score.events = vec![voicing(31, 0, CANONICAL_PPQ, vec![atom(41, 89.0)])];
        perf.tone_meta = [metadata(41, "sul_d")].into();
        let performed =
            crate::lower_part_performed_for(&score, Some(&perf), &spine, Some(CELLO)).unwrap();
        assert!(performed.warnings.contains(&PerformWarning::StringPlan {
            tone_id: DefId(41),
            warning: StringPlanWarning::ComfortableReach {
                string_idx: 2,
                position: 39.0,
                max_reach: 30.0
            },
        }));

        let mut continuation = atom(43, 53.0);
        continuation.tie_from = Some(TieFrom {
            prev_tone: DefId(41),
            glide: Seconds(0.01),
        });
        score.events = vec![
            voicing(31, 0, 2 * CANONICAL_PPQ, vec![atom(41, 52.0)]),
            voicing(32, 2 * CANONICAL_PPQ, 2 * CANONICAL_PPQ, vec![continuation]),
        ];
        let performed = crate::lower_part_performed_for(
            &score,
            None,
            &clock(TempoCurve::ConstantBpm(30.0)),
            Some(CELLO),
        )
        .unwrap();
        assert!(performed.warnings.iter().any(|w| matches!(
            w,
            PerformWarning::StringPlan {
                tone_id: DefId(43),
                warning: StringPlanWarning::BowBudget { .. },
            }
        )));
    }
}
