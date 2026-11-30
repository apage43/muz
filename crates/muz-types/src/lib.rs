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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ScoreTick(pub i64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuarterBeats(pub f64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DefId(pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SemanticHash(pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeId(pub u32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PartId(pub u32);

/// Dense compile-time/load-time parameter index; replaces string lookups in audio callbacks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ParamIdx(pub u16);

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
    ParamSet {
        param: ParamIdx,
        value: f32,
    },
    ParamLinearRamp {
        param: ParamIdx,
        target: f32,
        duration_frames: u32,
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
    /// Opaque external plugin (CLAP/VST3) memoized via bounded LRU WavPack stem cache keyed by `input_digest`.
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
    use alloc::{borrow::ToOwned, collections::BTreeMap, string::String, vec::Vec};

    /// Distinguishes sibling occurrences of a shared definition (`seq([place("a", motif), place("b", motif)])`).
    #[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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
            self.intervals_semitones.iter().map(|i| (r + i) % 12).collect()
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
    pub enum TempoCurve {
        ConstantBpm(f64),
        LinearRamp { start_bpm: f64, end_bpm: f64 },
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct SectionSpine {
        pub id: String,
        pub span: TickSpan,
        pub meter: Meter,
        pub tempo: TempoCurve,
        pub harmony: Vec<(ScoreTick, ChordSpec)>,
    }

    /// Lexical polymetric or polychordal override sharing the exact piece `ScoreTick` transport.
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct LocalTonalScope {
        pub local_meter: Option<Meter>,
        pub local_harmony: Vec<(ScoreTick, ChordSpec)>,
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
        pub sections: Vec<SectionSpine>,
        pub part_overrides: BTreeMap<(String, String), LocalTonalScope>,
    }

    impl FormSpine {
        pub fn meter_at(&self, part_id: &str, tick: ScoreTick) -> Option<Meter> {
            let sec = self
                .sections
                .iter()
                .find(|s| tick >= s.span.start && tick < s.span.end)?;
            if let Some(ov) = self.part_overrides.get(&(sec.id.clone(), part_id.to_owned()))
                && let Some(m) = ov.local_meter
            {
                return Some(m);
            }
            Some(sec.meter)
        }

        pub fn chord_at(&self, part_id: &str, tick: ScoreTick) -> Option<&ChordSpec> {
            let sec = self
                .sections
                .iter()
                .find(|s| tick >= s.span.start && tick < s.span.end)?;
            if let Some(ov) = self.part_overrides.get(&(sec.id.clone(), part_id.to_owned()))
                && !ov.local_harmony.is_empty()
            {
                let idx = ov.local_harmony.partition_point(|(t, _)| *t <= tick);
                if let Some(i) = idx.checked_sub(1) {
                    return Some(&ov.local_harmony[i].1);
                }
            }
            let idx = sec.harmony.partition_point(|(t, _)| *t <= tick);
            idx.checked_sub(1).map(|i| &sec.harmony[i].1)
        }

        pub fn ticks_to_seconds(&self, target: ScoreTick) -> Seconds {
            let mut total = 0.0;
            for sec in &self.sections {
                if target <= sec.span.start {
                    break;
                }
                let seg_end = target.min(sec.span.end);
                let beats = (seg_end.0 - sec.span.start.0) as f64 / CANONICAL_PPQ as f64;
                match sec.tempo {
                    TempoCurve::ConstantBpm(bpm) => total += beats * 60.0 / bpm,
                    TempoCurve::LinearRamp { start_bpm, end_bpm } => {
                        let sec_beats =
                            (sec.span.end.0 - sec.span.start.0) as f64 / CANONICAL_PPQ as f64;
                        let frac = (beats / sec_beats.max(1e-9)).clamp(0.0, 1.0);
                        let avg_bpm = 0.5 * (start_bpm + start_bpm + (end_bpm - start_bpm) * frac);
                        total += beats * 60.0 / avg_bpm;
                    }
                }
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

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct ParamSpec {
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
        ExclusiveTrack { part_id: String },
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
        CrossingSustainAmbiguity { count: usize },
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

    /// Structured metric record emitted by `muz-gates`; human formatting lives in `muz-cli` / `docs`.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct GateMetric {
        pub gate_id: String,
        pub target: String,
        pub section: Option<String>,
        pub value: f64,
        pub baseline_delta: Option<f64>,
        pub threshold: Option<f64>,
        pub severity: GateSeverity,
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
        DetuneRatio { cents: f32 },
        Add(u16, u16),
        Sub(u16, u16),
        Mul(u16, u16),
        Div(u16, u16),
        Tanh(u16),
        Clip { src: u16, min: f32, max: f32 },
        /// Stateful oscillator keyed by explicit lexical `state_slot`.
        OscSine { state_slot: u16, freq: u16 },
        OscSaw { state_slot: u16, freq: u16 },
        OscSquare { state_slot: u16, freq: u16, duty: u16 },
        OscTriangle { state_slot: u16, freq: u16 },
        NoiseWhite { state_slot: u16 },
        /// Stateful SVF filter keyed by explicit lexical `state_slot` (consumes 2 f32s in state).
        FilterSvfLp { state_slot: u16, input: u16, cutoff_hz: u16, q: u16 },
        FilterSvfHp { state_slot: u16, input: u16, cutoff_hz: u16, q: u16 },
        FilterSvfBp { state_slot: u16, input: u16, cutoff_hz: u16, q: u16 },
        OnePoleLp { state_slot: u16, input: u16, cutoff_hz: u16 },
        /// Per-voice ADSR envelope keyed by explicit lexical `state_slot`.
        EnvAdsr {
            state_slot: u16,
            attack_s: f32,
            decay_s: f32,
            sustain: f32,
            release_s: f32,
        },
        /// Short per-voice Karplus-Strong / waveguide delay line keyed by `delay_slot`.
        WaveguideString {
            delay_slot: u16,
            excite: u16,
            freq_hz: u16,
            feedback: u16,
            damping: u16,
        },
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct PatchProgram {
        pub name: String,
        pub state_f32_slots: u16,
        pub delay_line_slots: u16,
        pub ops: Vec<PatchOp>,
        pub out_left: u16,
        pub out_right: u16,
    }

    /// Declarative verification rule lowered from `.mz` `gate` blocks and evaluated by `muz-gates`.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub enum GateRule {
        Prosody { max_phrase_s: f64 },
        PitchRange { min_midi: f64, max_midi: f64 },
        SampleOverrun,
        LufsRange { min_lufs: f64, max_lufs: f64 },
        LraMax { max_lu: f64 },
        TruePeakMax { max_dbtp: f64 },
        CrestFactorMin { min_db: f64 },
        LtasBand {
            low_hz: f32,
            high_hz: f32,
            min_db: f64,
            max_db: f64,
        },
        MidSideRatio { min_db: f64, max_db: f64 },
        SubMonoCorr { cutoff_hz: f32, min_corr: f64 },
        StemNull { max_diff_db: f64 },
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct GateDecl {
        pub target: String,
        pub rules: Vec<GateRule>,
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
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct AudioEdge {
        pub from: NodeId,
        pub to: NodeId,
        pub gain_db: f32,
        pub is_sidechain: bool,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct AutomationSegment {
        pub target_node: NodeId,
        pub node_path: String,
        pub param: ParamIdx,
        pub span: TickSpan,
        pub from_value: f32,
        pub to_value: f32,
        pub smooth: bool,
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
        pub mute: bool,
        pub solo: bool,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct BusBinding {
        pub bus_id: String,
        pub node_id: NodeId,
        pub insert_nodes: Vec<NodeId>,
        pub output_bus: Option<String>,
        pub gain_db: f32,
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

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Diagnostic {
        pub code: String,
        pub severity: DiagnosticSeverity,
        pub file: String,
        pub span: ByteSpan,
        pub message: String,
    }
}

#[cfg(feature = "alloc")]
pub use schema::*;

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
}
