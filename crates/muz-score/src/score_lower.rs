//! The one lowering of `score { }` and `drums { }` notation.
//!
//! Both a part block and a first-class pattern value are read by the
//! evaluator (`Evaluator::eval_score_block_framed`, `eval_drums_block_framed`)
//! into a [`PatternVal`]. The only difference between the two is the
//! [`ScoreFrame`]: a part block knows where it will sound, so its bars take the
//! meter of their place and its problems are collected with source spans; a
//! value lays out bars in the piece's default meter until it is placed, where
//! its bars take the meters of the place (`Evaluator::relayout_at`), or W0317
//! says they no longer line up. Placing a pattern in a
//! part ([`place`]) is likewise one step for both forms: it shifts the notes,
//! drops what falls past the place, resolves `^n` degree notes against the
//! harmony there, links ties and slurs, and gives every voicing and tone an id
//! derived from where it is written rather than from a counter.
//!
//! # Degree notation
//!
//! `^n` is counted from the root of the chord active at the note's onset for
//! that part (part-local `harmony` first, then the section's): `^1` is the
//! root, `^2` the next scale step above it, `^3` the third and so on, `^8` the
//! root an octave up, `^9` the ninth. `^0` and negative numbers continue
//! downward (`^0` is one step below the root). The pitch of a step is the
//! chord's own member of that interval class when the chord has one (`^3` over
//! `Cm` is E♭, `^7` over `G7` is F, `^9` over `C9` is D), otherwise the step of
//! the key scale above the root (the section's own key, else the piece's) (`^2` over `G7` in C major is A, `^7`
//! over a C triad in C major is B; with no `key`, C major). The written octave
//! (`_4` by default) is the octave of the root; higher steps stack above it.
//! `#` and `b` raise or lower the result by a semitone. The bass of a slash
//! chord is not used. A degree note where no chord is active is an error.
//!
//! A pattern value keeps its degree notes until it is placed, so
//! `m.transpose(12st)` moves each resolved degree pitch by an octave. Read
//! before placement (`notes(m)`, `map_notes`, guards), a degree note has no
//! chord and is the step of the piece's key (C major with no `key`): `^3` in A
//! minor is C. A note record handed back with that same pitch keeps its degree.

use crate::binding::{BindIssue, nearest};
use crate::eval::{EvalError, PatternNote, PatternVal};
use crate::perf_meta::{ScoreGesture, TonePerformanceMeta};
use crate::{PitchSpec, ScoreEvent, ToneAtom};
use muz_types::{
    Bar, ByteSpan, ChordSpec, DefId, FormSpine, KeyMode, KeySignature, Meter, PitchClass,
    ScoreTick, Seconds, TieFrom,
};
use std::collections::{BTreeMap, BTreeSet};

/// Gate of a note in a first-class pattern value.
pub const DEFAULT_GATE: f32 = 0.92;

/// Where the bars of a `score` or `drums` block are laid out.
#[derive(Clone, Copy, Debug)]
pub enum BarGrid<'a> {
    /// A first-class pattern value: every bar has the piece's default meter.
    Default,
    /// A part block: each bar has the meter in force for `part` where it starts.
    Placed {
        spine: &'a FormSpine,
        part: &'a str,
        start: ScoreTick,
        fallback: Meter,
    },
}

impl BarGrid<'_> {
    /// Meter and length in ticks of the bar that starts `rel` ticks into the
    /// block. A placed bar takes both from the bar table of the form, so a
    /// pickup bar is short; past the form it continues in `fallback`.
    pub fn bar_at(&self, rel: i64, default: Meter) -> (Meter, i64) {
        match self {
            Self::Default => (default, default.bar_ticks().0),
            Self::Placed {
                spine,
                part,
                start,
                fallback,
            } => match spine.bar_at(part, ScoreTick(start.0 + rel)) {
                Some((_, bar)) => (bar.meter, bar.ticks()),
                None => (*fallback, fallback.bar_ticks().0),
            },
        }
    }

    pub fn is_placed(&self) -> bool {
        matches!(self, Self::Placed { .. })
    }
}

/// The barlines of a place in the form: the bar tables of the sections it
/// covers, from its start, continued past its last bar in that bar's meter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarLines {
    starts: Vec<i64>,
    /// End of the last listed bar.
    end: i64,
    /// Length of each bar past `end`.
    tail: i64,
}

impl BarLines {
    /// Bars of `len` ticks from `start` on.
    pub fn uniform(start: ScoreTick, len: ScoreTick) -> Self {
        let tail = len.0.max(1);
        Self {
            starts: vec![start.0],
            end: start.0 + tail,
            tail,
        }
    }

    /// The bars `part` counts that start in `start..end`, in the meter
    /// `fallback` where the form has none.
    pub fn of_place(
        spine: &FormSpine,
        part: &str,
        start: ScoreTick,
        end: ScoreTick,
        fallback: Meter,
    ) -> Self {
        let bars: Vec<Bar> = spine
            .sections
            .iter()
            .filter(|s| s.span.end > start && s.span.start < end)
            .flat_map(|s| spine.part_bars(part, s))
            .filter(|b| b.start >= start && b.start < end)
            .collect();
        match (bars.first(), bars.last()) {
            (Some(first), Some(last)) if first.start == start => Self {
                starts: bars.iter().map(|b| b.start.0).collect(),
                end: last.end.0,
                tail: last.meter.bar_ticks().0.max(1),
            },
            _ => Self::uniform(start, fallback.bar_ticks()),
        }
    }

    /// The bars the `|` of `lyrics` count in a place. They are those of the
    /// form, except where a `[pickup = ...]` starts the place inside a bar.
    /// There, music written as notation keeps its own bars from the start of
    /// the place on: `written` holds them as (start, length of their music).
    /// Other music (`None`) has the rest of that bar as its first.
    pub fn of_lyrics(
        spine: &FormSpine,
        part: &str,
        place: muz_types::TickSpan,
        fallback: Meter,
        written: Option<&[(i64, i64)]>,
    ) -> Self {
        let mut lines = Self::of_place(spine, part, place.start, place.end, fallback);
        let bar_at = |tick: i64| spine.bar_at(part, ScoreTick(tick)).map(|(_, bar)| bar);
        let Some(cut) = bar_at(place.start.0).filter(|bar| bar.start < place.start) else {
            return lines;
        };
        let Some(written) = written else {
            let rest = Self::of_place(spine, part, cut.end, place.end, fallback);
            lines.starts = vec![place.start.0];
            lines.starts.extend(rest.starts);
            (lines.end, lines.tail) = (rest.end, rest.tail);
            return lines;
        };
        // Each bar is as long as the bar of the form it starts in. Once one is
        // overfull, what follows it is in no bar.
        const TOLERANCE: i64 = 64;
        let mut starts = Vec::with_capacity(written.len());
        let (mut at, mut tail) = (place.start.0, lines.tail);
        for &(_, music) in written {
            starts.push(at);
            tail = bar_at(at).map_or(fallback.bar_ticks().0, |bar| bar.ticks());
            if music > tail + TOLERANCE {
                return lines;
            }
            at += tail;
        }
        if !starts.is_empty() {
            (lines.starts, lines.end, lines.tail) = (starts, at, tail.max(1));
        }
        lines
    }

    /// Index of the bar holding `tick`, from 0 at the start of the place.
    pub fn index_of(&self, tick: ScoreTick) -> i64 {
        let t = tick.0;
        if t < self.starts[0] {
            (t - self.starts[0]).div_euclid(self.tail)
        } else if t >= self.end {
            self.starts.len() as i64 + (t - self.end).div_euclid(self.tail)
        } else {
            self.starts.partition_point(|&s| s <= t) as i64 - 1
        }
    }

    /// Where bar `index` starts.
    pub fn start_of(&self, index: i64) -> ScoreTick {
        let n = self.starts.len() as i64;
        ScoreTick(if index < 0 {
            self.starts[0] + index * self.tail
        } else if index < n {
            self.starts[index as usize]
        } else {
            self.end + (index - n) * self.tail
        })
    }

    /// How many bars start before `tick` (counting from the place's start).
    pub fn count_before(&self, tick: ScoreTick) -> u32 {
        if tick.0 <= self.starts[0] {
            return 0;
        }
        (self.index_of(ScoreTick(tick.0 - 1)) + 1).max(0) as u32
    }
}

/// A problem found while reading score notation.
#[derive(Clone, Debug, PartialEq)]
pub enum ScoreIssueKind {
    /// An expression inside the block failed to evaluate; the evaluator's own
    /// error, with its code and the failing expression's span.
    Eval(Box<EvalError>),
    Bind(BindIssue),
}

impl ScoreIssueKind {
    pub fn message(&self) -> String {
        match self {
            Self::Eval(error) => error.message.clone(),
            Self::Bind(issue) => issue.message(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScoreIssue {
    pub span: ByteSpan,
    pub kind: ScoreIssueKind,
}

/// The context a `score` or `drums` block is read in.
pub struct ScoreFrame<'a> {
    pub grid: BarGrid<'a>,
    /// Collect problems in `issues` and go on, instead of failing at the first.
    collect: bool,
    pub issues: Vec<ScoreIssue>,
    /// Every bar read, as (start, length of its music) from the block's start.
    pub bars: Vec<(i64, i64)>,
}

impl<'a> ScoreFrame<'a> {
    /// A first-class pattern value: the first problem is an evaluation error.
    pub fn value() -> Self {
        Self {
            grid: BarGrid::Default,
            collect: false,
            issues: Vec::new(),
            bars: Vec::new(),
        }
    }

    /// A part block: problems are collected with their spans.
    pub fn placed(grid: BarGrid<'a>) -> Self {
        Self {
            grid,
            collect: true,
            issues: Vec::new(),
            bars: Vec::new(),
        }
    }

    /// Whether problems are collected instead of failing at the first.
    pub(crate) fn collects(&self) -> bool {
        self.collect
    }

    /// Records a problem, or fails with it when problems are not collected.
    pub(crate) fn issue(&mut self, span: ByteSpan, kind: ScoreIssueKind) -> Result<(), String> {
        if self.collect {
            self.issues.push(ScoreIssue { span, kind });
            Ok(())
        } else {
            Err(kind.message())
        }
    }

    pub(crate) fn bind(&mut self, span: ByteSpan, issue: BindIssue) -> Result<(), String> {
        self.issue(span, ScoreIssueKind::Bind(issue))
    }
}

/// Articulations a note may carry as `@name`.
pub const ARTICULATIONS: &[&str] = &[
    "accent",
    "staccato",
    "stacc",
    "spiccato",
    "spicc",
    "tenuto",
    "marcato",
    "palm_mute",
    "pm",
    "pizz",
    "pizzicato",
    "slur",
    "legato",
    // String bowing, strokes, contact zones, constraints, harmonics, mute & vibrato
    "down",
    "down_bow",
    "up",
    "up_bow",
    "retake",
    "detache",
    "martele",
    "sautille",
    "ricochet",
    "loure",
    "portato",
    "tremolo",
    "col_legno",
    "clb",
    "clt",
    "snap",
    "snap_pizz",
    "bartok",
    "lh_pizz",
    "pont",
    "sul_pont",
    "ponticello",
    "sul_ponticello",
    "tasto",
    "sul_tasto",
    "flautando",
    "ord",
    "ordinario",
    "nat",
    "harm",
    "harmonic",
    "open",
    "stopped",
    "sul_c",
    "sul_g",
    "sul_d",
    "sul_a",
    "sul_e",
    "sordino",
    "con_sordino",
    "senza_sordino",
    "senza_sord",
    "non_vib",
    "senza_vib",
    "molto_vib",
    "vib",
];

/// Every `@name` the score notation reads, for suggestions.
const ANNOTATION_NAMES: &[&str] = &[
    "accent",
    "staccato",
    "stacc",
    "spiccato",
    "spicc",
    "tenuto",
    "marcato",
    "palm_mute",
    "pm",
    "pizz",
    "pizzicato",
    "slur",
    "legato",
    "down",
    "down_bow",
    "up",
    "up_bow",
    "retake",
    "detache",
    "martele",
    "sautille",
    "ricochet",
    "loure",
    "portato",
    "tremolo",
    "col_legno",
    "clb",
    "clt",
    "snap",
    "snap_pizz",
    "bartok",
    "lh_pizz",
    "pont",
    "sul_pont",
    "ponticello",
    "sul_ponticello",
    "tasto",
    "sul_tasto",
    "flautando",
    "ord",
    "ordinario",
    "nat",
    "harm",
    "harmonic",
    "open",
    "stopped",
    "sul_c",
    "sul_g",
    "sul_d",
    "sul_a",
    "sul_e",
    "sordino",
    "con_sordino",
    "senza_sordino",
    "senza_sord",
    "non_vib",
    "senza_vib",
    "molto_vib",
    "vib",
    "ks",
    "keyswitch",
    "cc",
    "bend",
    "vel",
    "velocity",
    "glide",
    "fermata",
    "ppp",
    "pp",
    "p",
    "mp",
    "mf",
    "f",
    "ff",
    "fff",
];

/// How much longer a note marked `@fermata` is held: twice its written length.
pub const DEFAULT_FERMATA: f64 = 2.0;

/// The articulation text that carries a fermata of `factor` on a note:
/// `fermata`, or `fermata(1.5)` for any other factor.
pub fn fermata_articulation(factor: f64) -> String {
    if factor == DEFAULT_FERMATA {
        "fermata".to_owned()
    } else {
        format!("fermata({factor})")
    }
}

/// The hold factor of one articulation name, when it is a fermata.
pub fn fermata_factor(articulation: &str) -> Option<f64> {
    let a = articulation.trim();
    if a.eq_ignore_ascii_case("fermata") {
        return Some(DEFAULT_FERMATA);
    }
    a.strip_prefix("fermata(")
        .and_then(|r| r.strip_suffix(')'))
        .and_then(|f| f.trim().parse::<f64>().ok())
        .filter(|f| f.is_finite() && *f >= 1.0)
}

/// The fermata of a note whose articulations are `articulation` (joined with
/// `+`), if it has one.
pub fn note_fermata(articulation: &str) -> Option<f64> {
    articulation
        .split('+')
        .filter_map(fermata_factor)
        .reduce(f64::max)
}

pub fn is_articulation(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ARTICULATIONS.contains(&lower.as_str())
}

pub(crate) fn unknown_annotation(name: &str) -> BindIssue {
    BindIssue::UnknownAnnotation {
        name: name.to_owned(),
        candidates: nearest(name, ANNOTATION_NAMES.iter().copied()),
    }
}

/// Drum lane names and the General MIDI note each plays.
pub const DRUM_LANES: &[(&str, f64)] = &[
    ("kick", 36.0),
    ("bd", 36.0),
    ("bass_drum", 36.0),
    ("rim", 37.0),
    ("sidestick", 37.0),
    ("rimshot", 37.0),
    ("snare", 38.0),
    ("sd", 38.0),
    ("clap", 39.0),
    ("handclap", 39.0),
    ("low_tom", 41.0),
    ("tom_low", 41.0),
    ("floor_tom", 41.0),
    ("ftom", 41.0),
    ("hat", 42.0),
    ("hh", 42.0),
    ("chh", 42.0),
    ("closed_hat", 42.0),
    ("hihat", 42.0),
    ("mid_tom", 45.0),
    ("tom_mid", 45.0),
    ("tom2", 45.0),
    ("open_hat", 46.0),
    ("ohh", 46.0),
    ("open_hihat", 46.0),
    ("high_tom", 48.0),
    ("tom_high", 48.0),
    ("tom1", 48.0),
    ("crash", 49.0),
    ("crash1", 49.0),
    ("ride", 51.0),
    ("ride1", 51.0),
    ("bell", 53.0),
    ("ride_bell", 53.0),
    ("splash", 55.0),
    ("cowbell", 56.0),
];

/// MIDI note of a drum lane, or `None` for a name that is not a drum.
pub fn drum_lane_midi(name: &str) -> Option<f64> {
    let lower = name.to_ascii_lowercase();
    DRUM_LANES
        .iter()
        .find(|(n, _)| *n == lower)
        .map(|(_, midi)| *midi)
}

pub(crate) fn unknown_drum_lane(name: &str) -> BindIssue {
    BindIssue::UnknownDrumLane {
        lane: name.to_owned(),
        candidates: nearest(name, DRUM_LANES.iter().map(|(n, _)| *n)),
    }
}

/// Whether `steps` divide a bar of `meter` along its beats: a multiple of the
/// beat count (subdivisions, tuplets of every beat) or a divisor of it.
pub fn drum_steps_fit(steps: usize, meter: Meter) -> bool {
    let beats = meter.beats.max(1) as usize;
    steps > 0 && (steps.is_multiple_of(beats) || beats.is_multiple_of(steps))
}

/// Octave-window or closest-voicing folding applied when placing chord-degree notes (`^n_o`).
pub type DegreeVoicing = muz_syntax::ast::PartVoicingSpec;

/// Folds `midi` by integer octaves into `[low, high]` (choosing the nearest octave inside
/// the window, or the closest octave to the window midpoint when the window is narrower
/// than an octave and excludes the pitch class).
pub fn fold_to_window(midi: f64, low: f64, high: f64) -> f64 {
    let (lo, hi) = if low <= high {
        (low, high)
    } else {
        (high, low)
    };
    let k_min = ((lo - midi) / 12.0).ceil() as i32;
    let k_max = ((hi - midi) / 12.0).floor() as i32;
    let k = if k_min <= k_max {
        0i32.clamp(k_min, k_max)
    } else {
        (((lo + hi) * 0.5 - midi) / 12.0).round() as i32
    };
    midi + 12.0 * f64::from(k)
}

/// Folds `midi` by integer octaves to minimize leap distance to `target`, subject to
/// optional `[low, high]` bounds.
pub fn fold_closest(midi: f64, target: f64, low: Option<f64>, high: Option<f64>) -> f64 {
    let k_ideal = ((target - midi) / 12.0).round() as i32;
    let k = match (low, high) {
        (Some(a), Some(b)) => {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let k_min = ((lo - midi) / 12.0).ceil() as i32;
            let k_max = ((hi - midi) / 12.0).floor() as i32;
            if k_min <= k_max {
                k_ideal.clamp(k_min, k_max)
            } else {
                (((lo + hi) * 0.5 - midi) / 12.0).round() as i32
            }
        }
        (Some(lo), None) => k_ideal.max(((lo - midi) / 12.0).ceil() as i32),
        (None, Some(hi)) => k_ideal.min(((hi - midi) / 12.0).floor() as i32),
        (None, None) => k_ideal,
    };
    midi + 12.0 * f64::from(k)
}

/// Pitch of a `^n` degree note over `chord`; see the module documentation.
pub fn degree_midi(
    chord: &ChordSpec,
    key: Option<KeySignature>,
    degree: i8,
    accidental: i8,
    octave: i8,
) -> f64 {
    let z = degree as i32 - 1;
    let step = z.rem_euclid(7) as u8;
    let octaves_up = z.div_euclid(7);
    let root = chord.root.semitone();
    let interval = chord_member(chord, step).unwrap_or_else(|| key_step(root, key, step));
    ((octave as i32 + 1 + octaves_up) * 12 + root as i32 + interval as i32 + accidental as i32)
        as f64
}

/// The chord's member in the interval class of `step` (0 = root, 2 = third,
/// 4 = fifth, 6 = seventh, 1/3/5 = ninth/eleventh/thirteenth), in semitones
/// above the root within one octave.
fn chord_member(chord: &ChordSpec, step: u8) -> Option<u8> {
    let ints = &chord.intervals_semitones;
    let has = |i: u8| ints.contains(&i);
    let first = |candidates: &[u8]| candidates.iter().copied().find(|i| has(*i));
    let dim7 = has(3) && has(6) && has(9) && !has(10) && !has(11);
    match step {
        0 => Some(0),
        1 => first(&[14, 13, 15])
            .map(|i| i - 12)
            .or_else(|| first(&[2, 1])),
        2 => first(&[4, 3]),
        3 => first(&[17, 18]).map(|i| i - 12).or_else(|| first(&[5])),
        4 => first(&[7, 6, 8]),
        5 => first(&[21, 20])
            .map(|i| i - 12)
            .or_else(|| (has(9) && !dim7).then_some(9)),
        6 => first(&[10, 11]).or_else(|| dim7.then_some(9)),
        _ => None,
    }
}

/// `step` scale steps above `root` in the key's scale, in semitones within one
/// octave. A root outside the scale counts from the scale tone below it.
fn key_step(root: u8, key: Option<KeySignature>, step: u8) -> u8 {
    let key = key.unwrap_or(KeySignature {
        root: PitchClass::C,
        mode: KeyMode::Major,
    });
    let tonic = key.root.semitone();
    let pcs: Vec<u8> = key
        .mode
        .intervals_semitones()
        .iter()
        .map(|i| (tonic + i) % 12)
        .collect();
    let at = (0..pcs.len())
        .min_by_key(|&i| (root + 12 - pcs[i]) % 12)
        .unwrap_or(0);
    let target = pcs[(at + step as usize) % pcs.len()];
    (target + 12 - root) % 12
}

/// Ids of the voicings and tones of one place of one part, derived from the
/// part, the place and the position inside it, so that editing one part or one
/// bar leaves every other id alone.
struct IdScope {
    seed: u64,
}

impl IdScope {
    fn new(part: &str, scope: &str) -> Self {
        let mut seed = FNV_OFFSET;
        fnv(&mut seed, part.as_bytes());
        fnv(&mut seed, &[0xff]);
        fnv(&mut seed, scope.as_bytes());
        Self { seed }
    }

    fn id(&self, kind: u8, rel: i64, ordinal: u32, tone: u32) -> DefId {
        let mut h = self.seed;
        fnv(&mut h, &[kind]);
        fnv(&mut h, &rel.to_le_bytes());
        fnv(&mut h, &ordinal.to_le_bytes());
        fnv(&mut h, &tone.to_le_bytes());
        // The top bits stay clear: `mz desk` numbers its live tones there.
        DefId((h >> 4).max(1))
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// Where a pattern is placed inside a part.
pub(crate) struct Placement<'a> {
    pub part: &'a str,
    /// Names the place within the part (declaration and section occurrence,
    /// or override); the root of every id placed there.
    pub scope: &'a str,
    pub start: ScoreTick,
    /// Notes that start here or later do not fit.
    pub end: ScoreTick,
    pub spine: &'a FormSpine,
    /// Optional octave-window / closest-voicing policy from the enclosing `PartBody`.
    pub voicing: Option<DegreeVoicing>,
}

/// A pattern placed in a part.
#[derive(Default)]
pub(crate) struct Placed {
    /// The notes that fit, at absolute ticks, with degrees resolved.
    pub notes: Vec<PatternNote>,
    pub gestures: Vec<ScoreGesture>,
    pub events: Vec<ScoreEvent>,
    pub metas: BTreeMap<DefId, TonePerformanceMeta>,
    pub tone_sources: BTreeMap<DefId, muz_types::SourceLocation>,
    /// Originating pitch expression when supplied by a numeric or pitch argument.
    pub tone_pitch_sources: BTreeMap<DefId, muz_types::SourceLocation>,
    /// Expression and ordered call sites of composed patterns.
    pub tone_calls: BTreeMap<DefId, Vec<muz_types::SourceLocation>>,
    /// Voicings whose tie leads nowhere: they ring on (see [`let_ring`]).
    pub ringing: Vec<DefId>,
    /// Whether notes started at or after the end of the place.
    pub dropped_notes: bool,
    /// Onsets of degree notes placed where no chord is active.
    pub chordless: Vec<ScoreTick>,
    /// The [`PatternNote::scope`] of every tone whose note has one.
    pub tone_scopes: BTreeMap<DefId, u32>,
}

/// Places `pat` with its tick 0 at `pl.start`.
pub(crate) fn place(pat: &PatternVal, pl: &Placement) -> Placed {
    let mut out = Placed::default();
    // Track smooth closest-voicing centroid across onsets in chronological order.
    let mut prev_center: Option<f64> = None;
    let mut cur_onset: Option<i64> = None;
    let mut cur_sum = 0.0_f64;
    let mut cur_count = 0usize;
    let mut indices: Vec<usize> = (0..pat.notes.len()).collect();
    indices.sort_by_key(|&i| (pat.notes[i].at_ticks, i));
    for idx in indices {
        let n = &pat.notes[idx];
        let at = ScoreTick(pl.start.0 + n.at_ticks);
        if at >= pl.end {
            out.dropped_notes = true;
            continue;
        }
        if cur_onset != Some(at.0) {
            if cur_count > 0 {
                prev_center = Some(cur_sum / cur_count as f64);
                cur_sum = 0.0;
                cur_count = 0;
            }
            cur_onset = Some(at.0);
        }
        let mut n = n.clone();
        n.at_ticks = at.0;
        if let PitchSpec::Degree {
            degree,
            accidental,
            octave,
            shift_st,
            voicing,
        } = n.pitch
        {
            match pl.spine.chord_at(pl.part, at) {
                Some(chord) => {
                    let raw = degree_midi(chord, pl.spine.key_at(at), degree, accidental, octave)
                        + shift_st;
                    let folded = match voicing.or(pl.voicing) {
                        Some(DegreeVoicing::Window { low, high }) => fold_to_window(raw, low, high),
                        Some(DegreeVoicing::Closest { center, low, high }) => {
                            let target = prev_center.unwrap_or(center);
                            let p = fold_closest(raw, target, low, high);
                            cur_sum += p;
                            cur_count += 1;
                            p
                        }
                        None => raw,
                    };
                    n.pitch = PitchSpec::Midi(folded);
                }
                None => {
                    out.chordless.push(at);
                    continue;
                }
            }
        }
        out.notes.push(n);
    }
    out.gestures = pat
        .gestures
        .iter()
        .cloned()
        .filter_map(|mut g| {
            g.shift(pl.start.0);
            match &mut g {
                // A lane is cut where the place ends.
                ScoreGesture::Lane(lane) => {
                    lane.clip(ScoreTick(i64::MIN), pl.end);
                    (!lane.points.is_empty()).then_some(g)
                }
                // A control at the very end (a pedal lift, a reset) still belongs
                // to this place.
                _ => (g.start() <= pl.end).then_some(g),
            }
        })
        .collect();
    build_events(pl, &mut out);
    out
}

fn same_pitch(a: &PitchSpec, b: &PitchSpec) -> bool {
    match (a, b) {
        (PitchSpec::Midi(x), PitchSpec::Midi(y)) => (x - y).abs() < 1e-9,
        _ => a == b,
    }
}

/// One voicing already built, for linking ties and slurs into later ones.
struct Built {
    start: i64,
    end: i64,
    /// Tone id, pitch and whether the note is tied onward.
    tones: Vec<(DefId, PitchSpec, bool)>,
    /// Whether a later slurred note that overlaps it has taken over each tone's voice.
    taken: Vec<bool>,
}

/// Groups placed notes into voicings and links ties and slurs.
///
/// A note tied onward (`~`) continues into a note of the same pitch that starts
/// where it ends. A slurred note, or the note after a tie to a different pitch,
/// continues from the tone in the same position of the voicing that ends where
/// it starts. A slurred note that nothing ends at instead continues a voicing it
/// overlaps: one started at the part's latest onset before it, still sounding
/// in that position (no other slur took that tone over), the one that ends
/// soonest; it cuts that tone off. When a voicing started at that latest onset
/// has already ended, the slur follows a rest and joins nothing, so it never
/// cuts off an unrelated held note. A tie with nothing starting where the note
/// ends rings on.
fn build_events(pl: &Placement, out: &mut Placed) {
    let ids = IdScope::new(pl.part, pl.scope);
    let notes = &out.notes;
    let onsets: BTreeSet<i64> = notes.iter().map(|n| n.at_ticks).collect();
    let end_of = |n: &PatternNote| n.at_ticks + n.dur_ticks.max(1);
    let rings = |n: &PatternNote| n.tie && !onsets.contains(&end_of(n));
    let mut groups: BTreeMap<(i64, u64, i64, bool), Vec<usize>> = BTreeMap::new();
    for (i, n) in notes.iter().enumerate() {
        groups
            .entry((n.at_ticks, n.voicing_group, n.dur_ticks.max(1), rings(n)))
            .or_default()
            .push(i);
    }
    let mut built: Vec<Built> = Vec::new();
    let mut ordinal = 0u32;
    let mut last_at: Option<i64> = None;
    for ((at, _, _, ring), members) in groups {
        if last_at == Some(at) {
            ordinal += 1;
        } else {
            ordinal = 0;
            last_at = Some(at);
        }
        let rel = at - pl.start.0;
        let voicing_id = ids.id(1, rel, ordinal, 0);
        let first = &notes[members[0]];
        let dur = ScoreTick(first.dur_ticks.max(1));
        // Voicings that end where this one starts, latest first.
        let before: Vec<&Built> = built.iter().rev().filter(|b| b.end == at).collect();
        // Otherwise a slur joins a voicing started at the latest onset before this
        // one, unless it follows a rest (see above).
        let latest = built.iter().map(|b| b.start).filter(|&s| s < at).max();
        let after_rest = built.iter().any(|b| Some(b.start) == latest && b.end < at);
        let mut took: Vec<(usize, usize)> = Vec::new();
        let starting_here = |pitch: &PitchSpec| {
            notes
                .iter()
                .any(|m| m.at_ticks == at && same_pitch(&m.pitch, pitch))
        };
        let tie_elsewhere = before.first().is_some_and(|b| {
            b.tones
                .iter()
                .any(|(_, p, tied)| *tied && !starting_here(p))
        });
        let mut tones = Vec::with_capacity(members.len());
        let mut record = Vec::with_capacity(members.len());
        for (k, &i) in members.iter().enumerate() {
            let n = &notes[i];
            let id = ids.id(2, rel, ordinal, k as u32);
            let tied_into = before.iter().find_map(|b| {
                b.tones
                    .iter()
                    .find(|(_, p, tied)| *tied && same_pitch(p, &n.pitch))
                    .map(|(t, _, _)| *t)
            });
            let from = tied_into.or_else(|| {
                if let Some(b) = before.first().filter(|_| n.slur || tie_elsewhere) {
                    b.tones.get(k).map(|t| t.0)
                } else if n.slur && before.is_empty() && !after_rest {
                    let (j, b) = built
                        .iter()
                        .enumerate()
                        .filter(|(_, b)| {
                            Some(b.start) == latest && b.end > at && b.taken.get(k) == Some(&false)
                        })
                        .min_by_key(|(j, b)| (b.end, std::cmp::Reverse(*j)))?;
                    took.push((j, k));
                    Some(b.tones[k].0)
                } else {
                    None
                }
            });
            tones.push(ToneAtom {
                id,
                pitch: n.pitch.clone(),
                velocity: n.velocity,
                tie_from: from.map(|prev_tone| TieFrom {
                    prev_tone,
                    glide: Seconds(n.glide_s),
                }),
            });
            record.push((id, n.pitch.clone(), n.tie));
            if let Some(source) = &n.source {
                out.tone_sources.insert(id, source.into());
            }
            if let Some(loc) = &n.calls.pitch_source {
                out.tone_pitch_sources.insert(id, loc.into());
            }
            if !n.calls.sites.is_empty() {
                out.tone_calls
                    .insert(id, n.calls.sites.iter().map(Into::into).collect());
            }
            if let Some(scope) = n.scope {
                out.tone_scopes.insert(id, scope);
            }
            if !n.articulation.is_empty()
                || !n.vocal.is_empty()
                || !n.tags.is_empty()
                || !n.express.is_empty()
                || !n.cc.is_empty()
                || n.bend.is_some()
                || n.ks.is_some()
            {
                out.metas.insert(
                    id,
                    TonePerformanceMeta {
                        articulation_span: n.articulation_span,
                        articulation: (!n.articulation.is_empty()).then(|| n.articulation.clone()),
                        tags: n.tags.clone(),
                        vocal: n.vocal.clone(),
                        express: n.express.clone(),
                        cc: n.cc.clone(),
                        bend_semitones: n.bend,
                        keyswitch: n.ks,
                    },
                );
            }
        }
        if ring {
            out.ringing.push(voicing_id);
        }
        for (j, k) in took {
            built[j].taken[k] = true;
        }
        built.push(Built {
            start: at,
            end: at + dur.0,
            taken: vec![false; record.len()],
            tones: record,
        });
        let gate = members
            .iter()
            .map(|&i| notes[i].gate)
            .fold(first.gate, f32::max);
        out.events.push(ScoreEvent::Voicing {
            voicing_id,
            at: ScoreTick(at),
            dur,
            tones,
            gate,
        });
    }
}

/// Cuts every voicing that starts before `start` and is still held at it so it
/// ends at `start` (`override ... [incoming = clip]`). Its sounding part never
/// grows: the gate is lowered when it would reach past `start`.
pub(crate) fn clip_incoming(events: &mut [ScoreEvent], start: ScoreTick) {
    for ev in events {
        let ScoreEvent::Voicing { at, dur, gate, .. } = ev;
        if *at < start && at.0 + dur.0 > start.0 {
            let clipped = start.0 - at.0;
            let sounding = (f64::from(*gate) * dur.0 as f64).min(clipped as f64);
            *gate = (sounding / clipped as f64) as f32;
            *dur = ScoreTick(clipped);
        }
    }
}

/// [`clip_incoming`] for the notes of a pattern value.
pub(crate) fn clip_incoming_notes(notes: &mut [PatternNote], start: ScoreTick) {
    for n in notes {
        if n.at_ticks < start.0 && n.at_ticks + n.dur_ticks > start.0 {
            let clipped = start.0 - n.at_ticks;
            let sounding = (f64::from(n.gate) * n.dur_ticks as f64).min(clipped as f64);
            n.gate = (sounding / clipped as f64) as f32;
            n.dur_ticks = clipped;
        }
    }
}

/// Lets ringing voicings of one part sound on: each continues into a tone of
/// the same pitch that starts where it ends (a tie across places), or else
/// sounds until the part's next onset, or until `ring_end` when nothing
/// follows. `events` must be sorted by onset.
pub(crate) fn let_ring(events: &mut [ScoreEvent], ringing: &BTreeSet<DefId>, ring_end: ScoreTick) {
    enum Plan {
        Tie {
            next: usize,
            links: Vec<(usize, DefId)>,
        },
        Extend(ScoreTick),
    }
    let mut plans: Vec<(usize, Plan)> = Vec::new();
    for (i, ev) in events.iter().enumerate() {
        let ScoreEvent::Voicing {
            voicing_id,
            at,
            dur,
            tones,
            ..
        } = ev;
        if !ringing.contains(voicing_id) {
            continue;
        }
        let written_end = at.0 + dur.0;
        let next_at = events
            .iter()
            .map(|e| match e {
                ScoreEvent::Voicing { at, .. } => at.0,
            })
            .filter(|t| *t >= written_end)
            .min();
        if next_at == Some(written_end) {
            for (j, next) in events.iter().enumerate() {
                let ScoreEvent::Voicing {
                    at: next_at,
                    tones: next_tones,
                    ..
                } = next;
                if next_at.0 != written_end {
                    continue;
                }
                let links: Vec<(usize, DefId)> = next_tones
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.tie_from.is_none())
                    .filter_map(|(k, t)| {
                        tones
                            .iter()
                            .find(|p| same_pitch(&p.pitch, &t.pitch))
                            .map(|p| (k, p.id))
                    })
                    .collect();
                if !links.is_empty() {
                    plans.push((i, Plan::Tie { next: j, links }));
                }
            }
            continue;
        }
        let until = next_at.map_or(ring_end, ScoreTick);
        if until.0 > written_end {
            plans.push((i, Plan::Extend(until)));
        }
    }
    for (i, plan) in plans {
        match plan {
            Plan::Extend(until) => {
                let ScoreEvent::Voicing { at, dur, gate, .. } = &mut events[i];
                *dur = ScoreTick(until.0 - at.0);
                *gate = 1.0;
            }
            Plan::Tie { next, links } => {
                let ScoreEvent::Voicing { tones, .. } = &mut events[next];
                for (k, prev_tone) in links {
                    tones[k].tie_from = Some(TieFrom {
                        prev_tone,
                        glide: Seconds(0.0),
                    });
                }
            }
        }
    }
}

/// A note held by a fermata: from `start` to `end`, time runs `factor` times
/// slower.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hold {
    pub start: ScoreTick,
    pub end: ScoreTick,
    pub factor: f64,
}

/// The holds of the fermatas among `events`, whose tones' performance data
/// is `metas`: each note marked `@fermata` holds for its written length.
pub fn fermata_holds(
    events: &[ScoreEvent],
    metas: &BTreeMap<DefId, TonePerformanceMeta>,
) -> Vec<Hold> {
    let mut out = Vec::new();
    for ScoreEvent::Voicing { at, dur, tones, .. } in events {
        let factor = tones
            .iter()
            .filter_map(|t| metas.get(&t.id)?.articulation.as_deref())
            .filter_map(note_fermata)
            .reduce(f64::max);
        if let Some(factor) = factor
            && factor > 1.0
            && dur.0 > 0
        {
            out.push(Hold {
                start: *at,
                end: ScoreTick(at.0 + dur.0),
                factor,
            });
        }
    }
    out
}

/// Slows the tempo of `spine` under each hold, so that every part holds there
/// together: the tempo in force is divided by the hold's factor from its start
/// to its end. Where holds overlap the largest factor wins. Holds past the
/// last section (in the tail) do not change the tempo.
pub fn apply_holds(spine: &mut FormSpine, holds: &[Hold]) {
    use muz_types::TempoCurve;
    for sec in &mut spine.sections {
        let (s, e) = (sec.span.start, sec.span.end);
        let mut cuts: Vec<ScoreTick> = holds
            .iter()
            .filter(|h| h.end > s && h.start < e)
            .flat_map(|h| [h.start.max(s), h.end.min(e)])
            .collect();
        if cuts.is_empty() {
            continue;
        }
        let factor_at = |t: ScoreTick| {
            holds
                .iter()
                .filter(|h| h.start <= t && t < h.end && t < e)
                .map(|h| h.factor)
                .fold(1.0_f64, f64::max)
        };
        // The section's tempo as breakpoints covering it from its start.
        let points: Vec<(ScoreTick, f64, bool)> = match &sec.tempo {
            TempoCurve::ConstantBpm(b) => vec![(s, *b, false)],
            TempoCurve::LinearRamp { start_bpm, end_bpm } => {
                vec![(s, *start_bpm, true), (e, *end_bpm, false)]
            }
            TempoCurve::PiecewisePoints(pts) if pts.is_empty() => vec![(s, 120.0, false)],
            TempoCurve::PiecewisePoints(pts) => {
                let mut v = Vec::with_capacity(pts.len() + 1);
                if pts[0].0 > s {
                    v.push((s, pts[0].1, false));
                }
                v.extend(pts.iter().copied());
                v
            }
        };
        let tempo_at = |t: ScoreTick| -> (f64, bool) {
            let idx = points.partition_point(|p| p.0 <= t);
            let Some(i) = idx.checked_sub(1) else {
                return (points[0].1, false);
            };
            let (t0, b0, smooth) = points[i];
            match points.get(i + 1) {
                Some(&(t1, b1, _)) if smooth && t1 > t0 => (
                    b0 + (b1 - b0) * (t.0 - t0.0) as f64 / (t1.0 - t0.0) as f64,
                    true,
                ),
                Some(_) => (b0, smooth),
                None => (b0, false),
            }
        };
        cuts.extend(points.iter().map(|p| p.0));
        cuts.sort();
        cuts.dedup();
        let mut out: Vec<(ScoreTick, f64, bool)> = Vec::with_capacity(cuts.len() + 4);
        let mut prev: Option<(ScoreTick, f64, bool)> = None;
        for &x in &cuts {
            let (bpm, smooth) = tempo_at(x);
            let f = factor_at(x);
            // A ramp running into a change of factor ends at its own level,
            // one tick before the change.
            if let Some((px, pf, true)) = prev
                && pf != f
                && x.0 - 1 > px.0
            {
                out.push((ScoreTick(x.0 - 1), bpm / pf, false));
            }
            out.push((x, bpm / f, smooth));
            prev = Some((x, f, smooth));
        }
        sec.tempo = TempoCurve::PiecewisePoints(out);
    }
}
