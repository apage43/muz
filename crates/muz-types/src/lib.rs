//! Foundational dimensional units, exact musical/continuous time, three-tuple
//! provenance identities, `DeviceSpec` schemas, causal `RenderHorizon` tiers,
//! and typed gate/interchange/diagnostic records for `muz2` (`mz`).
//!
//! Core copy types compile under `#![no_std]` with zero heap allocator so
//! `muz-rt` shares exact types with the compiler and workspace daemon.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

use serde::{Deserialize, Serialize};

/// Canonical musical resolution: `960,000` ticks per quarter note.
/// Divides all standard tuplets (2, 3, 4, 5, 6, 8, 10, 12, 15, 16, 20, 24, 32, 64, 128)
/// and sample-accurate rational offsets without floating-point drift.
pub const CANONICAL_PPQ: i64 = 960_000;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ScoreTick(pub i64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuarterBeats(pub f64);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct BarPos {
    pub bar: u32,
    pub offset: ScoreTick,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Seconds(pub f64);

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SongTime(pub f64);

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Hz(pub f32);

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Db(pub f32);

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Ratio(pub f32);

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Bpm(pub f64);

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Semitones(pub f64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TickSpan {
    pub start: ScoreTick,
    pub end: ScoreTick,
}

impl TickSpan {
    /// Project a rational coordinate onto this span, rounding the boundary
    /// once to the nearest tick. Positions outside the span allow pickups
    /// and releases. Round ties toward the later tick.
    pub fn boundary(self, numerator: i64, denominator: i64) -> Result<ScoreTick, &'static str> {
        if denominator <= 0 || self.end <= self.start {
            return Err("a subdivision needs a positive span and divisor");
        }
        let width = i128::from(self.end.0) - i128::from(self.start.0);
        let d = i128::from(denominator);
        let offset = (width * i128::from(numerator) + d / 2).div_euclid(d);
        i64::try_from(i128::from(self.start.0) + offset)
            .map(ScoreTick)
            .map_err(|_| "score tick overflow")
    }

    /// The half-open interval between two cumulative boundaries. Adjacent
    /// calls with a shared endpoint always meet on the same tick.
    pub fn partition(self, first: i64, last: i64, count: i64) -> Result<Self, &'static str> {
        let start = self.boundary(first, count)?;
        let end = self.boundary(last, count)?;
        if end <= start {
            return Err("a subdivision must last at least one tick");
        }
        Ok(Self { start, end })
    }
}

impl ScoreTick {
    pub const ZERO: Self = Self(0);

    pub const fn from_beats_exact(numer: i64, denom: i64) -> Result<Self, &'static str> {
        if denom <= 0 {
            return Err("beat denominator must be positive");
        }
        let Some(prod) = numer.checked_mul(CANONICAL_PPQ) else {
            return Err("score tick overflow");
        };
        if prod % denom != 0 {
            return Err("subdivision does not divide canonical PPQ");
        }
        Ok(Self(prod / denom))
    }

    pub fn to_beats(self) -> QuarterBeats {
        QuarterBeats(self.0 as f64 / CANONICAL_PPQ as f64)
    }

    pub const fn checked_add(self, rhs: Self) -> Result<Self, &'static str> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Ok(Self(v)),
            None => Err("score tick overflow"),
        }
    }

    pub const fn checked_sub(self, rhs: Self) -> Result<Self, &'static str> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Ok(Self(v)),
            None => Err("score tick underflow"),
        }
    }
}

/// Real-time transport window mapping exact `ScoreTick` bounds to audio frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportSlice {
    pub start_tick: ScoreTick,
    pub end_tick: ScoreTick,
    pub start_frame: u64,
    pub frames: u32,
}

impl TransportSlice {
    pub fn start_beat(self) -> QuarterBeats {
        self.start_tick.to_beats()
    }

    pub fn end_beat(self) -> QuarterBeats {
        self.end_tick.to_beats()
    }
}

// ============================================================================
// Identifiers & Dense Real-Time Indices
// ============================================================================

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct DefId(pub u64);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct SemanticHash(pub u64);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct NodeId(pub u32);

/// Dense compile-time/load-time parameter index; replaces string lookups in audio callbacks.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ParamIdx(pub u16);

/// Compile-time placeholder for an `ExternalPlugin` automation target whose real `ParamIdx`
/// is resolved against the loaded plugin descriptor at runtime via `node_path`'s parameter suffix.
pub const UNRESOLVED_EXTERNAL_PARAM: ParamIdx = ParamIdx(u16::MAX);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Meter {
    pub beats: u8,
    pub unit: u8,
}

impl Meter {
    pub const fn bar_ticks(self) -> ScoreTick {
        ScoreTick((self.beats as i64 * CANONICAL_PPQ * 4) / self.unit as i64)
    }
}

/// One bar of the form: where it starts and ends and the meter it is counted
/// in. A bar can be shorter than its meter: a pickup, or the last bar of a
/// part-local meter that the section cuts off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Bar {
    pub start: ScoreTick,
    pub end: ScoreTick,
    pub meter: Meter,
}

impl Bar {
    pub const fn ticks(self) -> i64 {
        self.end.0 - self.start.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PitchClass {
    C,
    Cs,
    D,
    Eb,
    E,
    F,
    Fs,
    G,
    Ab,
    A,
    Bb,
    B,
}

impl PitchClass {
    pub const fn semitone(self) -> u8 {
        match self {
            Self::C => 0,
            Self::Cs => 1,
            Self::D => 2,
            Self::Eb => 3,
            Self::E => 4,
            Self::F => 5,
            Self::Fs => 6,
            Self::G => 7,
            Self::Ab => 8,
            Self::A => 9,
            Self::Bb => 10,
            Self::B => 11,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StrumDirection {
    Down,
    Up,
}

/// Explicit per-tone/per-string continuation edge, orthogonal to `Voicing` onset groups.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TieFrom {
    pub prev_tone: DefId,
    pub glide: Seconds,
}

/// Bowed or plucked string articulation stroke.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StringStroke {
    Legato,
    Detache,
    Martele,
    Marcato,
    Staccato,
    Spiccato,
    Sautille,
    Ricochet(u8),
    Loure,
    TremoloMeasured,
    TremoloUnmeasured,
    ColLegnoBattuto,
    ColLegnoTratto,
    Pizzicato,
    SnapPizzicato,
    LeftHandPizzicato,
}

/// Right-hand bow direction or retake instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BowDirection {
    #[default]
    Auto,
    Down,
    Up,
    Retake,
}

/// Bow sounding-point region along the string.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StringContactZone {
    #[default]
    Auto,
    Ordinario,
    SulPonticello,
    SulTasto,
    Flautando,
}

/// Left-hand string selection constraint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StringConstraint {
    #[default]
    Auto,
    Required(u8),
    Prefer(u8),
    Open,
    Stopped,
}

/// Natural or artificial harmonic touch instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StringHarmonic {
    #[default]
    None,
    Natural(u8),
    Artificial(u8),
}

impl StringHarmonic {
    /// Sounding partial above the stopped fundamental (above the open string for natural harmonics).
    pub const fn partial(self) -> u8 {
        match self {
            Self::None => 1,
            Self::Natural(0 | 1) => 2,
            Self::Natural(n) if n > 8 => 8,
            Self::Natural(n) => n,
            Self::Artificial(0..=3) => 6,
            Self::Artificial(4) => 5,
            Self::Artificial(5) => 4,
            Self::Artificial(6) => 7,
            Self::Artificial(_) => 3,
        }
    }
}

/// Per-note vibrato policy override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StringVibratoMode {
    #[default]
    Auto,
    Senza,
    Molto,
}

/// Bridge mute state transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StringMuteState {
    #[default]
    Inherit,
    Off,
    On,
}

/// Orthogonal typed string technique payload replacing mandatory keyswitches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StringTechnique {
    pub stroke: Option<StringStroke>,
    pub bow_dir: BowDirection,
    pub contact_zone: StringContactZone,
    pub string_constraint: StringConstraint,
    pub harmonic: StringHarmonic,
    pub vibrato_mode: StringVibratoMode,
    pub mute: StringMuteState,
    pub bow_span_id: u32,
}

/// Target addressing for string-instrument lane ramps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum StringLaneTarget {
    AllPlayers,
    Player(u16),
    String {
        player: u16,
        string: u8,
    },
    /// A device parameter on the physical owner(s) of the named authored tone.
    Tone(DefId),
    /// A canonical note-expression parameter on the same owner(s).
    ToneExpression(DefId),
}

/// Sample-accurate performance gesture consumed directly by `muz-rt` kernels without MIDI-1 quantization.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum GestureKind {
    NoteOn {
        voice_slot: u16,
        voicing_id: DefId,
        tone_id: DefId,
        pitch_midi: f64,
        velocity: f32,
    },
    NoteGlide {
        voice_slot: u16,
        voicing_id: DefId,
        tone_id: DefId,
        /// The tone this event requests to continue on this slot.
        predecessor_tone_id: DefId,
        target_pitch_midi: f64,
        glide_frames: u32,
        velocity: f32,
    },
    NoteOff {
        voice_slot: u16,
        tone_id: DefId,
        release_velocity: f32,
    },
    VoiceExpression {
        voice_slot: u16,
        param: ParamIdx,
        value: f32,
    },
    VoiceExpressionRamp {
        voice_slot: u16,
        param: ParamIdx,
        target: f32,
        duration_frames: u32,
    },
    StringTechniqueSet {
        tone_id: DefId,
        technique: StringTechnique,
    },
    StringLaneRamp {
        target: StringLaneTarget,
        param: ParamIdx,
        value: f32,
        duration_frames: u32,
    },
    StringBowTurn {
        tone_id: DefId,
        direction: BowDirection,
    },
    ParamSet {
        param: ParamIdx,
        value: f32,
    },
    ParamLinearRamp {
        param: ParamIdx,
        target: f32,
        duration_frames: u32,
    },
    ControlChange {
        cc: u8,
        value: f32,
    },
    PitchBend {
        semitones: f32,
    },
    Keyswitch {
        key: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GestureEvent {
    pub sample_offset: u32,
    pub kind: GestureKind,
}

/// Four-tier frame-bounded causal horizon governing section renders, seeking, and stem memoization.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum RenderHorizon {
    /// Mathematically exact after `frames` of input history (FIR convolution, pure delay, unlooped samples).
    ExactFiniteHistory { frames: u64 },
    /// Exact restore from a flat engine-owned `SnapshotBlob` arena bound to `prefix_digest` and `sample_rate`.
    ExactCheckpoint {
        prefix_digest: u64,
        max_interval_frames: u64,
    },
    /// Opaque external plugin (CLAP/VST3) memoized via bounded LRU MZSTEM01 stem cache keyed by `input_digest`.
    OpaqueCachedStem { input_digest: u64 },
    /// Fast audition pre-roll approximation (`--preview` only; never permitted for final master delivery).
    ApproximateAudition {
        pre_roll_frames: u64,
        noise_floor_db: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BoundaryPolicy {
    ForbidCrossingSustains,
    ClipIncomingSustainsAtStart,
}

/// Multi-client daemon mutation/transport fence `(client_id, lease_epoch, expected_revision, op_id)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FencedCommand {
    pub client_id: u64,
    pub lease_epoch: u64,
    pub expected_revision: u64,
    pub op_id: u64,
}

// ============================================================================
// Alloc-Backed Metadata, Schemas, Lenses, & Typed Verification Outputs
// ============================================================================

#[cfg(feature = "alloc")]
mod schema {
    use super::*;
    use alloc::{borrow::ToOwned, boxed::Box, collections::BTreeMap, string::String, vec::Vec};

    /// Distinguishes sibling occurrences of a shared definition (`seq([place("a", motif), place("b", motif)])`).
    #[derive(
        Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    )]
    pub struct OccurrencePath(pub Vec<String>);

    /// Line-shift-invariant span table separated from semantic AST hashes.
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SourceSpanTable {
        pub spans: BTreeMap<DefId, ByteSpan>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct ChordSpec {
        pub symbol: String,
        pub root: PitchClass,
        pub intervals_semitones: Vec<u8>,
        pub bass: PitchClass,
    }

    impl ChordSpec {
        pub fn pitch_classes(&self) -> Vec<u8> {
            let r = self.root.semitone();
            self.intervals_semitones
                .iter()
                .map(|i| (r + i) % 12)
                .collect()
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum TempoCurve {
        ConstantBpm(f64),
        /// Tempo moving linearly in beats from `start_bpm` at the section start
        /// to `end_bpm` at its end; the same law as a two-point
        /// [`TempoCurve::PiecewisePoints`] ramp. The compiler lowers
        /// `ramp(a -> b)` to `PiecewisePoints`, so this variant only arrives
        /// from other producers.
        LinearRamp {
            start_bpm: f64,
            end_bpm: f64,
        },
        /// Piecewise tempo breakpoints `(tick, bpm, smooth_ramp)`.
        /// When `smooth_ramp` is `true`, tempo ramps linearly to the next breakpoint;
        /// when `false`, tempo holds constant until the next breakpoint.
        PiecewisePoints(Vec<(ScoreTick, f64, bool)>),
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct SectionSpine {
        pub id: String,
        pub span: TickSpan,
        /// Meter of the first bar.
        pub meter: Meter,
        pub tempo: TempoCurve,
        /// Chord changes in time order. `None` is a written `NC` / `-`: no
        /// chord is active from that tick until the next change.
        pub harmony: Vec<(ScoreTick, Option<ChordSpec>)>,
        /// Meter changes inside the section, each at the start of a bar.
        #[serde(default)]
        pub meter_changes: Vec<(ScoreTick, Meter)>,
    }

    impl SectionSpine {
        /// The tempo in force at the end of the section.
        pub fn final_bpm(&self) -> f64 {
            match &self.tempo {
                TempoCurve::ConstantBpm(bpm) => *bpm,
                TempoCurve::LinearRamp { end_bpm, .. } => *end_bpm,
                TempoCurve::PiecewisePoints(points) => points.last().map_or(120.0, |p| p.1),
            }
        }

        /// Meter in force at `tick` inside this section.
        pub fn meter_from(&self, tick: ScoreTick) -> Meter {
            let idx = self.meter_changes.partition_point(|(t, _)| *t <= tick);
            idx.checked_sub(1)
                .map_or(self.meter, |i| self.meter_changes[i].1)
        }

        /// The bar table: bars laid end to end from the section start, each in
        /// the meter in force where it starts. A bar ends early where a meter
        /// change or the section end cuts it.
        pub fn bars(&self) -> Vec<Bar> {
            self.bars_in(None)
        }

        /// The number of bars in [`SectionSpine::bars`], without building the table.
        pub fn bar_count(&self) -> usize {
            let mut count = 0;
            let mut cursor = self.span.start.0;
            while cursor < self.span.end.0 {
                let next_change = self
                    .meter_changes
                    .iter()
                    .find(|(t, _)| t.0 > cursor)
                    .map_or(self.span.end.0, |(t, _)| t.0.min(self.span.end.0));
                let bar = self.meter_from(ScoreTick(cursor)).bar_ticks().0.max(1);
                count += ((next_change - cursor - 1) / bar + 1) as usize;
                cursor = next_change;
            }
            count
        }

        /// The bar table counted in `meter` instead of the section's own meters.
        pub fn bars_in(&self, meter: Option<Meter>) -> Vec<Bar> {
            let mut out = Vec::new();
            let mut cursor = self.span.start;
            while cursor < self.span.end {
                let m = meter.unwrap_or_else(|| self.meter_from(cursor));
                let mut end = (cursor.0 + m.bar_ticks().0.max(1)).min(self.span.end.0);
                if meter.is_none()
                    && let Some(&(t, _)) = self.meter_changes.iter().find(|(t, _)| *t > cursor)
                {
                    end = end.min(t.0);
                }
                out.push(Bar {
                    start: cursor,
                    end: ScoreTick(end),
                    meter: m,
                });
                cursor = ScoreTick(end);
            }
            out
        }
    }

    /// Lexical polymetric or polychordal override sharing the exact piece `ScoreTick` transport.
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct LocalTonalScope {
        pub local_meter: Option<Meter>,
        /// Chord changes as in [`SectionSpine::harmony`]; `None` is `NC`.
        pub local_harmony: Vec<(ScoreTick, Option<ChordSpec>)>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum KeyMode {
        Major,
        Minor,
        Dorian,
        Phrygian,
        Lydian,
        Mixolydian,
        Locrian,
    }

    impl KeyMode {
        pub const fn intervals_semitones(self) -> &'static [u8; 7] {
            match self {
                Self::Major => &[0, 2, 4, 5, 7, 9, 11],
                Self::Minor => &[0, 2, 3, 5, 7, 8, 10],
                Self::Dorian => &[0, 2, 3, 5, 7, 9, 10],
                Self::Phrygian => &[0, 1, 3, 5, 7, 8, 10],
                Self::Lydian => &[0, 2, 4, 6, 7, 9, 11],
                Self::Mixolydian => &[0, 2, 4, 5, 7, 9, 10],
                Self::Locrian => &[0, 1, 3, 5, 6, 8, 10],
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct KeySignature {
        pub root: PitchClass,
        pub mode: KeyMode,
    }

    impl KeySignature {
        pub fn degree_to_midi(&self, degree: i16, accidental_semitones: i8, octave: i8) -> f64 {
            let ints = self.mode.intervals_semitones();
            let idx = (degree as isize).rem_euclid(7) as usize;
            let oct_shift = (degree as isize).div_euclid(7) as i32;
            let base = (octave as i32 + 1 + oct_shift) * 12
                + self.root.semitone() as i32
                + ints[idx] as i32
                + accidental_semitones as i32;
            base as f64
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct FormSpine {
        #[serde(default)]
        pub key: Option<KeySignature>,
        /// Keys of section occurrences declared with their own key
        /// (`key E minor, bridge: G major`), by section id. Every other
        /// section is in `key`.
        #[serde(default)]
        pub section_keys: BTreeMap<String, KeySignature>,
        pub sections: Vec<SectionSpine>,
        /// Part-local meter and harmony, keyed by `(section id, part id)`.
        /// Serialised as a list of `{ section, part, scope }` records, since
        /// formats such as JSON only allow string map keys.
        #[serde(with = "part_overrides_serde")]
        pub part_overrides: BTreeMap<(String, String), LocalTonalScope>,
        /// Length of the pickup bar. When it is not zero the first section is
        /// the pickup ([`PICKUP_SECTION_ID`]), from tick 0 to this length, and
        /// bar 1 of the form starts here.
        #[serde(default)]
        pub pickup_ticks: ScoreTick,
        /// Optional explicit export tail ring-out duration in seconds (`tail 3.5s`).
        #[serde(default)]
        pub tail_s: Option<f64>,
    }

    mod part_overrides_serde {
        use super::LocalTonalScope;
        use alloc::{collections::BTreeMap, string::String, vec::Vec};
        use serde::{Deserialize, Deserializer, Serialize, Serializer};

        #[derive(Serialize)]
        struct EntryRef<'a> {
            section: &'a str,
            part: &'a str,
            scope: &'a LocalTonalScope,
        }

        #[derive(Deserialize)]
        struct Entry {
            section: String,
            part: String,
            scope: LocalTonalScope,
        }

        pub fn serialize<S: Serializer>(
            map: &BTreeMap<(String, String), LocalTonalScope>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            serializer.collect_seq(map.iter().map(|((section, part), scope)| EntryRef {
                section,
                part,
                scope,
            }))
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<BTreeMap<(String, String), LocalTonalScope>, D::Error> {
            let entries = Vec::<Entry>::deserialize(deserializer)?;
            Ok(entries
                .into_iter()
                .map(|e| ((e.section, e.part), e.scope))
                .collect())
        }
    }

    /// Integrate `60 / bpm(u)` over `delta_beats` as BPM ramps linearly from `bpm_a` to `bpm_b`.
    /// Uses the exact analytic logarithm under `std`, and 64-panel composite Simpson's rule
    /// under `no_std + alloc`.
    fn integrate_linear_bpm_ramp(delta_beats: f64, bpm_a: f64, bpm_b: f64) -> f64 {
        if delta_beats <= 0.0 {
            return 0.0;
        }
        let b0 = bpm_a.max(1e-6);
        let b1 = bpm_b.max(1e-6);
        if (b1 - b0).abs() < 1e-9 {
            return delta_beats * 60.0 / b0;
        }
        #[cfg(feature = "std")]
        {
            delta_beats * 60.0 * (b1 / b0).ln() / (b1 - b0)
        }
        #[cfg(not(feature = "std"))]
        {
            const N: usize = 64;
            let db = b1 - b0;
            let mut sum = 1.0 / b0 + 1.0 / b1;
            for i in 1..N {
                let u = i as f64 / N as f64;
                let w = if i % 2 == 0 { 2.0 } else { 4.0 };
                sum += w / (b0 + db * u);
            }
            delta_beats * 60.0 * sum / (3.0 * N as f64)
        }
    }

    /// Name of the section holding a `pickup` bar.
    pub const PICKUP_SECTION: &str = "pickup";
    /// Id of the section holding a `pickup` bar.
    pub const PICKUP_SECTION_ID: &str = "pickup#1";

    /// Length of the ring-out after the last bar when the piece declares no `tail`.
    pub const DEFAULT_TAIL_SECONDS: f64 = 4.5;

    impl FormSpine {
        /// The section holding the pickup bar, when the piece declares one. It
        /// comes before the first section of the form.
        pub fn pickup_section(&self) -> Option<&SectionSpine> {
            self.sections
                .first()
                .filter(|s| self.pickup_ticks.0 > 0 && s.id == PICKUP_SECTION_ID)
        }

        /// Number of the first bar of each section, counting bars across the
        /// form from 1. The pickup bar is bar 0.
        pub fn section_start_bars(&self) -> Vec<u32> {
            let mut next = if self.pickup_section().is_some() {
                0
            } else {
                1
            };
            self.sections
                .iter()
                .map(|s| {
                    let first = next;
                    next += s.bar_count() as u32;
                    first
                })
                .collect()
        }

        /// Where the tail ends: the end of the last section plus the declared
        /// `tail` (or [`DEFAULT_TAIL_SECONDS`]), at the tempo the form ends in.
        pub fn tail_end_tick(&self) -> ScoreTick {
            let Some(last) = self.sections.last() else {
                return ScoreTick::ZERO;
            };
            let tail_s = self.export_tail_seconds();
            let bpm = last.final_bpm();
            let bpm = if bpm.is_finite() && bpm > 0.0 {
                bpm
            } else {
                120.0
            };
            // Rounded by hand: `f64::round` needs `std`.
            let ticks = (tail_s * bpm / 60.0 * CANONICAL_PPQ as f64 + 0.5) as i64;
            ScoreTick(last.span.end.0.saturating_add(ticks))
        }

        /// The key in force at `tick`: its section's own key, else the piece's.
        pub fn key_at(&self, tick: ScoreTick) -> Option<KeySignature> {
            self.section_at(tick)
                .and_then(|s| self.section_keys.get(&s.id).copied())
                .or(self.key)
        }

        /// The section holding `tick`.
        pub fn section_at(&self, tick: ScoreTick) -> Option<&SectionSpine> {
            self.sections
                .iter()
                .find(|s| tick >= s.span.start && tick < s.span.end)
        }

        fn local_meter(&self, section: &SectionSpine, part_id: &str) -> Option<Meter> {
            self.part_overrides
                .get(&(section.id.clone(), part_id.to_owned()))
                .and_then(|ov| ov.local_meter)
        }

        pub fn meter_at(&self, part_id: &str, tick: ScoreTick) -> Option<Meter> {
            let sec = self.section_at(tick)?;
            Some(
                self.local_meter(sec, part_id)
                    .unwrap_or_else(|| sec.meter_from(tick)),
            )
        }

        /// The bars `part_id` counts in `section`: the section's bar table, or
        /// bars of the part's local meter when it declares one.
        pub fn part_bars(&self, part_id: &str, section: &SectionSpine) -> Vec<Bar> {
            section.bars_in(self.local_meter(section, part_id))
        }

        /// The bar of `part_id` holding `tick`, with its number in its section
        /// (from 1).
        pub fn bar_at(&self, part_id: &str, tick: ScoreTick) -> Option<(u32, Bar)> {
            let sec = self.section_at(tick)?;
            let bars = self.part_bars(part_id, sec);
            let idx = bars.partition_point(|b| b.start <= tick).checked_sub(1)?;
            Some((idx as u32 + 1, bars[idx]))
        }

        pub fn chord_at(&self, part_id: &str, tick: ScoreTick) -> Option<&ChordSpec> {
            let sec = self
                .sections
                .iter()
                .find(|s| tick >= s.span.start && tick < s.span.end)?;
            if let Some(ov) = self
                .part_overrides
                .get(&(sec.id.clone(), part_id.to_owned()))
                && !ov.local_harmony.is_empty()
            {
                let idx = ov.local_harmony.partition_point(|(t, _)| *t <= tick);
                if let Some(i) = idx.checked_sub(1) {
                    return ov.local_harmony[i].1.as_ref();
                }
            }
            let idx = sec.harmony.partition_point(|(t, _)| *t <= tick);
            idx.checked_sub(1).and_then(|i| sec.harmony[i].1.as_ref())
        }

        /// Seconds from the start of the form to `target`, carrying on past
        /// the form's end at its final tempo.
        pub fn ticks_to_seconds(&self, target: ScoreTick) -> Seconds {
            let mut total = 0.0;
            for sec in &self.sections {
                if target <= sec.span.start {
                    break;
                }
                let seg_end = target.min(sec.span.end);
                let beats = (seg_end.0 - sec.span.start.0) as f64 / CANONICAL_PPQ as f64;
                match &sec.tempo {
                    TempoCurve::ConstantBpm(bpm) => total += beats * 60.0 / *bpm,
                    TempoCurve::LinearRamp { start_bpm, end_bpm } => {
                        let sec_beats =
                            (sec.span.end.0 - sec.span.start.0) as f64 / CANONICAL_PPQ as f64;
                        let frac = (beats / sec_beats.max(1e-9)).clamp(0.0, 1.0);
                        let bpm_there = start_bpm + (end_bpm - start_bpm) * frac;
                        total += integrate_linear_bpm_ramp(beats, *start_bpm, bpm_there);
                    }
                    TempoCurve::PiecewisePoints(points) => {
                        if points.is_empty() {
                            total += beats * 60.0 / 120.0;
                            continue;
                        }
                        let (first_tick, first_bpm, _) = points[0];
                        if sec.span.start < first_tick {
                            let pre_end = seg_end.min(first_tick);
                            if pre_end > sec.span.start {
                                let pre_beats =
                                    (pre_end.0 - sec.span.start.0) as f64 / CANONICAL_PPQ as f64;
                                total += pre_beats * 60.0 / first_bpm.max(1e-6);
                            }
                        }
                        for pair in points.windows(2) {
                            let (t0, bpm0, smooth) = pair[0];
                            let (t1, bpm1, _) = pair[1];
                            if t1 <= t0 {
                                continue;
                            }
                            let a = t0.max(sec.span.start);
                            let b = t1.min(seg_end);
                            if b <= a {
                                continue;
                            }
                            let seg_beats = (b.0 - a.0) as f64 / CANONICAL_PPQ as f64;
                            if smooth {
                                let span_ticks = (t1.0 - t0.0) as f64;
                                let fa = (a.0 - t0.0) as f64 / span_ticks;
                                let fb = (b.0 - t0.0) as f64 / span_ticks;
                                let ba = bpm0 + (bpm1 - bpm0) * fa;
                                let bb = bpm0 + (bpm1 - bpm0) * fb;
                                total += integrate_linear_bpm_ramp(seg_beats, ba, bb);
                            } else {
                                total += seg_beats * 60.0 / bpm0.max(1e-6);
                            }
                        }
                        let (last_tick, last_bpm, _) = points[points.len() - 1];
                        if seg_end > last_tick {
                            let post_start = sec.span.start.max(last_tick);
                            if seg_end > post_start {
                                let post_beats =
                                    (seg_end.0 - post_start.0) as f64 / CANONICAL_PPQ as f64;
                                total += post_beats * 60.0 / last_bpm.max(1e-6);
                            }
                        }
                    }
                }
            }
            // Past the end of the form (a note ringing into the tail) time
            // carries on at the tempo the form ends in.
            if let Some(last) = self.sections.last()
                && target > last.span.end
            {
                let beats = (target.0 - last.span.end.0) as f64 / CANONICAL_PPQ as f64;
                total += beats * 60.0 / last.final_bpm().max(1e-6);
            }
            Seconds(total)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum DeviceCategory {
        Instrument,
        InsertFx,
        BusFx,
        ExternalPlugin,
        VocalSynth,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
    pub enum ParamScale {
        Linear { min: f32, max: f32 },
        LogHz { min_hz: f32, max_hz: f32 },
        Decibel { min_db: f32, max_db: f32 },
        Stepped { steps: u16 },
        Boolean,
    }

    /// Length of the glide that replaces a bare step when a continuous device
    /// parameter is moved live: a desk knob or fader gesture, or a host's
    /// parameter change to `Muz2.clap`. Scheduled automation never glides.
    pub const LIVE_PARAM_RAMP_SECONDS: f64 = 0.02;

    /// The gesture for a live move of a device parameter with `scale` to
    /// `value`: continuous parameters glide over [`LIVE_PARAM_RAMP_SECONDS`]
    /// so the move does not zipper; stepped and boolean parameters, and
    /// parameters without a known scale, switch at once. The one live
    /// smoothing policy of the desk and `Muz2.clap`.
    pub fn live_param_gesture(
        scale: Option<ParamScale>,
        param: ParamIdx,
        value: f32,
        sample_rate: u32,
    ) -> GestureKind {
        match scale {
            Some(
                ParamScale::Linear { .. } | ParamScale::LogHz { .. } | ParamScale::Decibel { .. },
            ) => GestureKind::ParamLinearRamp {
                param,
                target: value,
                // Rounded to the nearest frame (`f64::round` needs `std`).
                duration_frames: ((LIVE_PARAM_RAMP_SECONDS * f64::from(sample_rate) + 0.5) as u32)
                    .max(1),
            },
            Some(ParamScale::Stepped { .. } | ParamScale::Boolean) | None => {
                GestureKind::ParamSet { param, value }
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct ParamSpec {
        #[serde(default)]
        pub domain: crate::ParamDomain,
        pub index: ParamIdx,
        pub id: String,
        pub label: String,
        pub scale: ParamScale,
        pub default_value: f32,
        pub automatable: bool,
        pub per_voice: bool,
    }

    /// Single source-of-truth schema for every native and hosted device across `.mz`,
    /// `muz-rt`, `DeviceState`, `DAWProject`, `Muz2.clap`, and `mz desk`.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct DeviceSpec {
        pub type_id: String,
        pub category: DeviceCategory,
        pub audio_in_channels: u8,
        pub audio_out_channels: u8,
        pub sidechain_in_channels: u8,
        pub params: Vec<ParamSpec>,
        pub supports_exact_checkpoint: bool,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum ControlOwner {
        ExclusiveTrack {
            part_id: String,
        },
        SharedBus {
            bus_id: String,
            fed_by_parts: Vec<String>,
        },
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum LensKind {
        Iso,
        Proj,
        Opaque,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum LensError {
        CrossingSustainAmbiguity {
            count: usize,
        },
        SharedOwnerConflict {
            bus_id: String,
            affected_parts: Vec<String>,
        },
        AmbiguousOccurrence(OccurrencePath),
        OpaqueTargetRequiresScopedOverride,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum GateSeverity {
        Pass,
        Info,
        Warn,
        Fail,
    }

    /// Where a declaration was written: source file plus byte span.
    #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct SourceLocation {
        pub file: String,
        pub span: ByteSpan,
    }

    /// Comparison operator of a `check <lhs> <op> <rhs>` assertion.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum GateCompareOp {
        Eq,
        NotEq,
        Lt,
        LtEq,
        Gt,
        GtEq,
    }

    /// Both evaluated sides of a comparison assertion, rendered as `.mz` values.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GateComparison {
        pub op: GateCompareOp,
        pub lhs: String,
        pub rhs: String,
    }

    /// Why a declared rule produced no measurement.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum GateUnevaluated {
        /// The target is not a part, track, bus or `master` of the topology.
        UnknownTarget,
        /// A score rule was declared on a target that has no bound part.
        NoBoundPart,
        /// An acoustic rule was declared on a part that does not feed exactly one track.
        PartNotOnOneTrack,
        /// No rendered audio was supplied for the target.
        NotRendered,
        /// The render is empty, holds non-finite samples or has channels of
        /// different lengths.
        InvalidAudio,
        /// The measurement is not a finite number (for example the loudness
        /// of silence).
        NotFinite,
        /// `stem_null` was declared and no reference signal was supplied.
        NoReference,
        /// The `stem_null` reference has a different length from the render,
        /// so the two cannot be nulled sample by sample.
        ReferenceLengthMismatch {
            rendered_frames: u64,
            reference_frames: u64,
        },
        /// The target has no sampler supported by this rule.
        NotZoneSampler,
        /// The SFZ region map could not be read.
        SfzUnreadable,
        /// The length of a zone's sample could not be read.
        SampleUnreadable,
        /// The target part has no notes.
        NoNotes,
    }

    /// One note named by a static check result.
    #[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
    pub struct GateNote {
        pub tick: ScoreTick,
        pub pitch_midi: f64,
        pub velocity: f32,
    }

    /// Typed context attached to a [`GateMetric`].
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum GateDetail {
        /// `check <expr>`: the optional user message and, when the expression is a
        /// comparison, both evaluated operands.
        Assertion {
            message: Option<String>,
            comparison: Option<GateComparison>,
        },
        Unevaluated(GateUnevaluated),
        Diagnostic {
            message: String,
            part: Option<String>,
            previous_modifier: Option<SourceLocation>,
            affected_notes: Option<usize>,
        },
        /// The first offending notes of a static rule, in score order.
        Notes(Vec<GateNote>),
    }

    /// Inputs that change what a gate measures, independent of the acceptance bound.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum AnalysisSettings {
        Standard,
        SubMono { cutoff_hz: f32 },
        Ltas { low_hz: f32, high_hz: f32 },
        StemNull { reference_sha256: String },
    }

    /// The actual signal window, including any rendered tail.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct GateAnalysis {
        pub sample_rate: u32,
        pub start_frame: u64,
        pub frames: u64,
        pub settings: AnalysisSettings,
    }

    /// Structured metric record emitted by `muz-gates`; human formatting lives in `muz-cli` / `docs`.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct GateMetric {
        pub gate_id: String,
        pub target: String,
        pub section: Option<String>,
        pub value: f64,
        pub baseline_delta: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub analysis: Option<GateAnalysis>,
        pub threshold: Option<f64>,
        pub severity: GateSeverity,
        /// Where the rule or assertion that produced this metric was declared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub location: Option<SourceLocation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub detail: Option<GateDetail>,
    }

    /// Report order. Severity controls the exit code, while this distinguishes
    /// a check that lacked inputs from one that ran and raised a warning.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
    pub enum GateStatus {
        Failed,
        Unverified,
        Warned,
        Passed,
        Measured,
    }

    impl GateMetric {
        pub fn status(&self) -> GateStatus {
            match self.severity {
                GateSeverity::Fail => GateStatus::Failed,
                GateSeverity::Warn
                    if matches!(self.detail, Some(GateDetail::Unevaluated(_)))
                        || self.gate_id == "compile.W0350" =>
                {
                    GateStatus::Unverified
                }
                GateSeverity::Warn => GateStatus::Warned,
                GateSeverity::Pass => GateStatus::Passed,
                GateSeverity::Info => GateStatus::Measured,
            }
        }

        /// A metric with no section, baseline delta, threshold, location or detail.
        pub fn new(
            gate_id: impl Into<String>,
            target: impl Into<String>,
            value: f64,
            severity: GateSeverity,
        ) -> Self {
            Self {
                gate_id: gate_id.into(),
                target: target.into(),
                section: None,
                value,
                baseline_delta: None,
                analysis: None,
                threshold: None,
                severity,
                location: None,
                detail: None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum FidelitySeverity {
        Exact,
        Approximated,
        Dropped,
    }

    /// Structured interchange fidelity record emitted by `muz-interchange`.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct FidelityIssue {
        pub code: String,
        pub node_path: String,
        pub severity: FidelitySeverity,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum DiagnosticSeverity {
        Error,
        Warning,
        Note,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum VocalMode {
        Melody,
        Rap,
        Spoken,
        Choir,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum VoiceMode {
        #[default]
        Poly,
        Mono,
        MonoLegato,
        PolyLegato,
        Vocal {
            voice: String,
            mode: VocalMode,
        },
    }

    /// Lexical-`node` SSA/DAG instruction lowered from `.mz` `patch` declarations
    /// and executed by both `VoicePatchKernel` and Cranelift `patch_jit` in `muz-kernels`.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum PatchOp {
        Const(f32),
        Param(ParamIdx),
        NoteFreq,
        NoteVelocity,
        NoteGate,
        DetuneRatio {
            cents: f32,
        },
        Add(u16, u16),
        Sub(u16, u16),
        Mul(u16, u16),
        Div(u16, u16),
        Tanh(u16),
        Clip {
            src: u16,
            min: f32,
            max: f32,
        },
        /// Stateful oscillator keyed by explicit lexical `state_slot`.
        OscSine {
            state_slot: u16,
            freq: u16,
        },
        OscSaw {
            state_slot: u16,
            freq: u16,
        },
        OscSquare {
            state_slot: u16,
            freq: u16,
            duty: u16,
        },
        OscTriangle {
            state_slot: u16,
            freq: u16,
        },
        NoiseWhite {
            state_slot: u16,
        },
        /// Stateful SVF filter keyed by explicit lexical `state_slot` (consumes 2 f32s in state).
        FilterSvfLp {
            state_slot: u16,
            input: u16,
            cutoff_hz: u16,
            q: u16,
        },
        FilterSvfHp {
            state_slot: u16,
            input: u16,
            cutoff_hz: u16,
            q: u16,
        },
        FilterSvfBp {
            state_slot: u16,
            input: u16,
            cutoff_hz: u16,
            q: u16,
        },
        OnePoleLp {
            state_slot: u16,
            input: u16,
            cutoff_hz: u16,
        },
        /// Per-voice ADSR envelope keyed by explicit lexical `state_slot`.
        EnvAdsr {
            state_slot: u16,
            attack_s: f32,
            decay_s: f32,
            sustain: f32,
            release_s: f32,
            #[serde(default)]
            one_shot: bool,
        },
        /// Short per-voice Karplus-Strong / waveguide delay line keyed by `delay_slot`.
        WaveguideString {
            delay_slot: u16,
            excite: u16,
            freq_hz: u16,
            feedback: u16,
            damping: u16,
        },
        AudioInL,
        AudioInR,
        TargetFreq,
        NoteAge,
        SongBeats,
        SongSeconds,
        Tempo,
        SampleRate,
        KeysHeld {
            gap_s: f32,
        },
        NoteExpr {
            slot: u8,
        },
        Osc {
            state_slot: u16,
            waveform: u8,
            freq: u16,
            duty: u16,
            fm: u16,
            phase: u16,
        },
        Wavetable {
            state_slot: u16,
            table_idx: u16,
            freq: u16,
            position: u16,
            warp_mode: u8,
            warp: u16,
        },
        Shape {
            state_slot: u16,
            table_idx: u16,
            src: u16,
            adaa: bool,
        },
        BowJunction {
            state_slot: u16,
            v_h: u16,
            v_bow: u16,
            force: u16,
            v_hr: u16,
            z_eff: u16,
            mu_s: f32,
            mu_d: f32,
            v0: f32,
            noise: f32,
        },
        Resonator {
            state_slot: u16,
            input: u16,
            freq_hz: u16,
            decay_s: u16,
        },
        DelayRead {
            delay_slot: u16,
            delay_s: u16,
            max_s: f32,
            interp: u8,
        },
        DelayWrite {
            delay_slot: u16,
            input: u16,
            feedback: u16,
            damping: u16,
        },
        OnePoleHp {
            state_slot: u16,
            input: u16,
            cutoff_hz: u16,
        },
        Allpass1 {
            state_slot: u16,
            input: u16,
            freq_hz: u16,
        },
        FilterNotch {
            state_slot: u16,
            input: u16,
            cutoff_hz: u16,
            q: u16,
        },
        Mseg {
            state_slot: u16,
            attack: Vec<(f32, f32, f32)>,
            release: Vec<(f32, f32, f32)>,
            sustain: f32,
            one_shot: bool,
        },
        Slew {
            state_slot: u16,
            input: u16,
            rise_s: u16,
            fall_s: u16,
        },
        Hold {
            state_slot: u16,
            input: u16,
            rate_hz: u16,
        },
        Clamp {
            src: u16,
            min: u16,
            max: u16,
        },
        Abs(u16),
        Recip(u16),
        Exp2(u16),
        Log2(u16),
        Sqrt(u16),
        /// Plays the first of `sample_zones[first_zone..first_zone + zone_count]` that
        /// covers the note, or nothing when none does.
        ZoneReader {
            state_slot: u16,
            first_zone: u32,
            zone_count: u32,
            channel: u8,
            speed: u16,
        },
        Pow(u16, u16),
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct PatchProgram {
        pub name: String,
        pub state_f32_slots: u16,
        pub delay_line_slots: u16,
        pub ops: Vec<PatchOp>,
        pub out_left: u16,
        pub out_right: u16,
        #[serde(default)]
        pub is_fx: bool,
        #[serde(default)]
        pub oversample: u8,
        #[serde(default)]
        pub feedback_edges: Vec<(u16, u16)>,
        #[serde(default)]
        pub shape_tables: Vec<Vec<[f32; 2]>>,
        #[serde(default)]
        pub wavetables: Vec<Vec<Vec<f32>>>,
        #[serde(default)]
        pub sample_zones: Vec<SampleZoneSpec>,
    }

    /// Declarative verification rule lowered from `.mz` `check` (formerly `gate`) blocks
    /// and evaluated by `muz-gates`.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum GateRule {
        Prosody {
            max_phrase_s: f64,
        },
        PitchRange {
            bound: GateBound,
        },
        SampleOverrun,
        Monophonic {
            max_overlap_ticks: u64,
        },
        /// Every note must fall inside a zone of the target's `sampler.zones` instrument.
        ZoneCoverage,
        Lufs {
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
        Lra {
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
        TruePeak {
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
        CrestFactor {
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
        LtasBand {
            low_hz: f32,
            high_hz: f32,
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
        MidSideRatio {
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
        SubMonoCorr {
            cutoff_hz: f32,
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
        StemNull {
            bound: GateBound,
            #[serde(default)]
            scope: GateScope,
        },
    }

    impl GateRule {
        /// Score and performance rules, evaluated without rendering.
        pub fn is_static(&self) -> bool {
            matches!(
                self,
                Self::Prosody { .. }
                    | Self::PitchRange { .. }
                    | Self::SampleOverrun
                    | Self::Monophonic { .. }
                    | Self::ZoneCoverage
            )
        }

        /// The render scope of an acoustic rule; `None` for static rules.
        pub fn scope(&self) -> Option<&GateScope> {
            match self {
                Self::Lufs { scope, .. }
                | Self::Lra { scope, .. }
                | Self::TruePeak { scope, .. }
                | Self::CrestFactor { scope, .. }
                | Self::LtasBand { scope, .. }
                | Self::MidSideRatio { scope, .. }
                | Self::SubMonoCorr { scope, .. }
                | Self::StemNull { scope, .. } => Some(scope),
                Self::Prosody { .. }
                | Self::PitchRange { .. }
                | Self::SampleOverrun
                | Self::Monophonic { .. }
                | Self::ZoneCoverage => None,
            }
        }
    }

    /// The comparator written on a numeric check rule: `< x` and `<= x` are
    /// ceilings, `> x` and `>= x` floors, `a .. b` an inclusive window.
    #[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
    pub enum GateBound {
        Ceiling { max: f64, inclusive: bool },
        Floor { min: f64, inclusive: bool },
        Window { min: f64, max: f64 },
    }

    impl core::fmt::Display for GateBound {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            match self {
                Self::Ceiling { max, inclusive } => {
                    f.write_str(if *inclusive { "<= " } else { "< " })?;
                    max.fmt(f)
                }
                Self::Floor { min, inclusive } => {
                    f.write_str(if *inclusive { ">= " } else { "> " })?;
                    min.fmt(f)
                }
                Self::Window { min, max } => {
                    min.fmt(f)?;
                    f.write_str(" .. ")?;
                    max.fmt(f)
                }
            }
        }
    }

    impl GateBound {
        pub const fn at_most(max: f64) -> Self {
            Self::Ceiling {
                max,
                inclusive: true,
            }
        }

        pub const fn at_least(min: f64) -> Self {
            Self::Floor {
                min,
                inclusive: true,
            }
        }

        pub const fn window(min: f64, max: f64) -> Self {
            Self::Window { min, max }
        }

        /// Whether `value` satisfies the bound. A NaN never does.
        pub fn admits(&self, value: f64) -> bool {
            match *self {
                Self::Ceiling { max, inclusive } => value < max || (inclusive && value == max),
                Self::Floor { min, inclusive } => value > min || (inclusive && value == min),
                Self::Window { min, max } => value >= min && value <= max,
            }
        }

        /// The limit `value` is closest to violating.
        pub fn nearest_limit(&self, value: f64) -> f64 {
            match *self {
                Self::Ceiling { max, .. } => max,
                Self::Floor { min, .. } => min,
                Self::Window { min, max } => {
                    if value - min < max - value {
                        min
                    } else {
                        max
                    }
                }
            }
        }

        /// Signed distance from `value` to [`Self::nearest_limit`]: negative
        /// outside the bound.
        pub fn margin(&self, value: f64) -> f64 {
            match *self {
                Self::Ceiling { max, .. } => max - value,
                Self::Floor { min, .. } => value - min,
                Self::Window { min, max } => (value - min).min(max - value),
            }
        }
    }

    /// Which renders an acoustic rule applies to.
    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum GateScope {
        /// Full-piece and section renders alike.
        #[default]
        Any,
        /// The full-piece render only.
        Full,
        /// Every section render, never the full piece.
        Section,
        /// Renders of one section: a bare name covers all its occurrences,
        /// `name#k` exactly one.
        NamedSection(String),
    }

    impl GateScope {
        /// Whether a rule with this scope applies to a render of `section`
        /// (`None` is the full piece).
        pub fn applies_to(&self, section: Option<&str>) -> bool {
            match (self, section) {
                (Self::Any, _) | (Self::Full, None) | (Self::Section, Some(_)) => true,
                (Self::NamedSection(want), Some(got)) => {
                    want == got || (!want.contains('#') && got.split('#').next() == Some(want))
                }
                (Self::Full, Some(_)) | (Self::Section | Self::NamedSection(_), None) => false,
            }
        }
    }

    pub type CheckRule = GateRule;
    pub type CheckDecl = GateDecl;
    pub type CheckMetric = GateMetric;
    pub type CheckSeverity = GateSeverity;

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct GateDecl {
        pub target: String,
        pub rules: Vec<GateRule>,
        /// Where the `check <target>:` declaration was written.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub location: Option<SourceLocation>,
        /// Source location of each entry of `rules`, index for index. Empty for
        /// declarations that were not lowered from source.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub rule_locations: Vec<SourceLocation>,
    }

    impl GateDecl {
        pub fn new(target: impl Into<String>, rules: Vec<GateRule>) -> Self {
            Self {
                target: target.into(),
                rules,
                location: None,
                rule_locations: Vec::new(),
            }
        }

        /// The location of rule `index`, falling back to the declaration's own.
        pub fn rule_location(&self, index: usize) -> Option<&SourceLocation> {
            self.rule_locations.get(index).or(self.location.as_ref())
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum WarpMode {
        #[default]
        None,
        BeatsWsola,
        Spectral,
    }

    fn default_root_midi() -> f64 {
        60.0
    }

    fn default_midi_hi() -> u8 {
        127
    }

    fn default_stretch() -> f64 {
        1.0
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct SampleZoneSpec {
        pub path: String,
        #[serde(default)]
        pub gain_db: f32,
        #[serde(default)]
        pub pan: f32,
        #[serde(default = "default_root_midi")]
        pub root_midi: f64,
        #[serde(default)]
        pub lokey: u8,
        #[serde(default = "default_midi_hi")]
        pub hikey: u8,
        #[serde(default)]
        pub lovel: u8,
        #[serde(default = "default_midi_hi")]
        pub hivel: u8,
        #[serde(default)]
        pub offset_s: f64,
        #[serde(default)]
        pub end_s: Option<f64>,
        #[serde(default)]
        pub loop_bounds_s: Option<(f64, f64)>,
        #[serde(default)]
        pub one_shot: bool,
        #[serde(default)]
        pub reverse: bool,
        #[serde(default)]
        pub choke_group: Option<u8>,
        #[serde(default = "default_stretch")]
        pub stretch: f64,
        #[serde(default)]
        pub warp: WarpMode,
        #[serde(default)]
        pub song_seconds: Option<f64>,
    }

    impl Default for SampleZoneSpec {
        fn default() -> Self {
            Self {
                path: String::new(),
                gain_db: 0.0,
                pan: 0.0,
                root_midi: default_root_midi(),
                lokey: 0,
                hikey: default_midi_hi(),
                lovel: 0,
                hivel: default_midi_hi(),
                offset_s: 0.0,
                end_s: None,
                loop_bounds_s: None,
                one_shot: false,
                reverse: false,
                choke_group: None,
                stretch: default_stretch(),
                warp: WarpMode::None,
                song_seconds: None,
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum ProceduralIrSpec {
        PlateBody {
            low_modes: Vec<[f32; 4]>,
            f_lo: f32,
            f_hi: f32,
            density: f32,
            eta_curve: Vec<[f32; 2]>,
            direct_ratio: Vec<[f32; 2]>,
            taps: usize,
            seed: u64,
        },
        ModalBank {
            modes: Vec<[f32; 4]>,
            taps: usize,
            direct: f32,
        },
        MinPhase {
            points_hz_db: Vec<[f32; 2]>,
            taps: usize,
        },
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SfzProgramOptions {
        #[serde(default)]
        pub defines: BTreeMap<String, String>,
        #[serde(default)]
        pub source_overlays: BTreeMap<String, String>,
        /// Each articulation's keyswitch and `(cc, value)` pairs.
        #[serde(default)]
        #[allow(clippy::type_complexity)] // a plain serialized table
        pub articulations: BTreeMap<String, (Option<u8>, Vec<(u8, u8)>)>,
        #[serde(default)]
        pub default_articulation: Option<String>,
        #[serde(default)]
        pub max_voices: u16,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct RackModTarget {
        pub branch_index: u16,
        pub device_index: u16,
        pub param: ParamIdx,
        #[serde(default)]
        pub param_id: String,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum RackModSource {
        LfoSine,
        LfoTriangle,
        LfoSaw,
        LfoSquare,
        EnvelopeFollower,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct RackModSpec {
        pub source: RackModSource,
        pub target: RackModTarget,
        #[serde(default)]
        pub base_value: f32,
        #[serde(default)]
        pub rate_hz: f32,
        #[serde(default)]
        pub depth: f32,
        #[serde(default)]
        pub phase: f32,
        #[serde(default)]
        pub attack_ms: f32,
        #[serde(default)]
        pub release_ms: f32,
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct RackBranchSpec {
        pub devices: Vec<DeviceInstanceSpec>,
        #[serde(default)]
        pub gain_db: f32,
        #[serde(default)]
        pub pan: f32,
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct RackSpec {
        #[serde(default)]
        pub branches: Vec<RackBranchSpec>,
        #[serde(default)]
        pub modulations: Vec<RackModSpec>,
    }

    /// Parameters of the devices inside a rack are parameters of the rack
    /// itself, after its own: each branch device in order (branch by branch)
    /// takes a run of indices as wide as its highest parameter index plus one.
    /// Automation of `<track>.<inner>.<param>` targets the rack node with the
    /// flattened index; the rack routes it to the inner device.
    impl RackSpec {
        /// First flattened index: the rack's own parameters come before it.
        pub const INNER_PARAM_BASE: u16 = crate::devices::param::fx_rack::COUNT as u16;

        fn device_width(device: &DeviceInstanceSpec) -> u32 {
            device
                .spec
                .params
                .iter()
                .map(|p| u32::from(p.index.0) + 1)
                .max()
                .unwrap_or(0)
        }

        /// Flattened rack index of parameter `param` of device `device` in
        /// branch `branch`, or `None` when there is no such device or
        /// parameter, or the index does not fit.
        pub fn inner_param(
            &self,
            branch: usize,
            device: usize,
            param: ParamIdx,
        ) -> Option<ParamIdx> {
            let target = self.branches.get(branch)?.devices.get(device)?;
            if !target.spec.params.iter().any(|p| p.index == param) {
                return None;
            }
            let mut base = u32::from(Self::INNER_PARAM_BASE);
            for (b, spec) in self.branches.iter().enumerate() {
                for (d, inner) in spec.devices.iter().enumerate() {
                    if (b, d) == (branch, device) {
                        return u16::try_from(base + u32::from(param.0)).ok().map(ParamIdx);
                    }
                    base += Self::device_width(inner);
                }
            }
            None
        }

        /// The `(branch, device, param)` a flattened rack index names, or
        /// `None` for the rack's own parameters and indices past the last
        /// device.
        pub fn locate_inner_param(&self, param: ParamIdx) -> Option<(usize, usize, ParamIdx)> {
            let index = u32::from(param.0);
            let mut base = u32::from(Self::INNER_PARAM_BASE);
            if index < base {
                return None;
            }
            for (b, spec) in self.branches.iter().enumerate() {
                for (d, inner) in spec.devices.iter().enumerate() {
                    let width = Self::device_width(inner);
                    if index < base + width {
                        return Some((b, d, ParamIdx((index - base) as u16)));
                    }
                    base += width;
                }
            }
            None
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum KitVoiceSource {
        Patch(Box<PatchProgram>),
        Sample(Box<SampleZoneSpec>),
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct KitVoiceSpec {
        pub name: String,
        pub midi_note: u8,
        pub source: KitVoiceSource,
        #[serde(default)]
        pub gain_db: f32,
        #[serde(default)]
        pub pan_bias: f32,
        #[serde(default)]
        pub choke_group: Option<u8>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct KitSpec {
        #[serde(default)]
        pub voices: Vec<KitVoiceSpec>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct DeviceExtraSpec {
        #[serde(default)]
        pub zones: Vec<SampleZoneSpec>,
        #[serde(default)]
        pub procedural_ir: Option<ProceduralIrSpec>,
        #[serde(default)]
        pub sfz_options: Option<SfzProgramOptions>,
        #[serde(default)]
        pub rack: Option<RackSpec>,
        #[serde(default)]
        pub kit: Option<KitSpec>,
        #[serde(default)]
        pub plugin_state_path: Option<String>,
        #[serde(default)]
        pub plugin_state_nih_json: Option<String>,
        #[serde(default)]
        pub clap_param_values: Vec<(u32, f64)>,
        #[serde(default)]
        pub plugin_named_params: Vec<(String, f64)>,
        #[serde(default)]
        pub offline_render: bool,
        #[serde(default)]
        pub plugin_bend_range: Option<(f32, f32)>,
        #[serde(default)]
        pub plugin_keyswitch_mode: Option<String>,
        #[serde(default)]
        pub plugin_legato_notes: bool,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct DeviceInstanceSpec {
        pub node_id: NodeId,
        pub path: String,
        pub spec: DeviceSpec,
        pub param_values: Vec<(ParamIdx, f32)>,
        pub voice_mode: VoiceMode,
        pub patch: Option<PatchProgram>,
        pub asset_path: Option<String>,
        pub plugin_bundle_id: Option<String>,
        #[serde(default)]
        pub extra: Option<Box<DeviceExtraSpec>>,
    }

    impl DeviceInstanceSpec {
        /// True when the device is hosted from an external plugin module
        /// (CLAP or VST3) rather than built in. The one definition every
        /// crate uses: the renderer's plugin host dispatch, the graph's
        /// render horizon, DAWProject export and `mz check`.
        pub fn is_external_plugin(&self) -> bool {
            self.spec.category == DeviceCategory::ExternalPlugin
                || self
                    .plugin_bundle_id
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
                || self.spec.type_id == "plugin"
                || self.spec.type_id.starts_with("plugin.")
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct AudioEdge {
        pub from: NodeId,
        pub to: NodeId,
        pub gain_db: f32,
        pub is_sidechain: bool,
    }

    /// One automation lane segment on a device parameter.
    ///
    /// `waypoints` holds `(tick, value, ramp)` breakpoints. A breakpoint with `ramp` set
    /// moves to the next breakpoint's value across the span between them: in a straight
    /// line, or eased in and out (smoothstep) when `smooth` is set. A breakpoint with
    /// `ramp` clear holds its value and jumps at the next breakpoint (a step).
    ///
    /// With no `waypoints`, the segment is the two-point ramp `from_value` at `span.start`
    /// to `to_value` at `span.end`, straight or eased by `smooth`. A step needs waypoints.
    /// Ticks past the end of the form lie in the export tail and keep the final tempo.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct AutomationSegment {
        pub target_node: NodeId,
        pub node_path: String,
        pub param: ParamIdx,
        pub span: TickSpan,
        pub from_value: f32,
        pub to_value: f32,
        pub smooth: bool,
        #[serde(default)]
        pub waypoints: Vec<(ScoreTick, f32, bool)>,
    }

    impl AutomationSegment {
        /// Whether the segment leaves its first value by ramping rather than by a step.
        pub fn ramps(&self) -> bool {
            self.waypoints.first().is_none_or(|w| w.2)
        }
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct SendRoute {
        pub bus_id: String,
        pub gain_db: f32,
        #[serde(default)]
        pub pre_fader: bool,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct TrackBinding {
        pub track_id: String,
        pub part_id: Option<String>,
        pub instrument_node: Option<NodeId>,
        pub insert_nodes: Vec<NodeId>,
        pub output_bus: String,
        pub send_gain_db: f32,
        pub pan: f32,
        pub solo: bool,
        #[serde(default)]
        pub extra_sends: Vec<SendRoute>,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct BusBinding {
        pub bus_id: String,
        pub node_id: NodeId,
        pub insert_nodes: Vec<NodeId>,
        pub output_bus: Option<String>,
        pub gain_db: f32,
        #[serde(default)]
        pub pan: f32,
    }

    /// Complete compiled piece/session topology connecting Layer `S`, Layer `P`, and Layer `G`.
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct SessionTopology {
        pub piece_name: String,
        pub spine: FormSpine,
        pub devices: Vec<DeviceInstanceSpec>,
        pub edges: Vec<AudioEdge>,
        pub tracks: Vec<TrackBinding>,
        pub buses: Vec<BusBinding>,
        pub automations: Vec<AutomationSegment>,
        pub gates: Vec<GateDecl>,
    }

    /// A compiler, check or render diagnostic: a registered code, its
    /// severity, where it points and its message.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Diagnostic {
        pub code: DiagCode,
        pub severity: DiagnosticSeverity,
        /// The file it points into; empty when it points at no source.
        pub file: String,
        pub span: ByteSpan,
        pub message: String,
    }

    impl Diagnostic {
        /// A diagnostic raised with its code's registered severity.
        pub fn new(
            code: DiagCode,
            file: impl Into<String>,
            span: ByteSpan,
            message: impl Into<String>,
        ) -> Self {
            Self {
                code,
                severity: code.severity(),
                file: file.into(),
                span,
                message: message.into(),
            }
        }

        /// A diagnostic that points at no source (a render or daemon
        /// warning, say).
        pub fn unplaced(code: DiagCode, message: impl Into<String>) -> Self {
            Self::new(code, String::new(), ByteSpan::default(), message)
        }
    }

    impl DiagnosticSeverity {
        /// The word a diagnostic of this severity is shown with.
        pub fn label(self) -> &'static str {
            match self {
                Self::Error => "error",
                Self::Warning => "warning",
                Self::Note => "note",
            }
        }
    }

    /// The first line of a diagnostic: `level[code]: message`.
    impl core::fmt::Display for Diagnostic {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(
                f,
                "{}[{}]: {}",
                self.severity.label(),
                self.code,
                self.message
            )
        }
    }
}

#[cfg(feature = "alloc")]
pub use schema::*;
#[cfg(feature = "std")]
mod tempo;
#[cfg(feature = "alloc")]
mod transport;
#[cfg(feature = "std")]
pub use tempo::{TempoMap, seconds_to_tick};
#[cfg(feature = "alloc")]
pub use transport::{BarMap, NumberedBar};

#[cfg(feature = "alloc")]
pub mod diagnostic_codes;
#[cfg(feature = "alloc")]
pub use diagnostic_codes::{DiagCode, RETIRED_CODES};

#[cfg(feature = "alloc")]
pub mod devices;
#[cfg(feature = "alloc")]
mod parameters;
#[cfg(feature = "alloc")]
pub use devices::{
    BUILTIN_DEVICES, BuiltinDevice, BuiltinParam, MAX_BUILTIN_PARAMS, builtin_device,
    builtin_device_spec, builtin_device_specs, builtin_device_type_ids, is_builtin_device,
};
#[cfg(feature = "alloc")]
pub use parameters::{ParamDomain, ParamLabels, ParamUnit, TimePolicy};

#[cfg(all(test, feature = "alloc"))]
mod E_registry_catalogue_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_slice_tick_and_beat_unity() {
        let slice = TransportSlice {
            start_tick: ScoreTick::from_beats_exact(1, 1).unwrap(),
            end_tick: ScoreTick::from_beats_exact(5, 2).unwrap(),
            start_frame: 24_000,
            frames: 36_000,
        };
        assert_eq!(slice.start_beat(), QuarterBeats(1.0));
        assert_eq!(slice.end_beat(), QuarterBeats(2.5));
    }

    #[test]
    fn gesture_kind_extensions_remain_copy() {
        let g1 = GestureKind::ControlChange { cc: 64, value: 1.0 };
        let g2 = GestureKind::PitchBend { semitones: -2.0 };
        let g3 = GestureKind::Keyswitch { key: 24 };
        let copy = (g1, g2, g3);
        assert_eq!(copy, (g1, g2, g3));
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn bar_count_is_the_length_of_the_bar_table() {
        let meter = |beats, unit| Meter { beats, unit };
        let beat = CANONICAL_PPQ;
        let changes: [&[(i64, Meter)]; 5] = [
            &[],
            &[(8, meter(3, 4))],
            &[(8, meter(7, 8)), (15, meter(5, 4))],
            // Off the bar line, before the start and past the end.
            &[(5, meter(3, 4)), (6, meter(4, 4))],
            &[(-4, meter(3, 4)), (99, meter(5, 4))],
        ];
        for change in changes {
            for beats in [0, 1, 4, 7, 23, 24] {
                let section = SectionSpine {
                    id: "a".into(),
                    span: TickSpan {
                        start: ScoreTick(0),
                        end: ScoreTick(beats * beat + beat / 3),
                    },
                    meter: meter(4, 4),
                    tempo: TempoCurve::ConstantBpm(120.0),
                    harmony: Vec::new(),
                    meter_changes: change
                        .iter()
                        .map(|&(at, m)| (ScoreTick(at * beat), m))
                        .collect(),
                };
                assert_eq!(section.bar_count(), section.bars().len(), "{section:?}");
            }
        }
    }

    #[cfg(feature = "alloc")]
    fn one_section(
        tempo: TempoCurve,
        meter_changes: alloc::vec::Vec<(ScoreTick, Meter)>,
    ) -> FormSpine {
        FormSpine {
            sections: alloc::vec![SectionSpine {
                id: "a#1".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(CANONICAL_PPQ * 14),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo,
                harmony: alloc::vec::Vec::new(),
                meter_changes,
            }],
            ..FormSpine::default()
        }
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn a_linear_ramp_has_the_law_of_a_two_point_curve() {
        let end = ScoreTick(CANONICAL_PPQ * 14);
        let ramp = one_section(
            TempoCurve::LinearRamp {
                start_bpm: 60.0,
                end_bpm: 120.0,
            },
            alloc::vec::Vec::new(),
        );
        let curve = one_section(
            TempoCurve::PiecewisePoints(alloc::vec![
                (ScoreTick(0), 60.0, true),
                (end, 120.0, true)
            ]),
            alloc::vec::Vec::new(),
        );
        for beat in [1, 5, 9, 14] {
            let t = ScoreTick(CANONICAL_PPQ * beat);
            let (a, b) = (ramp.ticks_to_seconds(t).0, curve.ticks_to_seconds(t).0);
            assert!((a - b).abs() < 1e-9, "beat {beat}: {a} vs {b}");
        }
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn the_bar_table_follows_meter_changes_and_cuts_at_the_end() {
        let beat = CANONICAL_PPQ;
        let spine = one_section(
            TempoCurve::ConstantBpm(120.0),
            alloc::vec![(ScoreTick(8 * beat), Meter { beats: 3, unit: 4 })],
        );
        let sec = &spine.sections[0];
        let starts: alloc::vec::Vec<i64> = sec.bars().iter().map(|b| b.start.0 / beat).collect();
        assert_eq!(starts, [0, 4, 8, 11]);
        // Counted in 5/8, the last bar is cut short by the section end.
        let fives = sec.bars_in(Some(Meter { beats: 5, unit: 8 }));
        assert_eq!(fives.len(), 6);
        assert_eq!(fives[5].ticks(), 3 * beat / 2);
        assert_eq!(
            spine.bar_at("p", ScoreTick(12 * beat)).map(|(n, _)| n),
            Some(4)
        );
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn piecewise_tempo_integration_and_meter_changes() {
        let beat = ScoreTick(CANONICAL_PPQ);
        let spine = FormSpine {
            key: None,
            pickup_ticks: beat,
            tail_s: None,
            sections: alloc::vec![SectionSpine {
                id: "s1".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(beat.0 * 8),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::PiecewisePoints(alloc::vec![
                    (ScoreTick(0), 60.0, true),
                    (ScoreTick(beat.0 * 4), 120.0, false),
                    (ScoreTick(beat.0 * 6), 150.0, false),
                ]),
                harmony: alloc::vec::Vec::new(),
                meter_changes: alloc::vec![(ScoreTick(beat.0 * 4), Meter { beats: 7, unit: 8 }),],
            }],
            part_overrides: alloc::collections::BTreeMap::new(),
            section_keys: alloc::collections::BTreeMap::new(),
        };

        // Beats [0, 4]: linear BPM ramp 60 -> 120 => exact integral = 4 * 60 * ln(2) / 60 = 4 * ln(2)
        let t4 = spine.ticks_to_seconds(ScoreTick(beat.0 * 4)).0;
        let expected_t4 = 4.0 * core::f64::consts::LN_2;
        assert!(
            (t4 - expected_t4).abs() < 1e-6,
            "expected {expected_t4}, got {t4}"
        );

        // Beats [4, 6]: step hold at 120 BPM => +1.0s
        let t6 = spine.ticks_to_seconds(ScoreTick(beat.0 * 6)).0;
        assert!((t6 - (expected_t4 + 1.0)).abs() < 1e-6);

        // Beats [6, 8]: hold at 150 BPM => +0.8s
        let t8 = spine.ticks_to_seconds(ScoreTick(beat.0 * 8)).0;
        assert!((t8 - (expected_t4 + 1.8)).abs() < 1e-6);

        // Mid-ramp additivity check at beat 2 (60 -> 90 BPM => 2 * ln(1.5) / 0.5 = 4 * ln(1.5))
        let t2 = spine.ticks_to_seconds(ScoreTick(beat.0 * 2)).0;
        let expected_t2 = 4.0 * 0.405_465_108_108_164_4_f64;
        assert!(
            (t2 - expected_t2).abs() < 1e-6,
            "expected {expected_t2}, got {t2}"
        );

        // Meter changes
        assert_eq!(
            spine.meter_at("gtr", ScoreTick(beat.0 * 2)),
            Some(Meter { beats: 4, unit: 4 })
        );
        assert_eq!(
            spine.meter_at("gtr", ScoreTick(beat.0 * 4)),
            Some(Meter { beats: 7, unit: 8 })
        );
    }
}
