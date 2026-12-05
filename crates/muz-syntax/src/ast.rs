//! Typed AST structures lowered from the lossless CST.
//!
//! Every node carries its `ByteSpan` so `muz-sema` can populate `SourceSpanTable`
//! separately from line-shift-invariant `SemanticHash` calculations.

use muz_types::{ByteSpan, ChordSpec, KeyMode, Meter, PitchClass, VocalMode};
use serde::{Deserialize, Serialize};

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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TempoSpec {
    Constant(f64),
    Ramp { start_bpm: f64, end_bpm: f64 },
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartBody {
    pub local_meter: Option<Meter>,
    pub local_harmony: Option<(Vec<HarmonyBar>, u32)>,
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartDecl {
    pub is_pub: bool,
    pub name: Ident,
    pub section: Option<SectionRef>,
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
    pub part: Option<Ident>,
    pub device: Expr,
    pub inserts: Vec<Expr>,
    pub output_bus: Ident,
    /// Output fader expression following `@`, in dB.
    pub gain_db: Option<Expr>,
    pub pan: Option<Expr>,
    pub sends: Option<Expr>,
    pub span: ByteSpan,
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
        message: Option<String>,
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlidingPitch {
    pub from: PitchAtom,
    pub to: Option<PitchAtom>,
    pub tie_next: bool,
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
        span: ByteSpan,
    },
    Articulation {
        name: String,
        args: Vec<CallArg>,
        span: ByteSpan,
    },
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
    },
    Chord {
        pitches: Vec<GlidingPitch>,
        duration: Option<DurationSpec>,
        annotations: Vec<NoteAnnotation>,
        slur_start: bool,
        slur_end: bool,
        span: ByteSpan,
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
    Lambda {
        params: Vec<ParamDecl>,
        body: Box<Expr>,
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
