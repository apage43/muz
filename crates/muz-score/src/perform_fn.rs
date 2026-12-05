//! Pure `.mz` functions used as performance modifiers (`with accent_downbeats`).
//!
//! A function of a note, `fn(n)`, optionally with its row index and the table of the
//! part's notes, `fn(n, i, notes)`, is lowered by the evaluator to a [`PerformFn`]:
//! straight-line code over the note's columns and those of neighbours at fixed offsets
//! (`notes[i - 1]`), which `muz-perform` turns into a kernel of its register machine. A
//! function that cannot be lowered is a [`PerformFnError`] naming the reason.
//!
//! The function returns the note with some of `onset`, `release`, `pitch` and `velocity`
//! changed (`{ ...n, velocity: n.velocity * 0.8 }`). Every neighbour read sees the notes as
//! they stood before the function ran, so the result does not depend on row order.

use muz_types::DiagCode;
use serde::{Deserialize, Serialize};

/// Furthest neighbour a performance function may read, counted from its own row.
pub const MAX_PERFORM_RADIUS: u8 = 8;

/// Registers a lowered function may keep live at once.
pub const PERFORM_REGISTERS: usize = 64;

/// Most nodes a lowered function may have.
pub const MAX_PERFORM_NODES: usize = 4096;

/// A column of a note that a performance function reads or writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NoteField {
    /// Performed onset, seconds. Writable.
    Onset,
    /// Performed note-off, seconds. Writable.
    Release,
    /// MIDI note number. Writable.
    Pitch,
    /// Velocity, `0..=1`. Writable.
    Velocity,
    /// Written start, ticks.
    At,
    /// Written end, ticks.
    End,
    /// Ticks since the bar began.
    InBar,
    /// Length of the bar, ticks.
    BarLen,
    /// Whole bars since the meter last changed or the section began.
    Bar,
    /// Ticks since the section occurrence began.
    InSection,
    /// Index of the section occurrence in the form.
    Occurrence,
    /// Row of the note in the table.
    Index,
    /// 1 when the note is tied from another.
    Tied,
}

impl NoteField {
    pub fn is_writable(self) -> bool {
        matches!(
            self,
            Self::Onset | Self::Release | Self::Pitch | Self::Velocity
        )
    }

    /// The name of the field in the note record a function sees.
    pub fn name(self) -> &'static str {
        match self {
            Self::Onset => "onset",
            Self::Release => "release",
            Self::Pitch => "pitch",
            Self::Velocity => "velocity",
            Self::At => "at",
            Self::End => "end",
            Self::InBar => "in_bar",
            Self::BarLen => "bar_len",
            Self::Bar => "bar",
            Self::InSection => "in_section",
            Self::Occurrence => "occurrence",
            Self::Index => "index",
            Self::Tied => "tied",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FnUnary {
    Neg,
    Abs,
    /// 1 for 0, else 0.
    Not,
    Floor,
    Ceil,
    /// Halves away from zero.
    Round,
    Trunc,
    Sqrt,
    Exp,
    Exp2,
    Ln,
    Log2,
    Sin,
    Cos,
    Tan,
    Tanh,
    Atan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FnBinary {
    Add,
    Sub,
    Mul,
    Div,
    /// Euclidean remainder, as `%` in `.mz`.
    Rem,
    Pow,
    Atan2,
    Min,
    Max,
    Lt,
    Le,
    Gt,
    Ge,
    /// Equal to within `1e-6`, as `==` in `.mz`.
    Eq,
    Ne,
}

/// One value of a [`PerformFn`]. Operands are indices of earlier nodes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum FnNode {
    Const(f64),
    /// A column of the note `offset` rows away, as the table stood before the function ran.
    Load {
        field: NoteField,
        offset: i8,
    },
    /// 1 when there is a note `offset` rows away.
    Exists {
        offset: i8,
    },
    /// Number of notes in the table.
    Count,
    Unary(FnUnary, u32),
    Binary(FnBinary, u32, u32),
    /// `.1` when `.0` is not 0, else `.2`.
    Select(u32, u32, u32),
}

impl FnNode {
    /// Nodes the node reads.
    pub fn operands(self) -> impl Iterator<Item = u32> {
        let (a, b, c) = match self {
            Self::Unary(_, a) => (Some(a), None, None),
            Self::Binary(_, a, b) => (Some(a), Some(b), None),
            Self::Select(a, b, c) => (Some(a), Some(b), Some(c)),
            _ => (None, None, None),
        };
        [a, b, c].into_iter().flatten()
    }
}

/// Why a performance function stopped on a note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FnFault {
    DivisionByZero,
    ModuloByZero,
    SqrtOfNegative,
    LogOfNonPositive,
    /// `pow` of a negative base with a fractional exponent.
    PowDomain,
    /// `exp`, `exp2` or `pow` overflowed.
    Overflow,
    /// `clamp` with its lower bound above its upper one.
    ClampBounds,
    /// `notes[i + offset]` past either end of the table.
    MissingNote(i8),
    /// The function gave a field a value that is not finite.
    NotFinite(NoteField),
    /// The function gave a velocity outside `0..=1`.
    VelocityRange,
    /// The function gave a note-off before the onset.
    ReleaseBeforeOnset,
}

impl std::fmt::Display for FnFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DivisionByZero => f.write_str("division by zero"),
            Self::ModuloByZero => f.write_str("modulo by zero"),
            Self::SqrtOfNegative => f.write_str("`sqrt` of a negative number"),
            Self::LogOfNonPositive => f.write_str("`log` of a non-positive number"),
            Self::PowDomain => f.write_str("`pow` of a negative base with a fractional exponent"),
            Self::Overflow => f.write_str("result is too large to represent"),
            Self::ClampBounds => f.write_str("`clamp` lower bound is above its upper bound"),
            Self::MissingNote(offset) if *offset < 0 => write!(
                f,
                "`notes[i - {}]` is before the first note",
                offset.unsigned_abs()
            ),
            Self::MissingNote(offset) => write!(f, "`notes[i + {offset}]` is past the last note"),
            Self::NotFinite(field) => write!(f, "`{}` is not finite", field.name()),
            Self::VelocityRange => f.write_str("velocity is outside 0..1"),
            Self::ReleaseBeforeOnset => f.write_str("note-off is before its onset"),
        }
    }
}

/// A pure `.mz` function lowered for the performance layer; see the module documentation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerformFn {
    /// The name it is written with, for messages.
    pub name: String,
    pub nodes: Vec<FnNode>,
    /// Conditions (nodes) that stop the performance with their fault when not 0, in order.
    pub faults: Vec<(u32, FnFault)>,
    /// The writable columns the function changes, and the node holding each new value.
    pub writes: Vec<(NoteField, u32)>,
}

impl PerformFn {
    /// Furthest row, counted from its own, the function reads.
    pub fn reach(&self) -> u8 {
        self.nodes
            .iter()
            .filter_map(|n| match n {
                FnNode::Load { offset, .. } | FnNode::Exists { offset } => {
                    Some(offset.unsigned_abs())
                }
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// Checks what [`Self::registers`] and the performance layer rely on: every operand is
    /// an earlier node, only writable columns are written, each at most once, the radius
    /// is within [`MAX_PERFORM_RADIUS`] and the function is within the size limits.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.nodes.len() > MAX_PERFORM_NODES {
            return Err("too many nodes");
        }
        for (i, node) in self.nodes.iter().enumerate() {
            if node.operands().any(|o| o as usize >= i) {
                return Err("a node reads a later node");
            }
            if let FnNode::Const(v) = node
                && v.is_nan()
            {
                return Err("a constant is not a number");
            }
        }
        let known = |n: u32| (n as usize) < self.nodes.len();
        if !self.faults.iter().all(|(c, _)| known(*c)) {
            return Err("a fault reads a node that does not exist");
        }
        let mut written = Vec::new();
        for (field, node) in &self.writes {
            if !field.is_writable() || written.contains(field) || !known(*node) {
                return Err("a write is not to a distinct writable column");
            }
            written.push(*field);
        }
        if self.reach() > MAX_PERFORM_RADIUS {
            return Err("neighbor offset exceeds the maximum radius");
        }
        if self.registers().is_none() {
            return Err("too many values are live at once");
        }
        Ok(())
    }

    /// A register for every node, below [`PERFORM_REGISTERS`], such that no register is
    /// reused while its value is still needed: nodes run in order, then the faults are
    /// tested in order and the writes made. `None` when more values are live at once than
    /// there are registers.
    pub fn registers(&self) -> Option<Vec<u8>> {
        // The last place each node is read: a later node, or the end (faults and writes).
        let end = self.nodes.len();
        let mut last = vec![0usize; self.nodes.len()];
        for (i, node) in self.nodes.iter().enumerate() {
            last[i] = last[i].max(i);
            for o in node.operands() {
                last[o as usize] = last[o as usize].max(i);
            }
        }
        for &(c, _) in &self.faults {
            last[c as usize] = end;
        }
        for &(_, n) in &self.writes {
            last[n as usize] = end;
        }
        let mut free: Vec<u8> = (0..PERFORM_REGISTERS as u8).rev().collect();
        let mut out = vec![0u8; self.nodes.len()];
        // Registers to release once node `i` has run.
        let mut release: Vec<Vec<u8>> = vec![Vec::new(); self.nodes.len()];
        for i in 0..self.nodes.len() {
            let reg = free.pop()?;
            out[i] = reg;
            // Operands whose last use is this node free their registers after it.
            let mut done: Vec<u32> = self.nodes[i]
                .operands()
                .filter(|&o| last[o as usize] == i)
                .collect();
            done.sort_unstable();
            done.dedup();
            for o in done {
                release[i].push(out[o as usize]);
            }
            if last[i] == i {
                // Never read: its register is free again at once.
                release[i].push(reg);
            }
            free.append(&mut release[i]);
        }
        Some(out)
    }
}

/// Why a function cannot be a performance modifier.
#[derive(Clone, Debug, PartialEq)]
pub enum FnReason {
    /// It does not take `(note)`, `(note, index)` or `(note, index, notes)`.
    Arity { found: usize },
    /// It calls something with an effect: reading an asset, raising a warning or error.
    Impure { call: String },
    /// It calls a function the performance layer cannot run on per-note values.
    PerNoteCall { call: String },
    /// It does something with a per-note value the performance layer cannot do.
    Unsupported { what: &'static str },
    /// It calls itself with per-note values.
    Recursive { call: String },
    /// It needs more code or more live values than a kernel allows.
    TooLarge,
    /// It reads `notes` other than at its own index plus a constant.
    UnboundedNeighbour,
    /// It reads a neighbour further away than [`MAX_PERFORM_RADIUS`].
    TooFar { offset: i64 },
    /// It returns something other than a note record.
    NotARecord { found: &'static str },
    /// It returns a field notes do not have.
    UnknownField {
        field: String,
        candidates: Vec<String>,
    },
    /// It changes a field the performance layer does not let it change.
    ReadOnlyField { field: String },
    /// It gives a field a value of the wrong kind or unit.
    FieldUnit {
        field: &'static str,
        expected: &'static str,
        found: &'static str,
    },
}

/// A function in `with` position that cannot be lowered to the performance layer.
#[derive(Clone, Debug, PartialEq)]
pub struct PerformFnError {
    /// The name the function is written with.
    pub function: String,
    pub reason: FnReason,
}

impl PerformFnError {
    pub fn code(&self) -> DiagCode {
        match self.reason {
            FnReason::Arity { .. }
            | FnReason::Impure { .. }
            | FnReason::PerNoteCall { .. }
            | FnReason::Unsupported { .. }
            | FnReason::Recursive { .. }
            | FnReason::TooLarge => DiagCode::E0552,
            FnReason::UnboundedNeighbour | FnReason::TooFar { .. } => DiagCode::E0553,
            FnReason::NotARecord { .. }
            | FnReason::UnknownField { .. }
            | FnReason::ReadOnlyField { .. }
            | FnReason::FieldUnit { .. } => DiagCode::E0554,
        }
    }

    /// Nearest known names, when the failure is a misspelled field.
    pub fn candidates(&self) -> &[String] {
        match &self.reason {
            FnReason::UnknownField { candidates, .. } => candidates,
            _ => &[],
        }
    }
}

impl std::fmt::Display for PerformFnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = &self.function;
        write!(f, "`{name}` cannot run per note: ")?;
        match &self.reason {
            FnReason::Arity { found } => write!(
                f,
                "it takes {found} parameters; a performance function takes `(note)`, `(note, index)` or `(note, index, notes)`"
            ),
            FnReason::Impure { call } => write!(f, "it calls `{call}`, which is not pure"),
            FnReason::PerNoteCall { call } => {
                write!(
                    f,
                    "it calls `{call}` with a value that changes from note to note"
                )
            }
            FnReason::Unsupported { what } => write!(f, "it uses {what}"),
            FnReason::Recursive { call } => {
                write!(f, "it calls `{call}` recursively with per-note values")
            }
            FnReason::TooLarge => f.write_str("it is too large for one performance kernel"),
            FnReason::UnboundedNeighbour => f.write_str(
                "it indexes `notes` with a non-constant offset from `i`, so its reach is unbounded",
            ),
            FnReason::TooFar { offset } => write!(
                f,
                "it reads `notes[i {offset:+}]`, which is more than {MAX_PERFORM_RADIUS} notes away"
            ),
            FnReason::NotARecord { found } => {
                write!(f, "it returns {found}, not a note record")
            }
            FnReason::UnknownField { field, candidates } => {
                write!(f, "it returns unknown note field `{field}`")?;
                if !candidates.is_empty() {
                    write!(f, "; did you mean `{}`?", candidates.join("`, `"))?;
                }
                Ok(())
            }
            FnReason::ReadOnlyField { field } => write!(
                f,
                "it modifies `{field}`; only `onset`, `release`, `pitch`, and `velocity` can be modified"
            ),
            FnReason::FieldUnit {
                field,
                expected,
                found,
            } => write!(f, "it sets `{field}` to {found}; expected {expected}"),
        }
    }
}

impl std::error::Error for PerformFnError {}
