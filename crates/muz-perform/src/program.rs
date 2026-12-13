//! The performance VM: every `with` modifier is lowered to a short list of [`PerformOp`]s
//! over a columnar [`ToneTable`], in the order the modifiers are written.
//!
//! An op is either a table op (a stable sort, or an expansion that copies every row) or a
//! [`Kernel`]: register code that runs once per row, in row order. A kernel has three
//! sections: `init` runs once before the first row, `row` once per row, and `finish` once
//! after the last. Registers are scalar `f64`s that keep their values from section to
//! section and from row to row, so a kernel can carry state along the table (a scan) as
//! well as compute each row on its own. `f32` columns (velocity) are read exactly and
//! written rounded; [`UnaryOp::Single`] rounds an intermediate to `f32` so that code can
//! reproduce `f32` arithmetic bit for bit.
//!
//! A row reads its own row as it currently is, and other rows (at a fixed offset, never
//! further than the program's radius) as the table stood when the kernel began. The radius
//! is inferred from the code when a program is built and checked by
//! [`PerformProgram::verify`] against [`MAX_RADIUS`] before anything runs, together with
//! every register being written before it is read, every global being set before it is
//! read, and every operand being in range.

use crate::{
    PartClock, PerformedTone, StringFamilyId, StringPlanRejection, StringPlanTarget,
    StringPlanWarning, ToneTable,
};
use muz_score::perform_fn::FnFault;
use muz_score::{
    ArgUnit, ModifierError, PartPerformanceData, PerformModifier, ScoreGesture, TonePerformanceMeta,
};
use muz_types::DiagCode;
use muz_types::{
    DefId, FormSpine, GestureKind, PitchClass, ScoreTick, Seconds, StringConstraint,
    StringHarmonic, TieFrom,
};
use std::collections::BTreeMap;

/// A slice of a program's constant pool: `len` values from `start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstRange {
    pub start: u32,
    pub len: u32,
}

/// Number of registers a kernel has.
pub const REGISTERS: usize = 64;

/// Number of global slots a program has, for values one kernel hands to a later one.
pub const GLOBALS: usize = 8;

/// Furthest a program may read from a row's own position.
pub const MAX_RADIUS: u8 = 8;

/// Most copies an [`PerformOp::Expand`] may make of each row.
pub const MAX_COPIES: u16 = 256;

/// Most instructions one section of a kernel may run for one row (or for `init` or
/// `finish`) before the program is stopped.
pub const MAX_STEPS: u32 = 1 << 24;

/// A value a kernel can load for a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    /// Onset in seconds. Writable.
    Onset,
    /// Note-off in seconds. Writable.
    Release,
    /// Pitch as a MIDI note number. Writable.
    Pitch,
    /// Velocity in `[0, 1]`, stored as `f32`. Writable.
    Velocity,
    /// Written start of the tone, in score ticks.
    TickStart,
    /// Written end of the tone, in score ticks.
    TickEnd,
    /// Ticks since the start of the bar the tone starts in.
    InBar,
    /// Length of that bar in ticks.
    BarTicks,
    /// Whole bars since the meter last changed, or since the section began.
    BarInRun,
    /// Ticks since the start of the section occurrence.
    InSection,
    /// Index of the section occurrence in the form.
    Occurrence,
    /// Index of the row in the table.
    Row,
    /// Which copy of its row this row is, after the last [`PerformOp::Expand`] (0 before).
    Copy,
    /// 1 when the tone is tied from another, else 0.
    Tied,
}

impl Column {
    pub fn is_writable(self) -> bool {
        matches!(
            self,
            Self::Onset | Self::Release | Self::Pitch | Self::Velocity
        )
    }

    /// Whether the column is stored in the table (and so can key a sort).
    pub fn is_stored(self) -> bool {
        matches!(
            self,
            Self::Onset
                | Self::Release
                | Self::Pitch
                | Self::Velocity
                | Self::TickStart
                | Self::TickEnd
        )
    }

    fn reads_position(self) -> bool {
        matches!(
            self,
            Self::InBar | Self::BarTicks | Self::BarInRun | Self::InSection | Self::Occurrence
        )
    }
}

/// A structural id column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdColumn {
    Tone,
    Voicing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Move,
    Neg,
    Abs,
    /// 1 for 0, else 0.
    Not,
    /// To the nearest integer, halves away from zero.
    Round,
    Floor,
    Sin,
    /// Rounds to the nearest `f32`.
    Single,
    Ceil,
    /// Toward zero.
    Trunc,
    Sqrt,
    Exp,
    Exp2,
    /// Natural logarithm.
    Ln,
    Log2,
    Cos,
    Tan,
    Tanh,
    Atan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    /// `a.min(b)`: the other operand when one is NaN.
    Min,
    /// `a.max(b)`: the other operand when one is NaN.
    Max,
    /// Floor division of the operands as integers; NaN when it is undefined.
    IDiv,
    /// Euclidean remainder of the operands as integers; NaN when it is undefined.
    IRem,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    /// `a.rem_euclid(b)` of the operands as they are.
    Rem,
    Pow,
    /// `a.atan2(b)`.
    Atan2,
    /// 1 when the operands are within `1e-6` of each other, as `.mz` `==` compares numbers.
    ApproxEq,
    /// 1 when [`BinaryOp::ApproxEq`] is 0 (so also when either operand is NaN).
    ApproxNe,
}

/// The kind of gesture [`Insn::Emit`] adds; the value register supplies its amount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    PitchBend,
    ControlChange { cc: u8 },
}

/// One instruction of a [`Kernel`]. Registers are indices below [`REGISTERS`]; a
/// comparison yields 1 or 0 and a condition is true when it is not 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Insn {
    Const {
        dst: u8,
        value: f64,
    },
    /// The column of the row `offset` away, as it stood when the kernel began (or of the
    /// row itself, as it is now, for offset 0). Past either end of the table, the row's own
    /// value as it stood when the kernel began.
    Load {
        dst: u8,
        col: Column,
        offset: i16,
    },
    /// 1 when there is a row `offset` away, else 0.
    Exists {
        dst: u8,
        offset: i16,
    },
    /// 1 when the row `offset` away exists and has the same id as this row, else 0.
    SameId {
        dst: u8,
        id: IdColumn,
        offset: i16,
    },
    /// Writes a writable column of the row.
    Store {
        col: Column,
        src: u8,
    },
    Unary {
        op: UnaryOp,
        dst: u8,
        src: u8,
    },
    Binary {
        op: BinaryOp,
        dst: u8,
        a: u8,
        b: u8,
    },
    /// `src.clamp(lo, hi)`.
    Clamp {
        dst: u8,
        src: u8,
        lo: u8,
        hi: u8,
    },
    /// `then` when `cond` is true, else `otherwise`.
    Select {
        dst: u8,
        cond: u8,
        then: u8,
        otherwise: u8,
    },
    /// Deterministic noise in `[-1, 1)` keyed by `seed` and the row's tone and voicing ids.
    Noise {
        dst: u8,
        seed: u64,
    },
    /// Seconds from the start of the piece to the tick in `tick` (rounded to a whole tick).
    Seconds {
        dst: u8,
        tick: u8,
    },
    /// Entry `index` (an integer) of the constant-pool slice `pool`.
    ConstAt {
        dst: u8,
        pool: ConstRange,
        index: u8,
    },
    /// An onset that would fall before the start of the piece: a little early (at most
    /// [`MAX_START_CLAMP_S`]) is moved to 0 and reported as a warning naming `modifier`,
    /// further is a [`PerformError::OnsetBeforeStart`].
    ClampAtStart {
        dst: u8,
        src: u8,
        modifier: &'static str,
    },
    RowCount {
        dst: u8,
    },
    GetGlobal {
        dst: u8,
        slot: u8,
    },
    SetGlobal {
        slot: u8,
        src: u8,
    },
    /// Replaces the row's id with one derived from its current tone id, `ordinal` (the
    /// modifier's place in its clause), `role` and the integer in `index`, so that an added
    /// tone keeps its id when other notes change around it.
    DeriveId {
        id: IdColumn,
        ordinal: u64,
        role: u64,
        index: u8,
    },
    /// Ties the row to the row `offset` away (as it stood when the kernel began), gliding
    /// for the seconds in `glide`. That row must exist.
    Tie {
        offset: i16,
        glide: u8,
    },
    /// Removes the row's tie.
    Untie,
    Emit {
        gesture: Gesture,
        at: u8,
        value: u8,
    },
    /// Stops the program with [`PerformError::Fault`] when `cond` is true.
    Fault {
        cond: u8,
        fault: FnFault,
    },
    /// Runs the next `len` instructions only when `cond` is true.
    If {
        cond: u8,
        len: u16,
    },
    /// Runs the next `len` instructions again for as long as `cond` is true when this
    /// instruction is reached.
    While {
        cond: u8,
        len: u16,
    },
}

impl Insn {
    pub fn name(self) -> &'static str {
        match self {
            Self::Const { .. } => "const",
            Self::Load { .. } => "load",
            Self::Exists { .. } => "exists",
            Self::SameId { .. } => "same_id",
            Self::Store { .. } => "store",
            Self::Unary { .. } => "unary",
            Self::Binary { .. } => "binary",
            Self::Clamp { .. } => "clamp",
            Self::Select { .. } => "select",
            Self::Noise { .. } => "noise",
            Self::Seconds { .. } => "seconds",
            Self::ConstAt { .. } => "const_at",
            Self::ClampAtStart { .. } => "clamp_at_start",
            Self::RowCount { .. } => "row_count",
            Self::GetGlobal { .. } => "get_global",
            Self::SetGlobal { .. } => "set_global",
            Self::DeriveId { .. } => "derive_id",
            Self::Tie { .. } => "tie",
            Self::Untie => "untie",
            Self::Emit { .. } => "emit",
            Self::If { .. } => "if",
            Self::While { .. } => "while",
            Self::Fault { .. } => "fault",
        }
    }

    /// The row offset the instruction reads, if it reads another row.
    pub fn offset(self) -> Option<i16> {
        match self {
            Self::Load { offset, .. }
            | Self::Exists { offset, .. }
            | Self::SameId { offset, .. }
            | Self::Tie { offset, .. } => (offset != 0).then_some(offset),
            _ => None,
        }
    }

    /// Whether the instruction needs a row, and so may only appear in a kernel's `row`.
    fn needs_row(self) -> bool {
        matches!(
            self,
            Self::Load { .. }
                | Self::Exists { .. }
                | Self::SameId { .. }
                | Self::Store { .. }
                | Self::Noise { .. }
                | Self::ClampAtStart { .. }
                | Self::DeriveId { .. }
                | Self::Tie { .. }
                | Self::Untie
                | Self::Fault { .. }
        )
    }

    /// Registers the instruction reads, and the one it writes.
    fn registers(self) -> ([Option<u8>; 3], Option<u8>) {
        match self {
            Self::Const { dst, .. }
            | Self::Load { dst, .. }
            | Self::Exists { dst, .. }
            | Self::SameId { dst, .. }
            | Self::Noise { dst, .. }
            | Self::RowCount { dst }
            | Self::GetGlobal { dst, .. } => ([None; 3], Some(dst)),
            Self::Store { src, .. } | Self::SetGlobal { src, .. } => {
                ([Some(src), None, None], None)
            }
            Self::Unary { dst, src, .. }
            | Self::ClampAtStart { dst, src, .. }
            | Self::Seconds { dst, tick: src }
            | Self::ConstAt {
                dst, index: src, ..
            } => ([Some(src), None, None], Some(dst)),
            Self::Binary { dst, a, b, .. } => ([Some(a), Some(b), None], Some(dst)),
            Self::Clamp { dst, src, lo, hi } => ([Some(src), Some(lo), Some(hi)], Some(dst)),
            Self::Select {
                dst,
                cond,
                then,
                otherwise,
            } => ([Some(cond), Some(then), Some(otherwise)], Some(dst)),
            Self::DeriveId { index, .. } => ([Some(index), None, None], None),
            Self::Tie { glide, .. } => ([Some(glide), None, None], None),
            Self::Untie => ([None; 3], None),
            Self::Emit { at, value, .. } => ([Some(at), Some(value), None], None),
            Self::If { cond, .. } | Self::While { cond, .. } | Self::Fault { cond, .. } => {
                ([Some(cond), None, None], None)
            }
        }
    }
}

/// Register code run over every row of the table; see the module documentation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kernel {
    /// What the kernel does, for listings and tests (the built-in it implements).
    pub label: &'static str,
    pub init: Vec<Insn>,
    pub row: Vec<Insn>,
    pub finish: Vec<Insn>,
}

impl Kernel {
    fn code(&self) -> impl Iterator<Item = &Insn> {
        self.init.iter().chain(&self.row).chain(&self.finish)
    }

    /// Furthest row, counted from its own, that the kernel reads.
    pub fn reach(&self) -> u16 {
        self.code()
            .filter_map(|insn| insn.offset())
            .map(i16::unsigned_abs)
            .max()
            .unwrap_or(0)
    }
}

/// Where [`PerformOp::Expand`] puts the copies of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// All copies of a row together, in row order.
    Interleave,
    /// Every row's copy 0, then every row's copy 1, and so on.
    Append,
}

/// One step of a [`PerformProgram`].
#[derive(Clone, Debug, PartialEq)]
pub enum PerformOp {
    Kernel(Kernel),
    /// Stable sort of the rows by a stored column.
    Sort {
        key: Column,
    },
    /// Stable sort that gathers the rows sharing an `id` (groups in the order of their
    /// first row) and orders each group by the stored column `key`, highest first when
    /// `descending`.
    Group {
        id: IdColumn,
        key: Column,
        descending: bool,
    },
    /// Replaces every row with `copies` copies of it, numbered by [`Column::Copy`].
    Expand {
        copies: u16,
        layout: Layout,
    },
}

impl PerformOp {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Kernel(k) => k.label,
            Self::Sort { .. } => "sort",
            Self::Group { .. } => "group",
            Self::Expand { .. } => "expand",
        }
    }

    /// Furthest row, counted from its own, that the op reads (0 for table ops).
    pub fn reach(&self) -> u16 {
        match self {
            Self::Kernel(k) => k.reach(),
            _ => 0,
        }
    }
}

/// Why a part could not be performed.
#[derive(Clone, Debug, PartialEq)]
pub enum PerformError {
    NeighborOutOfRadius {
        neighbor_offset: i16,
        radius: u8,
    },
    /// A program declares a radius above [`MAX_RADIUS`].
    RadiusTooLarge {
        radius: u8,
    },
    InvalidOperand {
        op: &'static str,
    },
    InvalidRegister(u8),
    UninitializedRegister(u8),
    /// A kernel reads a global slot no earlier code is sure to have set.
    UnsetGlobal(u8),
    /// A kernel ran more than [`MAX_STEPS`] instructions for one row.
    StepLimit {
        kernel: &'static str,
    },
    /// A kernel tied a row to the row `offset` away, and there is none.
    NoNeighbor {
        kernel: &'static str,
        offset: i16,
    },
    /// The part's score could not be lowered to tones.
    Lower(&'static str),
    /// A modifier carries a value the performance layer cannot honour as written.
    Modifier(ModifierError),
    StringPlan(StringPlanRejection),
    /// A timing modifier would start a tone before the piece does, by more than
    /// [`MAX_START_CLAMP_S`]. `onset_s` is the (negative) time it asked for.
    OnsetBeforeStart {
        modifier: &'static str,
        tone_id: DefId,
        onset_s: f64,
    },
    /// `error` was raised in the part's `with` clause `scope` (an index into
    /// [`PartPerformanceData::scopes`], which records where the clause is written), by its
    /// modifier `modifier` when that is known.
    InClause {
        scope: usize,
        modifier: Option<usize>,
        error: Box<PerformError>,
    },
    /// A performance function written in `.mz` raised `fault` on the note `tone_id`.
    Fault {
        kernel: &'static str,
        fault: FnFault,
        tone_id: DefId,
    },
    /// The op `op` left the note `tone_id` with a time (`field`: its onset or note-off)
    /// that is not finite or lies further than [`MAX_PERFORMED_S`] from the start.
    TimeOutOfRange {
        op: &'static str,
        tone_id: DefId,
        field: &'static str,
        value_s: f64,
    },
}

impl PerformError {
    /// The error itself, without the clause it was raised in.
    pub fn cause(&self) -> &PerformError {
        match self {
            Self::InClause { error, .. } => error.cause(),
            other => other,
        }
    }

    /// Where the error was written, given the part's performance data `perf`: the file and
    /// span of the `with` item whose modifier raised it, when that is known.
    pub fn written_at(&self, perf: &PartPerformanceData) -> Option<(String, muz_types::ByteSpan)> {
        match self {
            Self::InClause {
                scope,
                modifier: Some(m),
                ..
            } => {
                let clause = perf.scopes.get(*scope)?;
                Some((clause.file.clone(), *clause.item_spans.get(*m)?))
            }
            Self::StringPlan(rejection) => {
                let tone = match rejection {
                    StringPlanRejection::ConflictingTechnique { tone_id, .. }
                    | StringPlanRejection::ImpossibleConstraint { tone_id, .. }
                    | StringPlanRejection::UnavailableString { tone_id, .. }
                    | StringPlanRejection::InvalidMeasuredSubdivision { tone_id, .. } => *tone_id,
                    StringPlanRejection::ImpossibleChord(conflict) => conflict.notes.last()?.0,
                };
                if let StringPlanRejection::ConflictingTechnique { .. } = rejection
                    && let Some(source) = perf.tone_sources.get(&tone)
                {
                    let mark = perf.tone_meta.get(&tone).and_then(|m| m.articulation_span);
                    return Some((source.file.clone(), mark.unwrap_or(source.span)));
                }
                perf.source_of(tone)
                    .map(|source| (source.file.clone(), source.span))
            }
            _ => None,
        }
    }

    pub fn code(&self) -> DiagCode {
        match self {
            Self::InClause { error, .. } => error.code(),
            Self::NeighborOutOfRadius { .. }
            | Self::RadiusTooLarge { .. }
            | Self::InvalidOperand { .. }
            | Self::InvalidRegister(_)
            | Self::UninitializedRegister(_)
            | Self::UnsetGlobal(_) => DiagCode::E0516,
            Self::StepLimit { .. } => DiagCode::E0550,
            Self::NoNeighbor { .. } => DiagCode::E0551,
            Self::Lower(_) => DiagCode::E0517,
            Self::Modifier(e) => e.code(),
            Self::StringPlan(_) => DiagCode::E0558,
            Self::OnsetBeforeStart { .. } => DiagCode::E0518,
            Self::TimeOutOfRange { .. } => DiagCode::E0519,
            Self::Fault { .. } => DiagCode::E0555,
        }
    }
}

impl std::fmt::Display for PerformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeighborOutOfRadius {
                neighbor_offset,
                radius,
            } => write!(
                f,
                "performance op reads neighbor {neighbor_offset}, outside radius {radius}"
            ),
            Self::RadiusTooLarge { radius } => write!(
                f,
                "performance program radius {radius} exceeds the limit of {MAX_RADIUS}"
            ),
            Self::InvalidOperand { op } => {
                write!(f, "performance op `{op}` has an invalid operand")
            }
            Self::InvalidRegister(r) => {
                write!(f, "performance op uses register {r}, which does not exist")
            }
            Self::UninitializedRegister(r) => {
                write!(f, "performance op reads register {r} before it is loaded")
            }
            Self::UnsetGlobal(slot) => {
                write!(f, "performance op reads global {slot} before it is set")
            }
            Self::StepLimit { kernel } => write!(
                f,
                "performance kernel `{kernel}` runs more than {MAX_STEPS} steps for one note"
            ),
            Self::NoNeighbor { kernel, offset } => write!(
                f,
                "performance kernel `{kernel}` ties a note to row {offset}, which does not exist"
            ),
            Self::Lower(msg) => f.write_str(msg),
            Self::Modifier(e) => e.fmt(f),
            Self::StringPlan(rejection) => match rejection {
                StringPlanRejection::ConflictingTechnique { first, second, .. } => {
                    write!(f, "choose one of `@{first}` and `@{second}` on this note")
                }
                StringPlanRejection::ImpossibleConstraint {
                    pitch_midi,
                    constraint,
                    harmonic,
                    ..
                } => {
                    write!(f, "cannot realize {}", pitch_name(*pitch_midi))?;
                    match constraint {
                        StringConstraint::Auto => {}
                        StringConstraint::Open => f.write_str(" with `@open`")?,
                        StringConstraint::Stopped => f.write_str(" with `@stopped`")?,
                        StringConstraint::Required(s) => {
                            write!(f, " on required string index {s}")?;
                        }
                        StringConstraint::Prefer(s) => {
                            write!(f, " with preferred string index {s}")?;
                        }
                    }
                    match harmonic {
                        StringHarmonic::None => {}
                        StringHarmonic::Natural(n) => {
                            write!(f, " with natural harmonic (partial {n})")?;
                        }
                        StringHarmonic::Artificial(iv) => {
                            write!(f, " with artificial harmonic ({iv} st touch)")?;
                        }
                    }
                    f.write_str(
                        ": no playable physical fingering on this instrument satisfies the request",
                    )
                }
                StringPlanRejection::UnavailableString {
                    pitch_class,
                    family,
                    ..
                } => {
                    let pc = match pitch_class {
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
                    };
                    let family_name = match family {
                        StringFamilyId::Violin => "violin",
                        StringFamilyId::Viola => "viola",
                        StringFamilyId::Cello => "cello",
                        StringFamilyId::Contrabass => "contrabass",
                    };
                    write!(
                        f,
                        "requested {pc} string is not an open string on {family_name}; \
                         the physical string constraint cannot be realized"
                    )
                }
                StringPlanRejection::ImpossibleChord(conflict) => {
                    let names = conflict
                        .notes
                        .iter()
                        .map(|(_, midi)| pitch_name(*midi))
                        .collect::<Vec<_>>()
                        .join(", ");
                    write!(f, "cannot play {names} together")?;
                    if let Some((section, bar)) = &conflict.section_bar {
                        write!(f, " in `{section}`, bar {bar}")?;
                    }
                    write!(
                        f,
                        " at {} because {}",
                        ArgUnit::Seconds.show(conflict.at.0),
                        conflict.constraint.explanation()
                    )
                }
                StringPlanRejection::InvalidMeasuredSubdivision { value, .. } => write!(
                    f,
                    "invalid tremolo subdivision '{value}'; expected an integer from 1 to 64 for measured subdivisions, or 0 (or omitted) for unmeasured tremolo",
                ),
            },
            Self::InClause { error, .. } => error.fmt(f),
            Self::Fault { fault, .. } => write!(f, "performance function: {fault}"),
            Self::OnsetBeforeStart {
                modifier, onset_s, ..
            } => write!(
                f,
                "`{modifier}` moves a note to {}, before the start of the piece",
                ArgUnit::Seconds.show(*onset_s)
            ),
            Self::TimeOutOfRange {
                op, field, value_s, ..
            } => write!(
                f,
                "`{op}` moves a note's {field} to {}; a performed time must be finite and \
                 within {} of the start",
                ArgUnit::Seconds.show(*value_s),
                ArgUnit::Seconds.show(MAX_PERFORMED_S)
            ),
        }
    }
}

impl std::error::Error for PerformError {}

/// Something the performance layer changed that the score did not ask for.
#[derive(Clone, Debug, PartialEq)]
pub enum PerformWarning {
    /// A timing push was cut short by `lost_s`: the tone cannot start before the piece does.
    ClampedAtStart {
        modifier: &'static str,
        tone_id: DefId,
        lost_s: f64,
    },
    /// The part needed more voices than the cap, so `tone_id` was cut off while still
    /// held when `by` took its slot at `at_s`.
    VoiceStolen {
        tone_id: DefId,
        by: DefId,
        at_s: f64,
    },
    /// `warning` was raised while performing the part's `with` clause `scope` (an index
    /// into [`PartPerformanceData::scopes`]), by its modifier `modifier` when that is known.
    InClause {
        scope: usize,
        modifier: Option<usize>,
        warning: Box<PerformWarning>,
    },
    /// Notes that start at or after `end_s`, where the render stops (the end of the form
    /// plus its tail; `explicit_tail` when the piece declares one), and so are never
    /// heard. `notes` holds `(tone_id, pitch_midi, onset_s)` of each, in onset order.
    PastEnd {
        notes: Vec<(DefId, f64, f64)>,
        end_s: f64,
        explicit_tail: bool,
    },
    StringPlan {
        tone_id: DefId,
        warning: StringPlanWarning,
    },
    /// Multiple `vibrato` modifiers targeted the same note(s), which produces
    /// interleaved pitch-bend streams.
    StackedVibrato {
        tone_id: DefId,
        count: usize,
        /// Scope and item of the preceding vibrato on these tones.
        previous: Option<(usize, usize)>,
        section: Option<String>,
    },
    /// Two simultaneous notes of the same pitch with different durations had to stay
    /// voiced independently (e.g. distinct articulation or tie dependency), so a
    /// pitch-keyed backend may cut off the longer sustain on the shorter note-off.
    SamePitchOverlap {
        shorter_tone_id: DefId,
        longer_tone_id: DefId,
        pitch_midi: f64,
        at_s: f64,
    },
}

impl PerformWarning {
    pub fn code(&self) -> DiagCode {
        match self {
            Self::ClampedAtStart { .. } => DiagCode::W0358,
            Self::VoiceStolen { .. } => DiagCode::W0359,
            Self::PastEnd { .. } => DiagCode::W0357,
            Self::StringPlan {
                warning: StringPlanWarning::BowBudget { .. },
                ..
            } => DiagCode::W0355,
            Self::StringPlan {
                warning: StringPlanWarning::ComfortableReach { .. },
                ..
            } => DiagCode::W0356,
            Self::StackedVibrato { .. } => DiagCode::W0370,
            Self::SamePitchOverlap { .. } => DiagCode::W0371,
            Self::InClause { warning, .. } => warning.code(),
        }
    }

    /// The warning itself, without the clause it was raised in.
    pub fn cause(&self) -> &PerformWarning {
        match self {
            Self::InClause { warning, .. } => warning.cause(),
            other => other,
        }
    }
}

impl std::fmt::Display for PerformWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClampedAtStart {
                modifier, lost_s, ..
            } => write!(
                f,
                "`{modifier}` moves a note {:.1} ms before the start of the piece; it starts at 0",
                lost_s * 1000.0
            ),
            Self::VoiceStolen { at_s, .. } => write!(
                f,
                "more than {} notes sound at once; a held note is cut off at {at_s:.3} s",
                crate::DEFAULT_MAX_VOICES
            ),
            Self::InClause { warning, .. } => warning.fmt(f),
            Self::StackedVibrato { count, .. } => write!(
                f,
                "multiple `vibrato` modifiers target the same {count} note{}, producing \
                 interleaved pitch-bend streams",
                if *count == 1 { "" } else { "s" }
            ),
            Self::SamePitchOverlap {
                pitch_midi, at_s, ..
            } => write!(
                f,
                "simultaneous {} notes at {at_s:.3} s have different durations; the shorter \
                 note-off may cut off the longer sustain on pitch-keyed instruments (tag with \
                 `\"allow_overlap\"` to silence)",
                pitch_name(*pitch_midi)
            ),
            Self::StringPlan { warning, .. } => match warning {
                StringPlanWarning::BowBudget { budget_s } => write!(
                    f,
                    "slurred bow span exceeds the physical bow budget of {}",
                    ArgUnit::Seconds.show(*budget_s),
                ),
                StringPlanWarning::ComfortableReach {
                    string_idx,
                    position,
                    max_reach,
                } => write!(
                    f,
                    "left-hand position {} semitones above open on string index {string_idx} \
                     exceeds comfortable physical reach ({} semitones)",
                    muz_score::readable_number(*position),
                    muz_score::readable_number(*max_reach),
                ),
            },
            Self::PastEnd {
                notes,
                end_s,
                explicit_tail,
            } => {
                let count = notes.len();
                write!(
                    f,
                    "{count} note{} start{} after the render ends at {} (the end of the form \
                     plus {}) and {} never heard: ",
                    if count == 1 { "" } else { "s" },
                    if count == 1 { "s" } else { "" },
                    ArgUnit::Seconds.show(*end_s),
                    if *explicit_tail {
                        "its `tail`".to_owned()
                    } else {
                        format!(
                            "the default tail of {}",
                            ArgUnit::Seconds.show(muz_types::DEFAULT_TAIL_SECONDS)
                        )
                    },
                    if count == 1 { "is" } else { "are" },
                )?;
                for (i, (_, pitch, onset_s)) in notes.iter().take(MAX_NAMED_NOTES).enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(
                        f,
                        "{} at {}",
                        pitch_name(*pitch),
                        ArgUnit::Seconds.show(*onset_s)
                    )?;
                }
                if count > MAX_NAMED_NOTES {
                    write!(f, " and {} more", count - MAX_NAMED_NOTES)?;
                }
                Ok(())
            }
        }
    }
}

/// Most notes a [`PerformWarning::PastEnd`] names.
const MAX_NAMED_NOTES: usize = 3;

/// A MIDI pitch as a note name (`C4`, `F#2`), or the number when it is not a key.
fn pitch_name(midi: f64) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let key = midi.round();
    if (key - midi).abs() > 1e-6 || !(0.0..=127.0).contains(&key) {
        return format!("MIDI {}", muz_score::readable_number(midi));
    }
    let key = key as i64;
    format!("{}{}", NAMES[(key % 12) as usize], key / 12 - 1)
}

/// Furthest from the start of the piece any performed onset or note-off may lie: a day.
/// A modifier that moves a note further (or to a time that is not finite) is an error.
pub const MAX_PERFORMED_S: f64 = 86_400.0;

/// Largest amount by which a timing push may be cut short at the start of the piece.
/// A micro-timing push on the first downbeat saturates at time zero (and is reported as a
/// [`PerformWarning`]); asking for more than this is a [`PerformError`].
pub const MAX_START_CLAMP_S: f64 = 0.05;

/// A verified list of [`PerformOp`]s with the constants they refer to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformProgram {
    /// How far from its own row any op may read. [`PerformProgram::new`] infers it from
    /// the code; [`PerformProgram::verify`] rejects an op that reads further.
    pub radius: u8,
    pub ops: Vec<PerformOp>,
    /// Constant pool for [`Insn::ConstAt`] (groove templates, per-row values).
    pub consts: Vec<f64>,
    /// Index of the modifier each op was lowered from, parallel to `ops`; empty for a
    /// program built by hand.
    pub origins: Vec<usize>,
}

/// What performing a part's modifiers produced besides the edited tones.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformanceOutcome {
    pub derived_from: BTreeMap<DefId, DefId>,
    /// Exact selection after modifier filters. Only solo bowed strings need
    /// to release earlier stops as the strum travels across the bridge.
    pub(crate) strummed: std::collections::BTreeSet<DefId>,
    pub extra_gestures: Vec<(Seconds, GestureKind)>,
    pub warnings: Vec<PerformWarning>,
}

fn mix64(mut bits: u64) -> u64 {
    bits = bits.wrapping_add(0x9e3779b97f4a7c15);
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d049bb133111eb);
    bits ^ (bits >> 31)
}

/// Deterministic noise in `[-1, 1)` that depends only on the seed and the tone's own ids.
fn noise(voicing_id: DefId, tone_id: DefId, seed: u64) -> f64 {
    let bits = mix64(seed ^ voicing_id.0.rotate_left(23) ^ tone_id.0);
    (bits >> 11) as f64 / (1u64 << 52) as f64 - 1.
}

/// Id for a tone that a modifier adds (a grace note, a roll hit, a release sample). It is
/// derived from the tone it belongs to and the modifier's place in its clause, so a note
/// keeps its humanisation when other notes are added or removed around it.
fn derived_id(parent: DefId, ordinal: u64, role: u64, index: u64) -> DefId {
    let bits = mix64(mix64(mix64(parent.0) ^ ordinal) ^ (role << 32 | index));
    DefId(bits | 1 << 63)
}

fn clamp_at_start(
    onset_s: f64,
    modifier: &'static str,
    tone_id: DefId,
    warnings: &mut Vec<PerformWarning>,
) -> Result<f64, PerformError> {
    if onset_s >= 0.0 {
        return Ok(onset_s);
    }
    if -onset_s > MAX_START_CLAMP_S {
        return Err(PerformError::OnsetBeforeStart {
            modifier,
            tone_id,
            onset_s,
        });
    }
    warnings.push(PerformWarning::ClampedAtStart {
        modifier,
        tone_id,
        lost_s: -onset_s,
    });
    Ok(0.0)
}

fn truth(b: bool) -> f64 {
    if b { 1.0 } else { 0.0 }
}

fn unary(op: UnaryOp, x: f64) -> f64 {
    match op {
        UnaryOp::Move => x,
        UnaryOp::Neg => -x,
        UnaryOp::Abs => x.abs(),
        UnaryOp::Not => truth(x == 0.0),
        UnaryOp::Round => x.round(),
        UnaryOp::Floor => x.floor(),
        UnaryOp::Sin => x.sin(),
        UnaryOp::Single => x as f32 as f64,
        UnaryOp::Ceil => x.ceil(),
        UnaryOp::Trunc => x.trunc(),
        UnaryOp::Sqrt => x.sqrt(),
        UnaryOp::Exp => x.exp(),
        UnaryOp::Exp2 => x.exp2(),
        UnaryOp::Ln => x.ln(),
        UnaryOp::Log2 => x.log2(),
        UnaryOp::Cos => x.cos(),
        UnaryOp::Tan => x.tan(),
        UnaryOp::Tanh => x.tanh(),
        UnaryOp::Atan => x.atan(),
    }
}

// `ApproxNe` is the exact negation of `ApproxEq`, so NaN operands are not equal.
#[allow(clippy::neg_cmp_op_on_partial_ord)]
fn binary(op: BinaryOp, a: f64, b: f64) -> f64 {
    let integers = |f: fn(i64, i64) -> Option<i64>| {
        if a.is_finite() && b.is_finite() {
            f(a as i64, b as i64).map_or(f64::NAN, |v| v as f64)
        } else {
            f64::NAN
        }
    };
    match op {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => a / b,
        BinaryOp::Min => a.min(b),
        BinaryOp::Max => a.max(b),
        BinaryOp::IDiv => integers(i64::checked_div_euclid),
        BinaryOp::IRem => integers(i64::checked_rem_euclid),
        BinaryOp::Lt => truth(a < b),
        BinaryOp::Le => truth(a <= b),
        BinaryOp::Gt => truth(a > b),
        BinaryOp::Ge => truth(a >= b),
        BinaryOp::Eq => truth(a == b),
        BinaryOp::Ne => truth(a != b),
        BinaryOp::Rem => a.rem_euclid(b),
        BinaryOp::Pow => a.powf(b),
        BinaryOp::Atan2 => a.atan2(b),
        BinaryOp::ApproxEq => truth((a - b).abs() <= 1e-6),
        BinaryOp::ApproxNe => truth(!((a - b).abs() <= 1e-6)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Init,
    Row,
    Finish,
}

/// State a program carries from op to op.
struct Run {
    /// Copy number of every row after the last expansion.
    copy: Vec<u32>,
    globals: [f64; GLOBALS],
}

/// Everything a kernel section sees while it runs.
struct Machine<'a, 'c> {
    kernel: &'static str,
    consts: &'a [f64],
    table: &'a mut ToneTable,
    /// The table as it stood when the kernel began, when the kernel reads other rows.
    before: Option<&'a ToneTable>,
    copy: &'a [u32],
    clock: &'a PartClock<'c>,
    globals: &'a mut [f64; GLOBALS],
    regs: [f64; REGISTERS],
    outcome: &'a mut PerformanceOutcome,
}

impl Machine<'_, '_> {
    fn column(&self, rows: &ToneTable, col: Column, j: usize) -> f64 {
        if col.reads_position() {
            let at = self.clock.locate(rows.tick_start[j]);
            return match col {
                Column::InBar => at.in_bar as f64,
                Column::BarTicks => at.bar_ticks as f64,
                Column::BarInRun => at.bar_in_run as f64,
                Column::InSection => at.in_section as f64,
                _ => at.section as f64,
            };
        }
        match col {
            Column::Onset => rows.onset[j],
            Column::Release => rows.release[j],
            Column::Pitch => rows.pitch[j],
            Column::Velocity => f64::from(rows.velocity[j]),
            Column::TickStart => rows.tick_start[j].0 as f64,
            Column::TickEnd => rows.tick_end[j].0 as f64,
            Column::Row => j as f64,
            Column::Copy => f64::from(self.copy[j]),
            Column::Tied => truth(rows.tie_from[j].is_some()),
            _ => unreachable!("position column"),
        }
    }

    fn id(rows: &ToneTable, id: IdColumn, j: usize) -> DefId {
        match id {
            IdColumn::Tone => rows.tone_id[j],
            IdColumn::Voicing => rows.voicing_id[j],
        }
    }

    /// The row `offset` from `row`, if there is one.
    fn neighbour(&self, row: usize, offset: i16) -> Option<usize> {
        row.checked_add_signed(offset.into())
            .filter(|&j| j < self.table.len())
    }

    fn before(&self) -> &ToneTable {
        self.before
            .expect("snapshot for a kernel that reads other rows")
    }

    /// Runs one section; `row` is the row for the `row` section.
    fn exec(&mut self, code: &[Insn], row: Option<usize>) -> Result<(), PerformError> {
        let mut pc = 0;
        let mut steps: u32 = 0;
        // (header, end) of every loop being run.
        let mut loops: Vec<(usize, usize)> = Vec::new();
        loop {
            while let Some(&(header, end)) = loops.last()
                && pc == end
            {
                loops.pop();
                pc = header;
            }
            let Some(&insn) = code.get(pc) else {
                return Ok(());
            };
            steps += 1;
            if steps > MAX_STEPS {
                return Err(PerformError::StepLimit {
                    kernel: self.kernel,
                });
            }
            pc += 1;
            let i = row.unwrap_or(0);
            let r = |reg: u8| self.regs[usize::from(reg)];
            let value = match insn {
                Insn::Const { value, .. } => value,
                Insn::Load { col, offset, .. } => {
                    if offset == 0 {
                        self.column(self.table, col, i)
                    } else {
                        let j = self.neighbour(i, offset).unwrap_or(i);
                        self.column(self.before(), col, j)
                    }
                }
                Insn::Exists { offset, .. } => truth(self.neighbour(i, offset).is_some()),
                Insn::SameId { id, offset, .. } => {
                    truth(self.neighbour(i, offset).is_some_and(|j| {
                        let other = if offset == 0 {
                            &*self.table
                        } else {
                            self.before()
                        };
                        Self::id(other, id, j) == Self::id(self.table, id, i)
                    }))
                }
                Insn::Unary { op, src, .. } => unary(op, r(src)),
                Insn::Binary { op, a, b, .. } => binary(op, r(a), r(b)),
                Insn::Clamp { src, lo, hi, .. } => r(src).clamp(r(lo), r(hi)),
                Insn::Select {
                    cond,
                    then,
                    otherwise,
                    ..
                } => r(if r(cond) != 0.0 { then } else { otherwise }),
                Insn::Noise { seed, .. } => {
                    noise(self.table.voicing_id[i], self.table.tone_id[i], seed)
                }
                Insn::Seconds { tick, .. } => {
                    let tick = ScoreTick(r(tick).round() as i64);
                    self.clock.spine.ticks_to_seconds(tick).0
                }
                Insn::ConstAt { pool, index, .. } => {
                    let at = r(index);
                    let entry = (at >= 0.0 && at < f64::from(pool.len))
                        .then(|| pool.start as usize + at as usize);
                    *entry
                        .and_then(|e| self.consts.get(e))
                        .ok_or(PerformError::InvalidOperand { op: insn.name() })?
                }
                Insn::ClampAtStart { src, modifier, .. } => clamp_at_start(
                    r(src),
                    modifier,
                    self.table.tone_id[i],
                    &mut self.outcome.warnings,
                )?,
                Insn::RowCount { .. } => self.table.len() as f64,
                Insn::GetGlobal { slot, .. } => self.globals[usize::from(slot)],
                Insn::Store { col, src } => {
                    let v = r(src);
                    match col {
                        Column::Onset => self.table.onset[i] = v,
                        Column::Release => self.table.release[i] = v,
                        Column::Pitch => self.table.pitch[i] = v,
                        Column::Velocity => self.table.velocity[i] = v as f32,
                        _ => unreachable!("verified writable column"),
                    }
                    continue;
                }
                Insn::SetGlobal { slot, src } => {
                    self.globals[usize::from(slot)] = r(src);
                    continue;
                }
                Insn::DeriveId {
                    id,
                    ordinal,
                    role,
                    index,
                } => {
                    let derived = derived_id(self.table.tone_id[i], ordinal, role, r(index) as u64);
                    match id {
                        IdColumn::Tone => self.table.tone_id[i] = derived,
                        IdColumn::Voicing => self.table.voicing_id[i] = derived,
                    }
                    continue;
                }
                Insn::Tie { offset, glide } => {
                    let j = self.neighbour(i, offset).ok_or(PerformError::NoNeighbor {
                        kernel: self.kernel,
                        offset,
                    })?;
                    let tie = TieFrom {
                        prev_tone: self.before().tone_id[j],
                        glide: Seconds(r(glide)),
                    };
                    self.table.tie_from[i] = Some(tie);
                    continue;
                }
                Insn::Untie => {
                    self.table.tie_from[i] = None;
                    continue;
                }
                Insn::Emit { gesture, at, value } => {
                    let amount = r(value) as f32;
                    let kind = match gesture {
                        Gesture::PitchBend => GestureKind::PitchBend { semitones: amount },
                        Gesture::ControlChange { cc } => {
                            GestureKind::ControlChange { cc, value: amount }
                        }
                    };
                    self.outcome.extra_gestures.push((Seconds(r(at)), kind));
                    continue;
                }
                Insn::Fault { cond, fault } => {
                    if r(cond) != 0.0 {
                        return Err(PerformError::Fault {
                            kernel: self.kernel,
                            fault,
                            tone_id: self.table.tone_id[i],
                        });
                    }
                    continue;
                }
                Insn::If { cond, len } => {
                    if r(cond) == 0.0 {
                        pc += usize::from(len);
                    }
                    continue;
                }
                Insn::While { cond, len } => {
                    if r(cond) == 0.0 {
                        pc += usize::from(len);
                    } else {
                        loops.push((pc - 1, pc + usize::from(len)));
                    }
                    continue;
                }
            };
            let (_, Some(dst)) = insn.registers() else {
                unreachable!("an instruction with a value writes a register")
            };
            self.regs[usize::from(dst)] = value;
        }
    }
}

impl PerformProgram {
    /// A program over `ops`, with its radius set to the furthest any of them reads.
    pub fn new(ops: Vec<PerformOp>, consts: Vec<f64>) -> Self {
        let reach = ops.iter().map(PerformOp::reach).max().unwrap_or(0);
        Self {
            radius: u8::try_from(reach).unwrap_or(u8::MAX),
            ops,
            consts,
            origins: Vec::new(),
        }
    }

    fn pool(&self, range: ConstRange) -> Option<&[f64]> {
        let start = range.start as usize;
        self.consts
            .get(start..start.checked_add(range.len as usize)?)
    }

    /// Checks the program before it runs: the radius is within [`MAX_RADIUS`] and no
    /// instruction reads beyond it; every register is written before it is read and every
    /// global set before it is read; instructions that need a row appear only in a
    /// kernel's `row` section; blocks nest; and every operand is in range.
    pub fn verify(&self) -> Result<(), PerformError> {
        if self.radius > MAX_RADIUS {
            return Err(PerformError::RadiusTooLarge {
                radius: self.radius,
            });
        }
        if self.consts.iter().any(|v| v.is_nan()) {
            return Err(PerformError::InvalidOperand { op: "const_at" });
        }
        let mut globals = [false; GLOBALS];
        for op in &self.ops {
            match op {
                PerformOp::Kernel(k) => {
                    let mut defined = [false; REGISTERS];
                    self.verify_section(&k.init, Section::Init, &mut defined, &mut globals)?;
                    let after_init = defined;
                    // A global set for some rows is not set for a table without rows.
                    let mut row_globals = globals;
                    self.verify_section(&k.row, Section::Row, &mut defined, &mut row_globals)?;
                    let mut defined = after_init;
                    self.verify_section(&k.finish, Section::Finish, &mut defined, &mut globals)?;
                }
                PerformOp::Sort { key } | PerformOp::Group { key, .. } => {
                    if !key.is_stored() {
                        return Err(PerformError::InvalidOperand { op: op.name() });
                    }
                }
                PerformOp::Expand { copies, .. } => {
                    if !(1..=MAX_COPIES).contains(copies) {
                        return Err(PerformError::InvalidOperand { op: op.name() });
                    }
                }
            }
        }
        Ok(())
    }

    fn verify_section(
        &self,
        code: &[Insn],
        section: Section,
        defined: &mut [bool; REGISTERS],
        globals: &mut [bool; GLOBALS],
    ) -> Result<(), PerformError> {
        // (end, registers defined before the block) of every open block. What a block
        // writes is not counted after it: it may not run.
        let mut blocks: Vec<(usize, [bool; REGISTERS])> = Vec::new();
        for (pc, &insn) in code.iter().enumerate() {
            while let Some(&(end, before)) = blocks.last()
                && pc == end
            {
                *defined = before;
                blocks.pop();
            }
            let invalid = || PerformError::InvalidOperand { op: insn.name() };
            let (reads, write) = insn.registers();
            for reg in reads.into_iter().flatten() {
                let slot = defined
                    .get(usize::from(reg))
                    .ok_or(PerformError::InvalidRegister(reg))?;
                if !slot {
                    return Err(PerformError::UninitializedRegister(reg));
                }
            }
            if let Some(offset) = insn.offset()
                && offset.unsigned_abs() > u16::from(self.radius)
            {
                return Err(PerformError::NeighborOutOfRadius {
                    neighbor_offset: offset,
                    radius: self.radius,
                });
            }
            if insn.needs_row() && section != Section::Row {
                return Err(invalid());
            }
            match insn {
                Insn::Const { value, .. } if value.is_nan() => return Err(invalid()),
                Insn::Store { col, .. } if !col.is_writable() => return Err(invalid()),
                Insn::ConstAt { pool, .. } if pool.len == 0 || self.pool(pool).is_none() => {
                    return Err(invalid());
                }
                Insn::GetGlobal { slot, .. } => {
                    let set = globals.get(usize::from(slot)).ok_or_else(invalid)?;
                    if !set {
                        return Err(PerformError::UnsetGlobal(slot));
                    }
                }
                Insn::SetGlobal { slot, .. } => {
                    let set = globals.get_mut(usize::from(slot)).ok_or_else(invalid)?;
                    if blocks.is_empty() {
                        *set = true;
                    }
                }
                Insn::If { len, .. } | Insn::While { len, .. } => {
                    let end = pc + 1 + usize::from(len);
                    let limit = blocks.last().map_or(code.len(), |&(end, _)| end);
                    if end > limit {
                        return Err(invalid());
                    }
                    blocks.push((end, *defined));
                }
                _ => {}
            }
            if let Some(reg) = write {
                *defined
                    .get_mut(usize::from(reg))
                    .ok_or(PerformError::InvalidRegister(reg))? = true;
            }
        }
        Ok(())
    }

    /// Runs the program over `tones`, which may gain rows and change order. Positional
    /// columns (bar and section phase) are read from `clock`.
    pub fn execute(
        &self,
        tones: &mut Vec<PerformedTone>,
        clock: &PartClock,
        outcome: &mut PerformanceOutcome,
    ) -> Result<(), PerformError> {
        self.execute_located(tones, clock, outcome, None)
            .map_err(|(_, e)| e)
    }

    /// [`Self::execute`], also returning the modifier (from `origins`) whose op failed.
    /// Warnings raised while performing clause `scope` are wrapped in
    /// [`PerformWarning::InClause`] with the modifier that raised them.
    fn execute_located(
        &self,
        tones: &mut Vec<PerformedTone>,
        clock: &PartClock,
        outcome: &mut PerformanceOutcome,
        scope: Option<usize>,
    ) -> Result<(), (Option<usize>, PerformError)> {
        let mut table = ToneTable::from_tones(tones);
        self.run_located(&mut table, clock, outcome, scope)?;
        for (&id, &row) in table.tone_id.iter().zip(&table.source) {
            let parent = tones[row as usize].tone_id;
            if id != parent {
                let written = outcome.derived_from.get(&parent).copied().unwrap_or(parent);
                outcome.derived_from.insert(id, written);
            }
        }
        *tones = table.into_tones(tones);
        Ok(())
    }

    /// Runs the program over a tone table. Nothing runs unless [`PerformProgram::verify`]
    /// accepts the program.
    pub fn run(
        &self,
        table: &mut ToneTable,
        clock: &PartClock,
        outcome: &mut PerformanceOutcome,
    ) -> Result<(), PerformError> {
        self.run_located(table, clock, outcome, None)
            .map_err(|(_, e)| e)
    }

    fn run_located(
        &self,
        table: &mut ToneTable,
        clock: &PartClock,
        outcome: &mut PerformanceOutcome,
        scope: Option<usize>,
    ) -> Result<(), (Option<usize>, PerformError)> {
        self.verify().map_err(|e| (None, e))?;
        let mut run = Run {
            copy: vec![0; table.len()],
            globals: [0.0; GLOBALS],
        };
        for (index, op) in self.ops.iter().enumerate() {
            let origin = self.origins.get(index).copied();
            let warned = outcome.warnings.len();
            let tag = |outcome: &mut PerformanceOutcome| {
                if let Some(scope) = scope {
                    let raised: Vec<_> = outcome.warnings.drain(warned..).collect();
                    outcome.warnings.extend(raised.into_iter().map(|warning| {
                        PerformWarning::InClause {
                            scope,
                            modifier: origin,
                            warning: Box::new(warning),
                        }
                    }));
                }
            };
            match op {
                PerformOp::Kernel(kernel) => {
                    let ran = self.run_kernel(kernel, table, clock, &mut run, outcome);
                    tag(outcome);
                    ran.map_err(|e| (origin, e))?
                }
                PerformOp::Sort { key } => {
                    let keys = sort_keys(table, *key);
                    let mut order: Vec<usize> = (0..table.len()).collect();
                    order.sort_by(|&a, &b| keys[a].total_cmp(&keys[b]));
                    table.permute(&order);
                    run.copy = order.iter().map(|&i| run.copy[i]).collect();
                }
                PerformOp::Group {
                    id,
                    key,
                    descending,
                } => {
                    let keys = sort_keys(table, *key);
                    let ids = match id {
                        IdColumn::Tone => &table.tone_id,
                        IdColumn::Voicing => &table.voicing_id,
                    };
                    // Each group sorts where its first row stands.
                    let mut first: BTreeMap<DefId, usize> = BTreeMap::new();
                    for (row, group) in ids.iter().enumerate() {
                        first.entry(*group).or_insert(row);
                    }
                    let mut order: Vec<usize> = (0..table.len()).collect();
                    order.sort_by(|&a, &b| {
                        let by_key = keys[a].total_cmp(&keys[b]);
                        first[&ids[a]].cmp(&first[&ids[b]]).then(if *descending {
                            by_key.reverse()
                        } else {
                            by_key
                        })
                    });
                    table.permute(&order);
                    run.copy = order.iter().map(|&i| run.copy[i]).collect();
                }
                PerformOp::Expand { copies, layout } => {
                    let n = usize::from(*copies);
                    let mut out = ToneTable::with_capacity(table.len() * n);
                    let mut copy = Vec::with_capacity(table.len() * n);
                    let mut push = |row: usize, k: usize| {
                        out.push_row(table, row);
                        copy.push(k as u32);
                    };
                    match layout {
                        Layout::Interleave => {
                            (0..table.len()).for_each(|row| (0..n).for_each(|k| push(row, k)))
                        }
                        Layout::Append => {
                            (0..n).for_each(|k| (0..table.len()).for_each(|row| push(row, k)))
                        }
                    }
                    *table = out;
                    run.copy = copy;
                }
            }
            check_times(table, op.name()).map_err(|e| (origin, e))?;
        }
        Ok(())
    }

    fn run_kernel(
        &self,
        kernel: &Kernel,
        table: &mut ToneTable,
        clock: &PartClock,
        run: &mut Run,
        outcome: &mut PerformanceOutcome,
    ) -> Result<(), PerformError> {
        let before = (kernel.reach() > 0).then(|| table.clone());
        let rows = table.len();
        let mut machine = Machine {
            kernel: kernel.label,
            consts: &self.consts,
            table,
            before: before.as_ref(),
            copy: &run.copy,
            clock,
            globals: &mut run.globals,
            regs: [0.0; REGISTERS],
            outcome,
        };
        machine.exec(&kernel.init, None)?;
        if !kernel.row.is_empty() {
            for i in 0..rows {
                machine.exec(&kernel.row, Some(i))?;
            }
        }
        machine.exec(&kernel.finish, None)
    }
}

/// The values of a stored column, as `f64`s, for a sort.
fn sort_keys(table: &ToneTable, key: Column) -> Vec<f64> {
    match key {
        Column::Onset => table.onset.clone(),
        Column::Release => table.release.clone(),
        Column::Pitch => table.pitch.clone(),
        Column::Velocity => table.velocity.iter().map(|&v| v.into()).collect(),
        Column::TickStart => table.tick_start.iter().map(|t| t.0 as f64).collect(),
        Column::TickEnd => table.tick_end.iter().map(|t| t.0 as f64).collect(),
        _ => unreachable!("verified sort key"),
    }
}

/// Refuses a row whose onset or note-off `op` left non-finite or beyond
/// [`MAX_PERFORMED_S`], so that a runaway modifier is an error instead of a note that is
/// silently never heard.
fn check_times(table: &ToneTable, op: &'static str) -> Result<(), PerformError> {
    let columns = [("onset", &table.onset), ("note-off", &table.release)];
    for (field, column) in columns {
        if let Some(row) = column
            .iter()
            .position(|t| !(t.is_finite() && t.abs() <= MAX_PERFORMED_S))
        {
            return Err(PerformError::TimeOutOfRange {
                op,
                tone_id: table.tone_id[row],
                field,
                value_s: column[row],
            });
        }
    }
    Ok(())
}

/// Lowers one `with` clause to a program, in written order. `ordinal_base` numbers the
/// clause's modifiers for the ids of tones they add.
///
pub fn lower_modifiers(
    modifiers: &[PerformModifier],
    ordinal_base: u64,
) -> Result<PerformProgram, PerformError> {
    lower_modifiers_located(modifiers, ordinal_base, false).map_err(|(_, e)| e)
}

/// [`lower_modifiers`], also returning the modifier an error belongs to.
fn lower_modifiers_located(
    modifiers: &[PerformModifier],
    ordinal_base: u64,
    suppress_pitch_bend_vibrato: bool,
) -> Result<PerformProgram, (Option<usize>, PerformError)> {
    use crate::builtin;
    let mut ops: Vec<PerformOp> = Vec::new();
    // Index of the modifier each op comes from: ops pushed while lowering modifier `i`.
    let mut origins: Vec<usize> = Vec::new();
    let mut consts: Vec<f64> = Vec::new();
    for (index, m) in modifiers.iter().enumerate() {
        m.check()
            .map_err(|e| (Some(index), PerformError::Modifier(e)))?;
        let ordinal = ordinal_base + index as u64;
        let lowered_from = ops.len();
        match m {
            PerformModifier::Strum { direction, step_s } => {
                ops.extend(builtin::strum(*direction, *step_s));
            }
            PerformModifier::Gate { ratio } => ops.push(builtin::gate(*ratio)),
            PerformModifier::SmoothVelocity { weight } => {
                // Neighbours in time, whatever order earlier modifiers left the tones in.
                ops.push(builtin::sort_by_onset());
                ops.push(builtin::smooth_velocity(*weight));
            }
            PerformModifier::Humanize {
                timing_s,
                velocity,
                seed,
            } => {
                if *timing_s > 0.0 {
                    ops.push(builtin::humanize_timing(*timing_s, *seed));
                }
                if *velocity > 0.0 {
                    ops.push(builtin::humanize_velocity(*velocity, seed.wrapping_add(17)));
                }
            }
            PerformModifier::Swing {
                ratio,
                grid_beats,
                anchor,
                phase_beats,
            } => {
                let phase_ticks = (*phase_beats * muz_types::CANONICAL_PPQ as f64).round() as i64;
                ops.push(builtin::swing_anchored(
                    *ratio,
                    builtin::grid_ticks(*grid_beats),
                    *anchor,
                    phase_ticks,
                ));
            }
            PerformModifier::Displace { offset_s } => ops.push(builtin::displace(*offset_s)),
            PerformModifier::Rubato {
                amount_s,
                period_beats,
            } => ops.push(builtin::rubato(*amount_s, *period_beats)),
            PerformModifier::AccentBarStart { boost } => {
                ops.push(builtin::accent_bar_start(*boost))
            }
            PerformModifier::Groove {
                timing_offsets_s,
                velocity_scales,
                grid_beats,
            } => {
                let grid = builtin::grid_ticks(*grid_beats);
                if !timing_offsets_s.is_empty() {
                    ops.push(builtin::groove_timing(timing_offsets_s, grid, &mut consts));
                }
                if !velocity_scales.is_empty() {
                    let scales: Vec<f64> = velocity_scales.iter().map(|&v| v.into()).collect();
                    ops.push(builtin::groove_velocity(&scales, grid, &mut consts));
                }
            }
            PerformModifier::Dynamics {
                start_scale,
                end_scale,
            } => {
                // The hairpin runs from the earliest to the latest onset, whatever order
                // earlier modifiers left the tones in.
                ops.extend(builtin::dynamics(*start_scale, *end_scale))
            }
            PerformModifier::Flam {
                grace_offset_s,
                velocity_scale,
            } => ops.extend(builtin::flam(*grace_offset_s, *velocity_scale, ordinal)),
            PerformModifier::Roll {
                subdivisions,
                start_vel_scale,
                end_vel_scale,
            } => ops.extend(builtin::roll(
                *subdivisions,
                *start_vel_scale,
                *end_vel_scale,
                ordinal,
            )),
            PerformModifier::Releases {
                release_pitch_offset,
                velocity_scale,
                duration_s,
            } => {
                ops.extend(builtin::releases(
                    *release_pitch_offset,
                    *velocity_scale,
                    *duration_s,
                    ordinal,
                ));
                ops.push(builtin::sort_by_onset());
            }
            PerformModifier::Slur { glide_s } => {
                ops.push(builtin::sort_by_onset());
                // At most an eighth of a beat between one note's end and the next.
                ops.push(builtin::tie_to_previous(
                    *glide_s,
                    muz_types::CANONICAL_PPQ / 8,
                ));
            }
            PerformModifier::Pedal {
                cc,
                re_pedal_gap_s,
                half_pedal,
            } => {
                ops.push(builtin::sort_by_onset());
                ops.push(builtin::pedal(*cc, *re_pedal_gap_s, *half_pedal));
            }
            PerformModifier::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } => {
                if !suppress_pitch_bend_vibrato {
                    ops.push(builtin::vibrato(*rate_hz, *depth_cents, *delay_s));
                }
            }
            PerformModifier::Function(f) => {
                ops.push(builtin::user_fn(f).map_err(|e| (Some(index), PerformError::Modifier(e)))?)
            }
            PerformModifier::Filtered { modifier, .. } => {
                let inner = lower_modifiers_located(
                    std::slice::from_ref(modifier.as_ref()),
                    ordinal,
                    suppress_pitch_bend_vibrato,
                )
                .map_err(|(_, e)| (Some(index), e))?;
                // Rebase const pool indices if inner added constants.
                let base = consts.len() as u32;
                consts.extend(inner.consts);
                for mut op in inner.ops {
                    if base > 0
                        && let PerformOp::Kernel(ref mut k) = op
                    {
                        for block in [&mut k.init, &mut k.row, &mut k.finish] {
                            for insn in block.iter_mut() {
                                if let Insn::ConstAt { pool, .. } = insn {
                                    pool.start += base;
                                }
                            }
                        }
                    }
                    ops.push(op);
                }
            }
        }
        origins.resize(origins.len() + (ops.len() - lowered_from), index);
    }
    let mut program = PerformProgram::new(ops, consts);
    program.origins = origins;
    program.verify().map_err(|e| (None, e))?;
    Ok(program)
}

/// A sample-rate-independent string-lane ramp planned in seconds; lowered to
/// [`GestureKind::StringLaneRamp`] with frame-accurate duration at render time.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct TimedStringLaneRamp {
    pub at: Seconds,
    pub target: muz_types::StringLaneTarget,
    pub param: muz_types::ParamIdx,
    pub value: f32,
    pub duration: Seconds,
}

/// Complete lowered performance stream for a single part, including voice allocations,
/// per-tone MPE expression/articulation metadata, and timed CC/PitchBend/Keyswitch gestures.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformedPart {
    /// Derived performance IDs mapped to the original written tone.
    pub derived_from: BTreeMap<DefId, DefId>,
    /// Includes reuse during release tails as well as audible held-note steals.
    pub stolen: Vec<crate::StolenVoice>,
    pub string_plan: Option<crate::StringPlanReport>,
    pub tones: Vec<PerformedTone>,
    pub allocations: Vec<(u16, bool)>,
    pub tone_meta: BTreeMap<DefId, TonePerformanceMeta>,
    pub extra_gestures: Vec<(Seconds, GestureKind)>,
    pub extra_string_ramps: Vec<TimedStringLaneRamp>,
    pub string_target: Option<StringPlanTarget>,
    /// Changes the performance layer made that the score did not ask for.
    pub warnings: Vec<PerformWarning>,
}

/// Ordinal base for part-wide modifiers, apart from every scope's own numbering.
const PART_WIDE_ORDINAL: u64 = 1 << 32;

/// Executes all `.mz` `with ...` performance modifiers and attaches score-level & per-tone
/// CC, PitchBend, Keyswitch, and MPE expression gestures.
///
/// Each [`muz_score::ModifierScope`] is lowered to one [`PerformProgram`] and run once, in
/// written order, over the tones of the declaration it was written on; a nested scope's
/// parent then runs over what it produced together with the parent's own tones.
/// `perf.modifiers` then run over every tone of the part.
pub fn apply_part_performance(
    tones: &mut Vec<PerformedTone>,
    perf: &PartPerformanceData,
    part_id: &str,
    spine: &FormSpine,
) -> Result<PerformanceOutcome, PerformError> {
    apply_part_performance_with(tones, perf, part_id, spine, false)
}

/// Canonicalizes a note-class name for modifier `except` / `only` matching.
fn canonical_note_class(raw: &str) -> &str {
    match raw {
        "mutes" | "muted" => "mute",
        "ghosts" => "ghost",
        "graces" => "grace",
        "releases" => "release",
        other => other,
    }
}

/// Whether `meta` matches a note-class token (via `meta.tags` or `+`-separated
/// `meta.articulation` tokens, case-insensitively with common plural aliases).
fn tone_matches_class(meta: Option<&TonePerformanceMeta>, class: &str) -> bool {
    let Some(meta) = meta else {
        return false;
    };
    let lower = class.to_ascii_lowercase();
    let target = canonical_note_class(lower.as_str());
    if meta.tags.iter().any(|t| {
        let tl = t.to_ascii_lowercase();
        canonical_note_class(tl.as_str()) == target
    }) {
        return true;
    }
    if let Some(art) = &meta.articulation {
        for tok in art.split('+') {
            let base = tok
                .split('(')
                .next()
                .unwrap_or(tok)
                .trim()
                .to_ascii_lowercase();
            if canonical_note_class(base.as_str()) == target {
                return true;
            }
        }
    }
    false
}

/// Whether a tone passes a [`PerformModifier::Filtered`] `except` / `only` predicate.
pub(crate) fn tone_passes_filter(
    meta: Option<&TonePerformanceMeta>,
    except: &[String],
    only: &[String],
) -> bool {
    if except.iter().any(|c| tone_matches_class(meta, c)) {
        return false;
    }
    if !only.is_empty() && !only.iter().any(|c| tone_matches_class(meta, c)) {
        return false;
    }
    true
}

/// Whether `m` (possibly nested inside `Filtered`) is a `Vibrato` modifier.
fn is_vibrato_modifier(m: &PerformModifier) -> bool {
    match m {
        PerformModifier::Vibrato { .. } => true,
        PerformModifier::Filtered { modifier, .. } => is_vibrato_modifier(modifier),
        _ => false,
    }
}

type VibratoHistory = BTreeMap<DefId, Option<(usize, usize)>>;

/// Keep different inherited modifiers and different sections separate even
/// when a single outer clause acts on every note in a part.
fn record_vibrato(
    tones: &[PerformedTone],
    scope: Option<usize>,
    item: usize,
    clock: &PartClock<'_>,
    history: &mut VibratoHistory,
    outcome: &mut PerformanceOutcome,
) {
    let mut overlaps = BTreeMap::new();
    for tone in tones {
        if let Some(previous) = history.insert(tone.tone_id, scope.map(|s| (s, item))) {
            let section = clock
                .spine
                .section_at(tone.tick_span.start)
                .map(|s| s.id.as_str());
            let entry = overlaps
                .entry((previous, section))
                .or_insert((tone.tone_id, 0));
            entry.1 += 1;
        }
    }
    for ((previous, section), (tone_id, count)) in overlaps {
        let warning = PerformWarning::StackedVibrato {
            tone_id,
            count,
            previous,
            section: section.map(str::to_owned),
        };
        outcome.warnings.push(match scope {
            Some(scope) => PerformWarning::InClause {
                scope,
                modifier: Some(item),
                warning: Box::new(warning),
            },
            None => warning,
        });
    }
}

fn record_strum(m: &PerformModifier, tones: &[PerformedTone], outcome: &mut PerformanceOutcome) {
    if matches!(m, PerformModifier::Strum { step_s, .. } if *step_s > 0.) {
        outcome.strummed.extend(tones.iter().map(|t| t.tone_id));
    }
}

/// Executes a slice of modifiers in written order, supporting per-modifier [`PerformModifier::Filtered`]
/// note-class exemptions/inclusions and tracking overlapping `vibrato` targets across clauses.
#[allow(clippy::too_many_arguments)]
fn execute_modifier_slice(
    tones: &mut Vec<PerformedTone>,
    modifiers: &[PerformModifier],
    ordinal_base: u64,
    scope: Option<usize>,
    tone_meta: &BTreeMap<DefId, TonePerformanceMeta>,
    clock: &PartClock<'_>,
    outcome: &mut PerformanceOutcome,
    string_targeted: bool,
    vibrato_tones: &mut VibratoHistory,
) -> Result<(), (Option<usize>, PerformError)> {
    let has_filtered = modifiers
        .iter()
        .any(|m| matches!(m, PerformModifier::Filtered { .. }));
    if !has_filtered {
        for (idx, m) in modifiers.iter().enumerate() {
            if string_targeted {
                record_strum(m, tones, outcome);
            }
            if is_vibrato_modifier(m) && !tones.is_empty() {
                record_vibrato(tones, scope, idx, clock, vibrato_tones, outcome);
            }
        }
        let program = lower_modifiers_located(modifiers, ordinal_base, string_targeted)?;
        if program.ops.is_empty() {
            return Ok(());
        }
        return program.execute_located(tones, clock, outcome, scope);
    }

    for (idx, m) in modifiers.iter().enumerate() {
        let ordinal = ordinal_base + idx as u64;
        execute_single_modifier(
            tones,
            m,
            ordinal,
            idx,
            scope,
            tone_meta,
            clock,
            outcome,
            string_targeted,
            vibrato_tones,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_single_modifier(
    tones: &mut Vec<PerformedTone>,
    m: &PerformModifier,
    ordinal: u64,
    mod_index: usize,
    scope: Option<usize>,
    tone_meta: &BTreeMap<DefId, TonePerformanceMeta>,
    clock: &PartClock<'_>,
    outcome: &mut PerformanceOutcome,
    string_targeted: bool,
    vibrato_tones: &mut VibratoHistory,
) -> Result<(), (Option<usize>, PerformError)> {
    if let PerformModifier::Filtered {
        modifier,
        except,
        only,
    } = m
    {
        // Validate the modifier even when zero tones match so bad arguments always fail.
        modifier
            .check()
            .map_err(|e| (Some(mod_index), PerformError::Modifier(e)))?;
        let (mut matched, exempted): (Vec<_>, Vec<_>) = std::mem::take(tones)
            .into_iter()
            .partition(|t| tone_passes_filter(tone_meta.get(&t.tone_id), except, only));
        execute_single_modifier(
            &mut matched,
            modifier,
            ordinal,
            mod_index,
            scope,
            tone_meta,
            clock,
            outcome,
            string_targeted,
            vibrato_tones,
        )?;
        matched.extend(exempted);
        matched.sort_by(|a, b| a.onset.0.total_cmp(&b.onset.0));
        *tones = matched;
        return Ok(());
    }
    if string_targeted {
        record_strum(m, tones, outcome);
    }
    if matches!(m, PerformModifier::Vibrato { .. }) && !tones.is_empty() {
        record_vibrato(tones, scope, mod_index, clock, vibrato_tones, outcome);
    }
    let mut program = lower_modifiers_located(std::slice::from_ref(m), ordinal, string_targeted)
        .map_err(|(_, e)| (Some(mod_index), e))?;
    program.origins.fill(mod_index);
    if program.ops.is_empty() {
        return Ok(());
    }
    program
        .execute_located(tones, clock, outcome, scope)
        .map_err(|(_, e)| (Some(mod_index), e))
}

pub fn apply_part_performance_with(
    tones: &mut Vec<PerformedTone>,
    perf: &PartPerformanceData,
    part_id: &str,
    spine: &FormSpine,
    string_targeted: bool,
) -> Result<PerformanceOutcome, PerformError> {
    let clock = PartClock::new(spine, part_id);
    let mut outcome = PerformanceOutcome::default();
    let mut vibrato_tones = VibratoHistory::new();

    // Tones no scope has taken yet, and the tones each scope has produced so far (in scope
    // order). A nested scope's output goes on to its parent, with the parent's own tones.
    let mut pending = std::mem::take(tones);
    let mut produced: Vec<(Option<usize>, PerformedTone)> = Vec::new();
    for (index, scope) in perf.scopes.iter().enumerate() {
        let (from_children, rest): (Vec<_>, Vec<_>) = produced
            .into_iter()
            .partition(|(parent, _)| *parent == Some(index));
        produced = rest;
        let (own, rest): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|t| scope.tones.contains(&t.tone_id));
        pending = rest;
        let mut scoped: Vec<PerformedTone> = from_children
            .into_iter()
            .map(|(_, t)| t)
            .chain(own)
            .collect();
        execute_modifier_slice(
            &mut scoped,
            &scope.modifiers,
            0,
            Some(index),
            &perf.tone_meta,
            &clock,
            &mut outcome,
            string_targeted,
            &mut vibrato_tones,
        )
        .map_err(|(modifier, error)| PerformError::InClause {
            scope: index,
            modifier,
            error: Box::new(error),
        })?;
        produced.extend(scoped.into_iter().map(|t| (scope.parent, t)));
    }
    tones.extend(produced.into_iter().map(|(_, t)| t));
    tones.append(&mut pending);
    execute_modifier_slice(
        tones,
        &perf.modifiers,
        PART_WIDE_ORDINAL,
        None,
        &perf.tone_meta,
        &clock,
        &mut outcome,
        string_targeted,
        &mut vibrato_tones,
    )
    .map_err(|(_, e)| e)?;

    let extra_gestures = &mut outcome.extra_gestures;

    // Score-level explicit gestures
    for g in &perf.gestures {
        match *g {
            ScoreGesture::ControlChange { at, cc, value } => {
                extra_gestures.push((
                    spine.ticks_to_seconds(at),
                    GestureKind::ControlChange { cc, value },
                ));
            }
            ScoreGesture::PitchBend { at, semitones } => {
                extra_gestures.push((
                    spine.ticks_to_seconds(at),
                    GestureKind::PitchBend { semitones },
                ));
            }
            ScoreGesture::Keyswitch { at, key } => {
                extra_gestures.push((spine.ticks_to_seconds(at), GestureKind::Keyswitch { key }));
            }
            // The compiler turns a lane into automation of the devices that play the part.
            ScoreGesture::Lane(_) => {}
        }
    }

    // Per-tone articulation/CC/bend/keyswitch gestures
    for t in tones.iter() {
        if let Some(meta) = perf.tone_meta.get(&t.tone_id) {
            if let Some(ks) = meta.keyswitch {
                extra_gestures.push((t.onset, GestureKind::Keyswitch { key: ks }));
            }
            for &(cc, value) in &meta.cc {
                extra_gestures.push((t.onset, GestureKind::ControlChange { cc, value }));
            }
            if !string_targeted && let Some(st) = meta.bend_semitones {
                extra_gestures.push((t.onset, GestureKind::PitchBend { semitones: st }));
                extra_gestures.push((t.release, GestureKind::PitchBend { semitones: 0.0 }));
            }
        }
    }

    Ok(outcome)
}
