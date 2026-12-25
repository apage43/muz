//! Typed AST structures lowered from the lossless CST.
//!
//! Every node carries its `ByteSpan` so `muz-sema` can populate `SourceSpanTable`
//! separately from line-shift-invariant `SemanticHash` calculations.

use muz_types::{ByteSpan, ChordSpec, KeyMode, Meter, PitchClass, VocalMode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceFile {
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Item {
    Piece(PieceDecl),
    Use(UseDecl),
    Asset(AssetDecl),
    Let(LetDecl),
    Fn(FnDecl),
    Pickup(PickupDecl),
    Tail(TailDecl),
    Meter(MeterDecl),
    Tempo(TempoDecl),
    Key(KeyDecl),
    Form(FormDecl),
    Harmony(HarmonyDecl),
    Patch(PatchDecl),
    Part(PartDecl),
    Override(OverrideDecl),
    Track(TrackDecl),
    Bus(BusDecl),
    Automate(AutomateDecl),
    Mute(MuteDecl),
    Check(CheckDecl),
}

impl Item {
    pub fn span(&self) -> ByteSpan {
        match self {
            Self::Piece(d) => d.span,
            Self::Use(d) => d.span,
            Self::Asset(d) => d.span,
            Self::Let(d) => d.span,
            Self::Fn(d) => d.span,
            Self::Pickup(d) => d.span,
            Self::Tail(d) => d.span,
            Self::Meter(d) => d.span,
            Self::Tempo(d) => d.span,
            Self::Key(d) => d.span,
            Self::Form(d) => d.span,
            Self::Harmony(d) => d.span,
            Self::Patch(d) => d.span,
            Self::Part(d) => d.span,
            Self::Override(d) => d.span,
            Self::Track(d) => d.span,
            Self::Bus(d) => d.span,
            Self::Automate(d) => d.span,
            Self::Mute(d) => d.span,
            Self::Check(d) => d.span,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ident {
    pub name: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionRef {
    pub name: String,
    pub occurrence: Option<u32>,
    pub span: ByteSpan,
}

impl SectionRef {
    pub fn display_key(&self) -> String {
        match self.occurrence {
            Some(k) => format!("{}#{}", self.name, k),
            None => self.name.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarRange {
    pub start_bar: u32,
    pub end_bar: u32,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PieceDecl {
    pub name: Ident,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UseDecl {
    pub path: String,
    pub alias: Option<Ident>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub path: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeRef {
    pub name: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamDecl {
    pub name: Ident,
    pub ty: Option<TypeRef>,
    pub default: Option<Expr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LetDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub ty: Option<TypeRef>,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FnDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub params: Vec<ParamDecl>,
    pub return_ty: Option<TypeRef>,
    pub body: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Stmt {
    Let(LetDecl),
    Node(NodeStmt),
    Out(Expr, ByteSpan),
    Expr(Expr),
    Return(Option<Expr>, ByteSpan),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PickupDecl {
    pub duration: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TailDecl {
    pub duration: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeterOverride {
    pub section: SectionRef,
    pub at_bar: Option<u32>,
    pub at_offset: Option<Expr>,
    pub meter: Meter,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeterDecl {
    pub default: Meter,
    pub overrides: Vec<MeterOverride>,
    pub span: ByteSpan,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TempoRampCurve {
    /// Linear in beats (default).
    #[default]
    Linear,
    /// Exponential / geometric change per beat.
    Exp,
    /// Quadratic ease-in (starts slow, accelerates into `end_bpm`).
    EaseIn,
    /// Quadratic ease-out (starts fast, settles into `end_bpm`).
    EaseOut,
    /// Smooth ease-in-out (cubic smoothstep).
    EaseInOut,
    /// Logarithmic curve (fast initial change, long tail).
    Log,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TempoSpec {
    Constant(f64),
    Ramp {
        start_bpm: f64,
        end_bpm: f64,
        #[serde(default)]
        curve: TempoRampCurve,
    },
    Curve(Expr),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TempoOverride {
    pub section: SectionRef,
    pub tempo: TempoSpec,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TempoDecl {
    pub default: TempoSpec,
    pub overrides: Vec<TempoOverride>,
    pub span: ByteSpan,
}

/// `bridge: G major` in a `key` declaration: the key of one section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyOverride {
    pub section: SectionRef,
    pub root: PitchClass,
    pub mode: KeyMode,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyDecl {
    pub root: PitchClass,
    pub mode: KeyMode,
    #[serde(default)]
    pub overrides: Vec<KeyOverride>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormEntry {
    pub section: Ident,
    pub bars: u32,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormDecl {
    pub entries: Vec<FormEntry>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HarmonyAtom {
    Chord(ChordSpec, ByteSpan),
    Interpolation(Expr),
    RepeatPrev(ByteSpan),
    NoChord(ByteSpan),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HarmonyBar {
    pub atoms: Vec<HarmonyAtom>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HarmonyDecl {
    pub section: SectionRef,
    pub bars: Vec<HarmonyBar>,
    pub repeat: u32,
    pub span: ByteSpan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PatchKind {
    Instrument,
    Fx,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeStmt {
    pub name: Ident,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PatchDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub params: Vec<ParamDecl>,
    pub kind: PatchKind,
    pub stmts: Vec<Stmt>,
    /// The block's trailing expression, if any (`out` statements are in `stmts`).
    pub out_expr: Option<Expr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartKind {
    Poly,
    Mono,
    MonoLegato,
    PolyLegato,
    Drums,
    Vocal { voice: String, mode: VocalMode },
}

/// Octave-window or closest-voicing folding applied to chord-degree notes (`^n_o`)
/// when a part body is placed against the form's harmony.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum PartVoicingSpec {
    /// Fold resolved degree pitches by octaves into `[low, high]`.
    Window { low: f64, high: f64 },
    /// Smooth voice-leading: fold each chord's degree pitches by octaves closest to the
    /// previous chord's centroid (starting at `center`, optionally bounded within `[low, high]`).
    Closest {
        center: f64,
        low: Option<f64>,
        high: Option<f64>,
    },
}

/// Optional section-boundary options on a `part` declaration (`[spill]`, `[spill = 2beats]`,
/// `[pickup = 1beats]`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartBoundary {
    /// Allow trailing notes past the section's end without truncation or `E0365`.
    #[serde(default)]
    pub spill: bool,
    /// Optional maximum spill duration past the section's end (`None` = up to form end).
    #[serde(default)]
    pub spill_max: Option<Expr>,
    /// Optional leading pickup duration before the section's start.
    #[serde(default)]
    pub pickup: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartBody {
    pub local_meter: Option<Meter>,
    pub local_harmony: Option<(Vec<HarmonyBar>, u32)>,
    #[serde(default)]
    pub voicing: Option<PartVoicingSpec>,
    pub score: Option<ScoreBlock>,
    pub drums: Option<DrumsBlock>,
    /// `lyrics "..."` written as a plain string literal.
    pub lyrics: Option<(String, ByteSpan)>,
    /// `lyrics <expr>` written as any other expression (for example a shared `let`), to be
    /// evaluated to a string by the compiler. At most one of `lyrics` and `lyrics_expr` is set.
    #[serde(default)]
    pub lyrics_expr: Option<Expr>,
    pub modifiers: Vec<Expr>,
    pub span: ByteSpan,
}

impl PartBody {
    /// A body without a score, for a part made of an expression.
    pub fn empty(span: ByteSpan) -> Self {
        PartBody {
            local_meter: None,
            local_harmony: None,
            voicing: None,
            score: None,
            drums: None,
            lyrics: None,
            lyrics_expr: None,
            modifiers: Vec::new(),
            span,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub section: Option<SectionRef>,
    #[serde(default)]
    pub boundary: PartBoundary,
    pub kind: PartKind,
    pub body: PartBody,
    pub pattern_expr: Option<Expr>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverrideDecl {
    pub section: SectionRef,
    pub part: Ident,
    pub bars: Option<BarRange>,
    /// `[..., incoming = clip]`; `Ring` when not written.
    #[serde(default)]
    pub incoming: IncomingSustains,
    pub body: PartBody,
    pub span: ByteSpan,
}

/// What an `override` does with the part's notes that start before its window
/// and are still sounding at its start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IncomingSustains {
    /// `incoming = ring` (the default): they sound on, as in the full piece.
    #[default]
    Ring,
    /// `incoming = clip`: they stop at the start of the window.
    Clip,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackDecl {
    pub is_pub: bool,
    pub name: Ident,
    /// The part it plays, when the first stage is a plain name.
    pub part: Option<Ident>,
    /// Without `part`, the first stage: the instrument, or a pattern written in
    /// place that `inserts[0]` plays. Only evaluation tells them apart.
    pub device: Expr,
    pub inserts: Vec<Expr>,
    pub output_bus: Ident,
    /// Output fader expression following `@`, in dB.
    pub gain_db: Option<Expr>,
    pub pan: Option<Expr>,
    pub sends: Option<Expr>,
    pub span: ByteSpan,
}

impl TrackDecl {
    /// The instrument and the inserts after it. `inline_source`: the first
    /// stage evaluated to a pattern, so the next one is the instrument.
    pub fn chain(&self, inline_source: bool) -> (&Expr, &[Expr]) {
        match self.inserts.split_first() {
            Some((instrument, inserts)) if inline_source => (instrument, inserts),
            _ => (&self.device, &self.inserts),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BusDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub inserts: Vec<Expr>,
    pub output_bus: Option<Ident>,
    /// Output fader expression following `@`, in dB.
    pub gain_db: Option<Expr>,
    pub pan: Option<Expr>,
    pub sends: Option<Expr>,
    pub span: ByteSpan,
}

/// How `automate x: a -> b <shape>` moves from `a` to `b` across its span.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RampShape {
    /// A straight line across the span (also the reading when no shape word is written).
    #[default]
    Linear,
    /// An ease-in-out (smoothstep) ramp across the span.
    Smooth,
    /// Holds `a` for the span and jumps to `b` at its end.
    Step,
    /// Holds `a` for the span and transitions to `b` with a short de-clicked micro-ramp.
    SmoothStep,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AutomateBody {
    Ramp {
        from: Expr,
        to: Expr,
        shape: RampShape,
    },
    Curve(Expr),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutomateDecl {
    pub target_path: Vec<Ident>,
    pub section: Option<SectionRef>,
    pub bars: Option<BarRange>,
    pub body: AutomateBody,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MuteDecl {
    pub targets: Vec<Vec<Ident>>,
    pub window: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckRuleAst {
    pub name: Ident,
    pub args: Vec<CallArg>,
    pub span: ByteSpan,
}

pub type GateRuleAst = CheckRuleAst;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CheckKind {
    Rules {
        target: Ident,
        rules: Vec<CheckRuleAst>,
    },
    Assert {
        expr: Expr,
        /// The text reported when the assertion fails: any expression giving a string.
        message: Option<Expr>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckDecl {
    pub kind: CheckKind,
    pub span: ByteSpan,
}

pub type GateDecl = CheckDecl;

// ============================================================================
// Score & Drums Modal AST
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreBlock {
    pub segments: Vec<ScoreSegment>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreSegment {
    pub bars: Vec<ScoreBar>,
    pub repeat: u32,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreBar {
    pub items: Vec<ScoreItem>,
    pub span: ByteSpan,
    /// `|1`, `|2` or `|1,3` written at the bar's opening barline: from this bar to the
    /// next ending marker or the end of its `* N` segment, the bars play only on the
    /// listed passes (a first or second ending, volta).
    #[serde(default)]
    pub ending: Option<Ending>,
}

/// The passes (counted from 1) on which the bars of a repeat ending play.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ending {
    pub passes: Vec<u32>,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PitchAtom {
    Scientific {
        text: String,
        midi: f64,
        span: ByteSpan,
    },
    ChordDegree {
        degree: i8,
        accidental: i8,
        octave: i8,
        span: ByteSpan,
    },
    Mute(ByteSpan),
}

/// How a compound glide (`a~>b` / `a~>>b` / `@glide(..., align = onset)`) aligns its
/// start and target pitches in time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GlideAlign {
    /// Default (`a~>b`): holds `from` for the first half of the written duration and glides
    /// into `to` for the second half.
    #[default]
    Split,
    /// Onset-aligned (`a~>>b` or `@glide(..., align = onset)`): starts gliding from `from`
    /// to `to` right at the written onset and holds `to` for the full written duration.
    Onset,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlidingPitch {
    pub from: PitchAtom,
    pub to: Option<PitchAtom>,
    #[serde(default)]
    pub align: GlideAlign,
    pub tie_next: bool,
    #[serde(default)]
    pub annotations: Vec<NoteAnnotation>,
    pub span: ByteSpan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurationSpec {
    /// Numerator in quarter-beats (e.g., whole = 4/1, quarter = 1/1, dotted eighth = 3/4, quarter triplet = 1/3).
    pub beats_numer: i64,
    pub beats_denom: i64,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum NoteAnnotation {
    Dynamic {
        name: String,
        velocity: f32,
        span: ByteSpan,
    },
    Velocity {
        expr: Expr,
        span: ByteSpan,
    },
    Glide {
        expr: Expr,
        #[serde(default)]
        align: Option<GlideAlign>,
        span: ByteSpan,
    },
    Articulation {
        name: String,
        args: Vec<CallArg>,
        span: ByteSpan,
    },
    /// `@<` (crescendo) or `@>` (decrescendo): the velocity moves from this note to the
    /// next note carrying a dynamic or `@vel(...)`.
    Hairpin {
        kind: HairpinKind,
        span: ByteSpan,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HairpinKind {
    Crescendo,
    Decrescendo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScoreItem {
    Note {
        pitch: GlidingPitch,
        duration: Option<DurationSpec>,
        annotations: Vec<NoteAnnotation>,
        slur_start: bool,
        slur_end: bool,
        span: ByteSpan,
        /// Written `:g`: a grace note, taking no time of its own in the bar. It sounds
        /// at the onset of the next note or chord and delays it.
        #[serde(default)]
        grace: bool,
    },
    Chord {
        pitches: Vec<GlidingPitch>,
        duration: Option<DurationSpec>,
        annotations: Vec<NoteAnnotation>,
        slur_start: bool,
        slur_end: bool,
        span: ByteSpan,
        /// Written `:g`: a grace chord (see `Note`).
        #[serde(default)]
        grace: bool,
    },
    Rest {
        duration: Option<DurationSpec>,
        span: ByteSpan,
    },
    Interpolation {
        expr: Expr,
        span: ByteSpan,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DrumStepKind {
    Hit,
    Accent,
    Open,
    Ghost,
    Rest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrumLane {
    pub name: Ident,
    pub steps: Vec<(DrumStepKind, ByteSpan)>,
    pub span: ByteSpan,
    /// Barlines inside the lane (`kick: x . . . | x x x x`): the index into `steps`
    /// of the first step of each bar after the first.
    #[serde(default)]
    pub barlines: Vec<usize>,
    /// Annotations glued to a step (`x@pp`, `X@vel(70%)`, `x@flam`), by index into `steps`.
    #[serde(default)]
    pub step_annotations: Vec<(usize, Vec<NoteAnnotation>)>,
}

impl DrumLane {
    /// The steps of each bar of the lane, split at its barlines.
    pub fn bars(&self) -> Vec<&[(DrumStepKind, ByteSpan)]> {
        let mut out = Vec::with_capacity(self.barlines.len() + 1);
        let mut start = 0;
        for &b in &self.barlines {
            let b = b.clamp(start, self.steps.len());
            out.push(&self.steps[start..b]);
            start = b;
        }
        out.push(&self.steps[start..]);
        out
    }

    /// The annotations glued to step `index`.
    pub fn annotations_of(&self, index: usize) -> &[NoteAnnotation] {
        self.step_annotations
            .iter()
            .find(|(i, _)| *i == index)
            .map_or(&[], |(_, a)| a.as_slice())
    }
}

impl DrumGroup {
    /// Bars the group lasts on one pass: those of its longest lane.
    pub fn bar_count(&self) -> usize {
        self.lanes
            .iter()
            .map(|l| l.barlines.len() + 1)
            .max()
            .unwrap_or(1)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrumGroup {
    pub lanes: Vec<DrumLane>,
    pub repeat: u32,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrumsBlock {
    pub groups: Vec<DrumGroup>,
    pub span: ByteSpan,
}

// ============================================================================
// Expressions & Dimensional Literals
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnitSuffix {
    None,
    Hz,
    KHz,
    Seconds,
    Millis,
    Db,
    DbTp,
    Lufs,
    Lu,
    Percent,
    Bpm,
    Semitones,
    Cents,
    Ticks,
    Beats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnaryOp {
    Neg,
    Pos,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
    Range,
    Arrow,
    SendAt,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallArg {
    pub name: Option<Ident>,
    pub value: Expr,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RecordEntry {
    Field {
        key: String,
        value: Expr,
        span: ByteSpan,
    },
    Spread {
        expr: Expr,
        span: ByteSpan,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExprKind {
    Number {
        value: f64,
        unit: UnitSuffix,
        raw: String,
    },
    Bool(bool),
    StringLit(String),
    PitchLit {
        text: String,
        midi: f64,
    },
    Ident(String),
    Field {
        base: Box<Expr>,
        field: Ident,
    },
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<CallArg>,
    },
    List(Vec<Expr>),
    Spread(Box<Expr>),
    Record(Vec<RecordEntry>),
    /// Shared, so that a closure made each time the expression is evaluated does not
    /// copy the function's source.
    Lambda {
        params: Arc<[ParamDecl]>,
        body: Arc<Expr>,
    },
    Score(ScoreBlock),
    Drums(DrumsBlock),
    PrefixCmp {
        op: BinaryOp,
        rhs: Box<Expr>,
    },
    Block {
        stmts: Vec<Stmt>,
        tail: Option<Box<Expr>>,
    },
    If {
        cond: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Option<Box<Expr>>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: ByteSpan,
}

impl Expr {
    /// A call that is a statement in a `patch` body and never its output value:
    /// `oversample(n)` or `delay.write(d, x)`.
    pub fn is_patch_statement_call(&self) -> bool {
        let ExprKind::Call { callee, .. } = &self.kind else {
            return false;
        };
        match &callee.kind {
            ExprKind::Ident(name) => name == "oversample",
            ExprKind::Field { base, field } => {
                field.name == "write" && matches!(&base.kind, ExprKind::Ident(b) if b == "delay")
            }
            _ => false,
        }
    }
}
