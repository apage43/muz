//! The performance program: every `with` modifier is lowered to a short list of ops over a
//! columnar [`ToneTable`], in the order the modifiers are written.
//!
//! A program runs in stages. A *row op* runs over every row before the next op starts; it
//! writes only its own row and reads other rows only within the program's neighbour
//! radius, as they stood when the stage began. A *table op* (a sort, a reduction, or a
//! modifier that adds rows) ends the stage: the next stage sees everything it did. The
//! radius is computed from the ops when a program is built and checked by
//! [`PerformProgram::verify`] before it runs; neighbour reads go through a window that
//! cannot reach further.

use crate::{PartClock, PerformedTone, ToneTable};
use muz_score::{
    ModifierError, PartPerformanceData, PerformModifier, ScoreGesture, TonePerformanceMeta,
};
use muz_types::{CANONICAL_PPQ, DefId, FormSpine, GestureKind, ScoreTick, Seconds, TieFrom};
use std::collections::BTreeMap;

/// A slice of a program's constant pool: `len` values from `start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstRange {
    pub start: u32,
    pub len: u32,
}

/// Number of per-row registers a stage has.
pub const REGISTERS: usize = 8;

/// Furthest a program may read from a row's own position.
pub const MAX_RADIUS: u8 = 8;

/// One instruction of a [`PerformProgram`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PerformOp {
    // Row ops that read only their own row.
    /// Moves the onset by up to `max_seconds`, by noise keyed on the seed and the tone's ids.
    HumanizeTiming {
        max_seconds: f64,
        seed: u64,
    },
    /// Moves the velocity by up to `max_delta`, by noise keyed like `HumanizeTiming`.
    HumanizeVelocity {
        max_delta: f32,
        seed: u64,
    },
    /// Delays the off-beat eighth of every beat to `ratio` of the beat.
    SwingEighths {
        ratio: f64,
    },
    /// Delays the second of every pair of `grid_ticks` units to `ratio` of the pair.
    SwingGrid {
        ratio: f64,
        grid_ticks: i64,
    },
    Displace {
        offset_seconds: f64,
    },
    /// Moves onsets by a sine of the position in the section.
    Rubato {
        amount_seconds: f64,
        period_beats: f64,
    },
    /// Scales the sounding length.
    GateScale {
        factor: f64,
    },
    /// Adds `boost` to the velocity of a tone on a bar line.
    AccentBarStart {
        boost: f32,
    },
    /// Moves the onset by the `offsets` template entry for the tone's grid step.
    GrooveTiming {
        offsets: ConstRange,
        grid_ticks: i64,
    },
    /// Scales the velocity by the `scales` template entry for the tone's grid step.
    GrooveVelocity {
        scales: ConstRange,
        grid_ticks: i64,
    },
    /// Scales velocity along a ramp across the onset span measured by the last
    /// [`PerformOp::OnsetSpan`].
    RampVelocity {
        start_scale: f32,
        end_scale: f32,
    },
    /// Emits pitch-bend gestures across each tone after `delay_s`.
    Vibrato {
        rate_hz: f64,
        depth_cents: f64,
        delay_s: f64,
    },

    // Row ops that read neighbouring rows.
    /// Moves the velocity towards the mean of the rows either side, by `weight`.
    NeighborVelocitySmooth {
        weight: f32,
    },
    /// Loads the velocity of the row `neighbor_offset` away (or the row's own, at an
    /// edge) into a register.
    LoadVelocity {
        register: u8,
        neighbor_offset: i16,
    },
    /// Moves the velocity towards a register by `weight`.
    MixVelocity {
        register: u8,
        weight: f32,
    },
    /// Ties the row to the row before it when they belong to different voicings and the gap
    /// between them is at most `max_gap_ticks`. Expects the table in onset order.
    TieToPrevious {
        glide_s: f64,
        max_gap_ticks: i64,
    },

    // Table ops.
    /// Stable sort of the rows by onset.
    SortByOnset,
    /// Measures the earliest and latest onset, for [`PerformOp::RampVelocity`].
    OnsetSpan,
    /// Puts a grace note `grace_offset_s` before every row.
    Flam {
        grace_offset_s: f64,
        velocity_scale: f32,
        ordinal: u64,
    },
    /// Splits every row into `subdivisions` hits.
    Roll {
        subdivisions: u32,
        start_vel_scale: f32,
        end_vel_scale: f32,
        ordinal: u64,
    },
    /// Appends a release tone at every row's note-off.
    Releases {
        pitch_offset: f64,
        velocity_scale: f32,
        duration_s: f64,
        ordinal: u64,
    },
    /// Emits sustain-pedal gestures: down at each new onset, lifted just before it. Expects
    /// the table in onset order.
    Pedal {
        cc: u8,
        re_pedal_gap_s: f64,
        half_pedal: f32,
    },
}

impl PerformOp {
    pub fn name(self) -> &'static str {
        match self {
            Self::HumanizeTiming { .. } => "humanize_timing",
            Self::HumanizeVelocity { .. } => "humanize_velocity",
            Self::SwingEighths { .. } => "swing_eighths",
            Self::SwingGrid { .. } => "swing_grid",
            Self::Displace { .. } => "displace",
            Self::Rubato { .. } => "rubato",
            Self::GateScale { .. } => "gate_scale",
            Self::AccentBarStart { .. } => "accent_bar_start",
            Self::GrooveTiming { .. } => "groove_timing",
            Self::GrooveVelocity { .. } => "groove_velocity",
            Self::RampVelocity { .. } => "ramp_velocity",
            Self::Vibrato { .. } => "vibrato",
            Self::NeighborVelocitySmooth { .. } => "neighbor_velocity_smooth",
            Self::LoadVelocity { .. } => "load_velocity",
            Self::MixVelocity { .. } => "mix_velocity",
            Self::TieToPrevious { .. } => "tie_to_previous",
            Self::SortByOnset => "sort_by_onset",
            Self::OnsetSpan => "onset_span",
            Self::Flam { .. } => "flam",
            Self::Roll { .. } => "roll",
            Self::Releases { .. } => "releases",
            Self::Pedal { .. } => "pedal",
        }
    }

    /// Whether the op works on the table as a whole, ending the current stage.
    pub fn is_table_op(self) -> bool {
        matches!(
            self,
            Self::SortByOnset
                | Self::OnsetSpan
                | Self::Flam { .. }
                | Self::Roll { .. }
                | Self::Releases { .. }
                | Self::Pedal { .. }
        )
    }

    /// Furthest row, counted from its own, that a row op reads (always non-negative; 0
    /// for table ops, which see the whole table).
    pub fn reach(self) -> i16 {
        match self {
            Self::NeighborVelocitySmooth { .. } | Self::TieToPrevious { .. } => 1,
            Self::LoadVelocity {
                neighbor_offset, ..
            } => neighbor_offset.checked_abs().unwrap_or(i16::MAX),
            _ => 0,
        }
    }

    /// The signed row offset reported when the op reads beyond a radius.
    fn offset(self) -> i16 {
        match self {
            Self::LoadVelocity {
                neighbor_offset, ..
            } => neighbor_offset,
            _ => self.reach(),
        }
    }

    /// Whether the op reads the tone's place in its bar and section.
    fn reads_position(self) -> bool {
        matches!(
            self,
            Self::SwingEighths { .. }
                | Self::SwingGrid { .. }
                | Self::Rubato { .. }
                | Self::AccentBarStart { .. }
                | Self::GrooveTiming { .. }
                | Self::GrooveVelocity { .. }
        )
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
    /// An op reads a measurement no earlier op in the program has taken.
    UnmeasuredSpan {
        op: &'static str,
    },
    /// The part's score could not be lowered to tones.
    Lower(&'static str),
    /// A modifier carries a value the performance layer cannot honour as written.
    Modifier(ModifierError),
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
}

impl PerformError {
    /// The error itself, without the clause it was raised in.
    pub fn cause(&self) -> &PerformError {
        match self {
            Self::InClause { error, .. } => error.cause(),
            other => other,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::InClause { error, .. } => error.code(),
            Self::NeighborOutOfRadius { .. }
            | Self::RadiusTooLarge { .. }
            | Self::InvalidOperand { .. }
            | Self::InvalidRegister(_)
            | Self::UninitializedRegister(_)
            | Self::UnmeasuredSpan { .. } => "E0516",
            Self::Lower(_) => "E0517",
            Self::Modifier(e) => e.code(),
            Self::OnsetBeforeStart { .. } => "E0518",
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
                "performance op reads neighbour {neighbor_offset}, outside radius {radius}"
            ),
            Self::RadiusTooLarge { radius } => write!(
                f,
                "performance program radius {radius} is above the limit of {MAX_RADIUS}"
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
            Self::UnmeasuredSpan { op } => {
                write!(
                    f,
                    "performance op `{op}` runs before the onset span is measured"
                )
            }
            Self::Lower(msg) => f.write_str(msg),
            Self::Modifier(e) => e.fmt(f),
            Self::InClause { error, .. } => error.fmt(f),
            Self::OnsetBeforeStart {
                modifier, onset_s, ..
            } => write!(
                f,
                "`{modifier}` moves a note to {onset_s:.3} s, before the start of the piece"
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
}

impl PerformWarning {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ClampedAtStart { .. } => "W0358",
            Self::VoiceStolen { .. } => "W0359",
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
        }
    }
}

/// Largest amount by which a timing push may be cut short at the start of the piece.
/// A micro-timing push on the first downbeat saturates at time zero (and is reported as a
/// [`PerformWarning`]); asking for more than this is a [`PerformError`].
pub const MAX_START_CLAMP_S: f64 = 0.05;

/// A verified list of [`PerformOp`]s with the constants they refer to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformProgram {
    /// How far from its own row any op may read. [`PerformProgram::new`] sets it to the
    /// furthest any op reads; [`PerformProgram::verify`] rejects an op that reads further.
    pub radius: u8,
    pub ops: Vec<PerformOp>,
    /// Constant pool for ops that take a list (groove templates).
    pub consts: Vec<f64>,
    /// Index of the modifier each op was lowered from, parallel to `ops`; empty for a
    /// program built by hand.
    pub origins: Vec<usize>,
}

/// What performing a part's modifiers produced besides the edited tones.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformanceOutcome {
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

/// Moves row `i` by `shift` seconds. A push that would start it before the piece does is
/// cut short at time zero and reported, or refused when it asks for more than
/// [`MAX_START_CLAMP_S`].
fn shift_row(
    table: &mut ToneTable,
    i: usize,
    shift: f64,
    modifier: &'static str,
    warnings: &mut Vec<PerformWarning>,
) -> Result<(), PerformError> {
    let onset = clamp_at_start(table.onset[i] + shift, modifier, table.tone_id[i], warnings)?;
    let applied = onset - table.onset[i];
    table.onset[i] = onset;
    table.release[i] += applied;
    Ok(())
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

/// Rows a neighbour op may read: the table as it stood when the stage began, no further
/// than `radius` rows from the row being written.
struct Window<'a> {
    rows: &'a ToneTable,
    radius: u8,
}

impl Window<'_> {
    /// Row `offset` away from `row`, or `None` past either end of the table.
    fn at(&self, row: usize, offset: i16) -> Result<Option<usize>, PerformError> {
        if offset.unsigned_abs() > u16::from(self.radius) {
            return Err(PerformError::NeighborOutOfRadius {
                neighbor_offset: offset,
                radius: self.radius,
            });
        }
        Ok(row
            .checked_add_signed(offset.into())
            .filter(|&j| j < self.rows.len()))
    }
}

/// State a program carries from op to op.
#[derive(Default)]
struct Run {
    /// Earliest and latest onset at the last [`PerformOp::OnsetSpan`]; `None` inside when
    /// the table had fewer than two rows.
    span: Option<Option<(f64, f64)>>,
    /// Per-row registers of the current stage.
    registers: Vec<[f32; REGISTERS]>,
}

impl PerformProgram {
    /// A program over `ops`, with its radius set to the furthest any of them reads.
    pub fn new(ops: Vec<PerformOp>, consts: Vec<f64>) -> Self {
        let reach = ops.iter().map(|op| op.reach()).max().unwrap_or(0);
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

    /// Checks the program before it runs: the radius is within [`MAX_RADIUS`] and no op
    /// reads beyond it, every register is loaded in its stage before it is read, every
    /// measurement is taken before it is used, and every operand is in range.
    pub fn verify(&self) -> Result<(), PerformError> {
        if self.radius > MAX_RADIUS {
            return Err(PerformError::RadiusTooLarge {
                radius: self.radius,
            });
        }
        let mut loaded = [false; REGISTERS];
        let mut measured = false;
        for &op in &self.ops {
            if op.reach() > i16::from(self.radius) {
                return Err(PerformError::NeighborOutOfRadius {
                    neighbor_offset: op.offset(),
                    radius: self.radius,
                });
            }
            match op {
                PerformOp::LoadVelocity { register, .. } => {
                    *loaded
                        .get_mut(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))? = true
                }
                PerformOp::MixVelocity { register, .. } => {
                    if !*loaded
                        .get(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))?
                    {
                        return Err(PerformError::UninitializedRegister(register));
                    }
                }
                PerformOp::OnsetSpan => measured = true,
                PerformOp::RampVelocity { .. } if !measured => {
                    return Err(PerformError::UnmeasuredSpan { op: op.name() });
                }
                _ => {}
            }
            // Registers belong to rows, and a table op moves or adds rows.
            if op.is_table_op() {
                loaded = [false; REGISTERS];
            }
            let finite_at_least = |v: f64, min: f64| v.is_finite() && v >= min;
            let template = |range: ConstRange, grid_ticks: i64, min: f64| {
                grid_ticks > 0
                    && range.len > 0
                    && self
                        .pool(range)
                        .is_some_and(|vals| vals.iter().all(|&v| finite_at_least(v, min)))
            };
            let valid = match op {
                PerformOp::HumanizeTiming { max_seconds: v, .. }
                | PerformOp::GateScale { factor: v } => finite_at_least(v, 0.0),
                PerformOp::SwingEighths { ratio } => (0.0..=1.0).contains(&ratio),
                PerformOp::SwingGrid { ratio, grid_ticks } => {
                    (0.0..=1.0).contains(&ratio) && grid_ticks > 0
                }
                PerformOp::Displace { offset_seconds } => offset_seconds.is_finite(),
                PerformOp::Rubato {
                    amount_seconds,
                    period_beats,
                } => amount_seconds.is_finite() && period_beats.is_finite() && period_beats > 0.0,
                PerformOp::HumanizeVelocity { max_delta, .. } => {
                    finite_at_least(max_delta.into(), 0.0)
                }
                PerformOp::AccentBarStart { boost } => boost.is_finite(),
                PerformOp::GrooveTiming {
                    offsets,
                    grid_ticks,
                } => template(offsets, grid_ticks, f64::NEG_INFINITY),
                PerformOp::GrooveVelocity { scales, grid_ticks } => {
                    template(scales, grid_ticks, 0.0)
                }
                PerformOp::RampVelocity {
                    start_scale,
                    end_scale,
                } => {
                    finite_at_least(start_scale.into(), 0.0)
                        && finite_at_least(end_scale.into(), 0.0)
                }
                PerformOp::Vibrato {
                    rate_hz,
                    depth_cents,
                    delay_s,
                } => {
                    finite_at_least(rate_hz, 0.01)
                        && finite_at_least(depth_cents, 0.0)
                        && finite_at_least(delay_s, 0.0)
                }
                PerformOp::NeighborVelocitySmooth { weight }
                | PerformOp::MixVelocity { weight, .. } => (0.0..=1.0).contains(&weight),
                PerformOp::LoadVelocity { .. } | PerformOp::SortByOnset | PerformOp::OnsetSpan => {
                    true
                }
                PerformOp::TieToPrevious {
                    glide_s,
                    max_gap_ticks,
                } => finite_at_least(glide_s, 0.0) && max_gap_ticks >= 0,
                PerformOp::Flam {
                    grace_offset_s,
                    velocity_scale,
                    ..
                } => {
                    finite_at_least(grace_offset_s, 0.0)
                        && finite_at_least(velocity_scale.into(), 0.0)
                }
                PerformOp::Roll {
                    subdivisions,
                    start_vel_scale,
                    end_vel_scale,
                    ..
                } => {
                    (2..=256).contains(&subdivisions)
                        && finite_at_least(start_vel_scale.into(), 0.0)
                        && finite_at_least(end_vel_scale.into(), 0.0)
                }
                PerformOp::Releases {
                    pitch_offset,
                    velocity_scale,
                    duration_s,
                    ..
                } => {
                    pitch_offset.is_finite()
                        && finite_at_least(velocity_scale.into(), 0.0)
                        && finite_at_least(duration_s, 0.0)
                }
                PerformOp::Pedal {
                    cc,
                    re_pedal_gap_s,
                    half_pedal,
                } => {
                    cc <= 127
                        && finite_at_least(re_pedal_gap_s, 0.0)
                        && (0.0..=1.0).contains(&half_pedal)
                }
            };
            if !valid {
                return Err(PerformError::InvalidOperand { op: op.name() });
            }
        }
        Ok(())
    }

    /// Runs the program over `tones`, which may gain rows and change order. Positional ops
    /// (swing, groove, rubato, bar accents) read each tone's place in its bar and section
    /// from `clock`.
    pub fn execute(
        &self,
        tones: &mut Vec<PerformedTone>,
        clock: &PartClock,
        outcome: &mut PerformanceOutcome,
    ) -> Result<(), PerformError> {
        self.execute_located(tones, clock, outcome)
            .map_err(|(_, e)| e)
    }

    /// [`Self::execute`], also returning the modifier (from `origins`) whose op failed.
    fn execute_located(
        &self,
        tones: &mut Vec<PerformedTone>,
        clock: &PartClock,
        outcome: &mut PerformanceOutcome,
    ) -> Result<(), (Option<usize>, PerformError)> {
        let mut table = ToneTable::from_tones(tones);
        self.run_located(&mut table, clock, outcome)?;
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
        self.run_located(table, clock, outcome).map_err(|(_, e)| e)
    }

    fn run_located(
        &self,
        table: &mut ToneTable,
        clock: &PartClock,
        outcome: &mut PerformanceOutcome,
    ) -> Result<(), (Option<usize>, PerformError)> {
        self.verify().map_err(|e| (None, e))?;
        let origin = |op: usize| self.origins.get(op).copied();
        let mut run = Run::default();
        let mut next = 0;
        while next < self.ops.len() {
            if self.ops[next].is_table_op() {
                self.table_op(self.ops[next], table, &mut run, outcome)
                    .map_err(|e| (origin(next), e))?;
                next += 1;
                continue;
            }
            let end = self.ops[next..]
                .iter()
                .position(|op| op.is_table_op())
                .map_or(self.ops.len(), |p| next + p);
            let mut at = next;
            self.stage(
                &self.ops[next..end],
                table,
                clock,
                &mut run,
                outcome,
                &mut at,
            )
            .map_err(|e| (origin(at), e))?;
            next = end;
        }
        Ok(())
    }

    /// Runs a stage of row ops, one op at a time over every row. `at` starts as the index
    /// of the stage's first op in the program and follows the op being run.
    #[allow(clippy::needless_range_loop)] // columns are indexed by row on purpose
    fn stage(
        &self,
        ops: &[PerformOp],
        table: &mut ToneTable,
        clock: &PartClock,
        run: &mut Run,
        outcome: &mut PerformanceOutcome,
        at: &mut usize,
    ) -> Result<(), PerformError> {
        let spine = clock.spine;
        let rows = table.len();
        let snapshot = ops.iter().any(|op| op.reach() > 0).then(|| table.clone());
        let window = snapshot.as_ref().map(|rows| Window {
            rows,
            radius: self.radius,
        });
        let positions: Vec<_> = if ops.iter().any(|op| op.reads_position()) {
            table.tick_start.iter().map(|&t| clock.locate(t)).collect()
        } else {
            Vec::new()
        };
        if ops
            .iter()
            .any(|op| matches!(op, PerformOp::LoadVelocity { .. }))
        {
            run.registers = vec![[0.0; REGISTERS]; rows];
        }
        // Seconds between row `i`'s written tick and a tick `delta` later.
        let seconds_from = |table: &ToneTable, i: usize, delta: i64| {
            let tick = table.tick_start[i];
            spine.ticks_to_seconds(ScoreTick(tick.0 + delta)).0 - spine.ticks_to_seconds(tick).0
        };
        let warnings = &mut outcome.warnings;
        let first = *at;
        for (index, &op) in ops.iter().enumerate() {
            *at = first + index;
            match op {
                PerformOp::HumanizeTiming { max_seconds, seed } => {
                    for i in 0..rows {
                        // Near time zero the jitter narrows to the room there is, which
                        // keeps it centred on the written onset instead of piling up at 0.
                        let reach = max_seconds.min(table.onset[i].max(0.0));
                        let shift = reach * noise(table.voicing_id[i], table.tone_id[i], seed);
                        table.onset[i] += shift;
                        table.release[i] += shift;
                    }
                }
                PerformOp::HumanizeVelocity { max_delta, seed } => {
                    for i in 0..rows {
                        let n = noise(table.voicing_id[i], table.tone_id[i], seed);
                        table.velocity[i] = (table.velocity[i] + max_delta * n as f32).clamp(0., 1.)
                    }
                }
                PerformOp::SwingEighths { ratio } => {
                    for i in 0..rows {
                        if positions[i].in_bar.rem_euclid(CANONICAL_PPQ) == CANONICAL_PPQ / 2 {
                            let swung = (CANONICAL_PPQ as f64 * ratio).round() as i64;
                            let shift = seconds_from(table, i, swung - CANONICAL_PPQ / 2);
                            shift_row(table, i, shift, "swing", warnings)?;
                        }
                    }
                }
                PerformOp::SwingGrid { ratio, grid_ticks } => {
                    let pair_ticks = grid_ticks * 2;
                    for i in 0..rows {
                        if positions[i].in_bar.rem_euclid(pair_ticks) == grid_ticks {
                            let swung = (pair_ticks as f64 * ratio).round() as i64;
                            let shift = seconds_from(table, i, swung - grid_ticks);
                            shift_row(table, i, shift, "swing", warnings)?;
                        }
                    }
                }
                PerformOp::Displace { offset_seconds } => {
                    for i in 0..rows {
                        shift_row(table, i, offset_seconds, "displace", warnings)?;
                    }
                }
                PerformOp::Rubato {
                    amount_seconds,
                    period_beats,
                } => {
                    for i in 0..rows {
                        let beats = positions[i].in_section as f64 / CANONICAL_PPQ as f64;
                        let phase = std::f64::consts::TAU * beats / period_beats;
                        shift_row(table, i, amount_seconds * phase.sin(), "rubato", warnings)?;
                    }
                }
                PerformOp::GateScale { factor } => {
                    for i in 0..rows {
                        let length = (table.release[i] - table.onset[i]).max(0.);
                        table.release[i] = table.onset[i] + length * factor;
                    }
                }
                PerformOp::AccentBarStart { boost } => {
                    for i in 0..rows {
                        if positions[i].in_bar == 0 {
                            table.velocity[i] = (table.velocity[i] + boost).clamp(0., 1.);
                        }
                    }
                }
                PerformOp::GrooveTiming {
                    offsets,
                    grid_ticks,
                } => {
                    let offsets = self.pool(offsets).unwrap_or_default();
                    for i in 0..rows {
                        let off = offsets[groove_slot(&positions[i], grid_ticks, offsets.len())];
                        shift_row(table, i, off, "groove", warnings)?;
                    }
                }
                PerformOp::GrooveVelocity { scales, grid_ticks } => {
                    let scales = self.pool(scales).unwrap_or_default();
                    for i in 0..rows {
                        let sc =
                            scales[groove_slot(&positions[i], grid_ticks, scales.len())] as f32;
                        table.velocity[i] = (table.velocity[i] * sc).clamp(0.0, 1.0);
                    }
                }
                PerformOp::RampVelocity {
                    start_scale,
                    end_scale,
                } => {
                    let Some((t0, t1)) = run.span.flatten() else {
                        continue;
                    };
                    let span = (t1 - t0).max(1e-6);
                    for i in 0..rows {
                        let u = ((table.onset[i] - t0) / span).clamp(0.0, 1.0) as f32;
                        let sc = start_scale + (end_scale - start_scale) * u;
                        table.velocity[i] = (table.velocity[i] * sc).clamp(0.0, 1.0);
                    }
                }
                PerformOp::Vibrato {
                    rate_hz,
                    depth_cents,
                    delay_s,
                } => {
                    let depth_st = (depth_cents / 100.0) as f32;
                    let step = (1.0 / (rate_hz * 8.0)).clamp(0.005, 0.025);
                    for i in 0..rows {
                        let (onset, release) = (table.onset[i], table.release[i]);
                        if release - onset <= delay_s + 0.02 {
                            continue;
                        }
                        let start = onset + delay_s;
                        let mut cur = start;
                        while cur < release {
                            let elapsed = cur - start;
                            let ramp = (elapsed / 0.12).clamp(0.0, 1.0) as f32;
                            let semitones = depth_st
                                * ramp
                                * (std::f64::consts::TAU * rate_hz * elapsed).sin() as f32;
                            outcome
                                .extra_gestures
                                .push((Seconds(cur), GestureKind::PitchBend { semitones }));
                            cur += step;
                        }
                        outcome
                            .extra_gestures
                            .push((Seconds(release), GestureKind::PitchBend { semitones: 0.0 }));
                    }
                }
                PerformOp::NeighborVelocitySmooth { weight } => {
                    let window = window.as_ref().expect("snapshot for neighbour op");
                    for i in 0..rows {
                        let mut sum = 0.;
                        let mut count = 0;
                        for offset in [-1, 1] {
                            if let Some(j) = window.at(i, offset)? {
                                sum += window.rows.velocity[j];
                                count += 1;
                            }
                        }
                        if count > 0 {
                            table.velocity[i] += (sum / count as f32 - table.velocity[i]) * weight;
                        }
                    }
                }
                PerformOp::LoadVelocity {
                    register,
                    neighbor_offset,
                } => {
                    let window = window.as_ref().expect("snapshot for neighbour op");
                    for i in 0..rows {
                        let j = window.at(i, neighbor_offset)?.unwrap_or(i);
                        run.registers[i][register as usize] = window.rows.velocity[j];
                    }
                }
                PerformOp::MixVelocity { register, weight } => {
                    for i in 0..rows {
                        let r = run.registers[i][register as usize];
                        table.velocity[i] += (r - table.velocity[i]) * weight;
                    }
                }
                PerformOp::TieToPrevious {
                    glide_s,
                    max_gap_ticks,
                } => {
                    let window = window.as_ref().expect("snapshot for neighbour op");
                    let prev_rows = window.rows;
                    for i in 0..rows {
                        let Some(p) = window.at(i, -1)? else {
                            continue;
                        };
                        if prev_rows.voicing_id[p] == table.voicing_id[i]
                            || table.tie_from[i].is_some()
                        {
                            continue;
                        }
                        // Only consecutive notes are joined, never across a rest (which
                        // would leave a note stuck on).
                        let has_tick_spans = prev_rows.tick_end[p].0 > prev_rows.tick_start[p].0
                            || table.tick_start[i].0 > 0;
                        let within_gap = if has_tick_spans {
                            table.tick_start[i].0 - prev_rows.tick_end[p].0 <= max_gap_ticks
                        } else {
                            let beat_s = (spine.ticks_to_seconds(ScoreTick(CANONICAL_PPQ)).0
                                - spine.ticks_to_seconds(ScoreTick::ZERO).0)
                                .max(0.05);
                            let gap_beats = max_gap_ticks as f64 / CANONICAL_PPQ as f64;
                            table.onset[i] - prev_rows.release[p] <= gap_beats * beat_s + 1e-6
                        };
                        if within_gap {
                            table.tie_from[i] = Some(TieFrom {
                                prev_tone: prev_rows.tone_id[p],
                                glide: Seconds(glide_s),
                            });
                        }
                    }
                }
                PerformOp::SortByOnset
                | PerformOp::OnsetSpan
                | PerformOp::Flam { .. }
                | PerformOp::Roll { .. }
                | PerformOp::Releases { .. }
                | PerformOp::Pedal { .. } => unreachable!("table op inside a stage"),
            }
        }
        Ok(())
    }

    /// Runs one op that works on the table as a whole.
    fn table_op(
        &self,
        op: PerformOp,
        table: &mut ToneTable,
        run: &mut Run,
        outcome: &mut PerformanceOutcome,
    ) -> Result<(), PerformError> {
        let warnings = &mut outcome.warnings;
        match op {
            PerformOp::SortByOnset => {
                let mut order: Vec<usize> = (0..table.len()).collect();
                order.sort_by(|&a, &b| table.onset[a].total_cmp(&table.onset[b]));
                table.permute(&order);
            }
            PerformOp::OnsetSpan => {
                let first = table.onset.iter().copied().reduce(f64::min);
                let last = table.onset.iter().copied().reduce(f64::max);
                run.span = Some(match (first, last) {
                    (Some(t0), Some(t1)) if table.len() >= 2 => Some((t0, t1)),
                    _ => None,
                });
            }
            PerformOp::Flam {
                grace_offset_s,
                velocity_scale,
                ordinal,
            } => {
                let mut out = ToneTable::with_capacity(table.len() * 2);
                for i in 0..table.len() {
                    out.push_row(table, i);
                    let g = out.last();
                    out.tone_id[g] = derived_id(table.tone_id[i], ordinal, 1, 0);
                    out.voicing_id[g] = derived_id(table.tone_id[i], ordinal, 2, 0);
                    let onset = clamp_at_start(
                        table.onset[i] - grace_offset_s,
                        "flam",
                        out.tone_id[g],
                        warnings,
                    )?;
                    out.onset[g] = onset;
                    out.release[g] = table.onset[i].max(onset + 0.01);
                    out.velocity[g] = (table.velocity[i] * velocity_scale).clamp(0.05, 1.0);
                    out.tie_from[g] = None;
                    out.push_row(table, i);
                }
                *table = out;
            }
            PerformOp::Roll {
                subdivisions,
                start_vel_scale,
                end_vel_scale,
                ordinal,
            } => {
                let n = subdivisions;
                let mut out = ToneTable::with_capacity(table.len() * n as usize);
                for i in 0..table.len() {
                    let onset = table.onset[i];
                    let step = (table.release[i] - onset).max(0.01) / n as f64;
                    for k in 0..n {
                        out.push_row(table, i);
                        let h = out.last();
                        if k > 0 {
                            out.tone_id[h] = derived_id(table.tone_id[i], ordinal, 3, k.into());
                            out.voicing_id[h] = derived_id(table.tone_id[i], ordinal, 4, k.into());
                            out.tie_from[h] = None;
                        }
                        let u = k as f32 / (n - 1) as f32;
                        let sc = start_vel_scale + (end_vel_scale - start_vel_scale) * u;
                        out.onset[h] = onset + k as f64 * step;
                        out.release[h] = onset + (k + 1) as f64 * step * 0.9;
                        out.velocity[h] = (table.velocity[i] * sc).clamp(0.05, 1.0);
                    }
                }
                *table = out;
            }
            PerformOp::Releases {
                pitch_offset,
                velocity_scale,
                duration_s,
                ordinal,
            } => {
                let mut extra = ToneTable::with_capacity(table.len());
                for i in 0..table.len() {
                    extra.push_row(table, i);
                    let r = extra.last();
                    extra.tone_id[r] = derived_id(table.tone_id[i], ordinal, 5, 0);
                    extra.voicing_id[r] = derived_id(table.tone_id[i], ordinal, 6, 0);
                    extra.onset[r] = table.release[i];
                    extra.release[r] = table.release[i] + duration_s;
                    extra.pitch[r] = table.pitch[i] + pitch_offset;
                    extra.velocity[r] = (table.velocity[i] * velocity_scale).clamp(0.05, 1.0);
                    extra.tie_from[r] = None;
                }
                for i in 0..extra.len() {
                    table.push_row(&extra, i);
                }
            }
            PerformOp::Pedal {
                cc,
                re_pedal_gap_s,
                half_pedal,
            } => {
                let gestures = &mut outcome.extra_gestures;
                let mut onsets: Vec<f64> = Vec::new();
                for &on in &table.onset {
                    if onsets.last().is_none_or(|&prev| (on - prev).abs() > 0.01) {
                        onsets.push(on);
                    }
                }
                for (idx, &on) in onsets.iter().enumerate() {
                    if idx > 0 {
                        let lift_at = (on - re_pedal_gap_s).max(0.0);
                        gestures.push((
                            Seconds(lift_at),
                            GestureKind::ControlChange { cc, value: 0.0 },
                        ));
                    }
                    gestures.push((
                        Seconds(on),
                        GestureKind::ControlChange {
                            cc,
                            value: half_pedal,
                        },
                    ));
                }
                if let Some(last) = table.release.iter().copied().reduce(f64::max) {
                    gestures.push((Seconds(last), GestureKind::ControlChange { cc, value: 0.0 }));
                }
            }
            _ => unreachable!("row op run as a table op"),
        }
        Ok(())
    }
}

/// Which entry of a groove template of `len` steps a tone at `at` takes. The template
/// restarts on every bar line; one longer than the bar runs on across bars for as long as
/// the meter stays the same.
fn groove_slot(at: &crate::BarPosition, grid: i64, len: usize) -> usize {
    let step = at.in_bar.div_euclid(grid);
    let per_bar = (at.bar_ticks + grid - 1) / grid;
    let len = len as i64;
    let step = if len <= per_bar {
        step
    } else {
        at.bar_in_run * per_bar + step
    };
    step.rem_euclid(len) as usize
}

fn grid_ticks(grid_beats: f64) -> i64 {
    (grid_beats * CANONICAL_PPQ as f64).round().max(1.0) as i64
}

/// Lowers one `with` clause to a program, in written order. `ordinal_base` numbers the
/// clause's modifiers for the ids of tones they add.
///
/// Strum and gate are not lowered: they shape the written voicings and are applied when
/// the score is lowered to tones.
pub fn lower_modifiers(
    modifiers: &[PerformModifier],
    ordinal_base: u64,
) -> Result<PerformProgram, PerformError> {
    lower_modifiers_located(modifiers, ordinal_base).map_err(|(_, e)| e)
}

/// [`lower_modifiers`], also returning the modifier an error belongs to.
fn lower_modifiers_located(
    modifiers: &[PerformModifier],
    ordinal_base: u64,
) -> Result<PerformProgram, (Option<usize>, PerformError)> {
    let mut ops = Vec::new();
    // Index of the modifier each op comes from: ops pushed while lowering modifier `i`.
    let mut origins: Vec<usize> = Vec::new();
    let mut consts: Vec<f64> = Vec::new();
    let mut pool = |values: &mut dyn Iterator<Item = f64>| {
        let start = consts.len() as u32;
        consts.extend(values);
        ConstRange {
            start,
            len: consts.len() as u32 - start,
        }
    };
    for (index, m) in modifiers.iter().enumerate() {
        m.check()
            .map_err(|e| (Some(index), PerformError::Modifier(e)))?;
        let ordinal = ordinal_base + index as u64;
        let lowered_from = ops.len();
        match m {
            PerformModifier::Strum { .. } | PerformModifier::Gate { .. } => {}
            PerformModifier::Humanize {
                timing_s,
                velocity,
                seed,
            } => {
                if *timing_s > 0.0 {
                    ops.push(PerformOp::HumanizeTiming {
                        max_seconds: *timing_s,
                        seed: *seed,
                    });
                }
                if *velocity > 0.0 {
                    ops.push(PerformOp::HumanizeVelocity {
                        max_delta: *velocity,
                        seed: seed.wrapping_add(17),
                    });
                }
            }
            PerformModifier::Swing { ratio, grid_beats } => ops.push(PerformOp::SwingGrid {
                ratio: *ratio,
                grid_ticks: grid_ticks(*grid_beats),
            }),
            PerformModifier::Displace { offset_s } => ops.push(PerformOp::Displace {
                offset_seconds: *offset_s,
            }),
            PerformModifier::Rubato {
                amount_s,
                period_beats,
            } => ops.push(PerformOp::Rubato {
                amount_seconds: *amount_s,
                period_beats: *period_beats,
            }),
            PerformModifier::AccentBarStart { boost } => {
                ops.push(PerformOp::AccentBarStart { boost: *boost })
            }
            PerformModifier::Groove {
                timing_offsets_s,
                velocity_scales,
                grid_beats,
            } => {
                let grid = grid_ticks(*grid_beats);
                if !timing_offsets_s.is_empty() {
                    ops.push(PerformOp::GrooveTiming {
                        offsets: pool(&mut timing_offsets_s.iter().copied()),
                        grid_ticks: grid,
                    });
                }
                if !velocity_scales.is_empty() {
                    ops.push(PerformOp::GrooveVelocity {
                        scales: pool(&mut velocity_scales.iter().map(|&v| f64::from(v))),
                        grid_ticks: grid,
                    });
                }
            }
            PerformModifier::Dynamics {
                start_scale,
                end_scale,
            } => {
                // The hairpin runs from the earliest to the latest onset, whatever order
                // earlier modifiers left the tones in.
                ops.push(PerformOp::OnsetSpan);
                ops.push(PerformOp::RampVelocity {
                    start_scale: *start_scale,
                    end_scale: *end_scale,
                });
            }
            PerformModifier::Flam {
                grace_offset_s,
                velocity_scale,
            } => ops.push(PerformOp::Flam {
                grace_offset_s: *grace_offset_s,
                velocity_scale: *velocity_scale,
                ordinal,
            }),
            PerformModifier::Roll {
                subdivisions,
                start_vel_scale,
                end_vel_scale,
            } => ops.push(PerformOp::Roll {
                subdivisions: *subdivisions,
                start_vel_scale: *start_vel_scale,
                end_vel_scale: *end_vel_scale,
                ordinal,
            }),
            PerformModifier::Releases {
                release_pitch_offset,
                velocity_scale,
                duration_s,
            } => {
                ops.push(PerformOp::Releases {
                    pitch_offset: *release_pitch_offset,
                    velocity_scale: *velocity_scale,
                    duration_s: *duration_s,
                    ordinal,
                });
                ops.push(PerformOp::SortByOnset);
            }
            PerformModifier::Slur { glide_s } => {
                ops.push(PerformOp::SortByOnset);
                ops.push(PerformOp::TieToPrevious {
                    glide_s: *glide_s,
                    // At most an eighth of a beat between one note's end and the next.
                    max_gap_ticks: CANONICAL_PPQ / 8,
                });
            }
            PerformModifier::Pedal {
                cc,
                re_pedal_gap_s,
                half_pedal,
            } => {
                ops.push(PerformOp::SortByOnset);
                ops.push(PerformOp::Pedal {
                    cc: *cc,
                    re_pedal_gap_s: *re_pedal_gap_s,
                    half_pedal: *half_pedal,
                });
            }
            PerformModifier::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } => ops.push(PerformOp::Vibrato {
                rate_hz: *rate_hz,
                depth_cents: *depth_cents,
                delay_s: *delay_s,
            }),
        }
        origins.resize(origins.len() + (ops.len() - lowered_from), index);
    }
    let mut program = PerformProgram::new(ops, consts);
    program.origins = origins;
    program.verify().map_err(|e| (None, e))?;
    Ok(program)
}

/// Complete lowered performance stream for a single part, including voice allocations,
/// per-tone MPE expression/articulation metadata, and timed CC/PitchBend/Keyswitch gestures.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformedPart {
    pub tones: Vec<PerformedTone>,
    pub allocations: Vec<(u16, bool)>,
    pub tone_meta: BTreeMap<DefId, TonePerformanceMeta>,
    pub extra_gestures: Vec<(Seconds, GestureKind)>,
    /// Changes the performance layer made that the score did not ask for.
    pub warnings: Vec<PerformWarning>,
}

/// Ordinal base for part-wide modifiers, apart from every scope's own numbering.
const PART_WIDE_ORDINAL: u64 = 1 << 32;

/// Executes all `.mz` `with ...` performance modifiers and attaches score-level & per-tone
/// CC, PitchBend, Keyswitch, and MPE expression gestures.
///
/// Each [`muz_score::ModifierScope`] is lowered to one [`PerformProgram`] and run once, in
/// written order, over the tones of the declaration it was written on; `perf.modifiers`
/// then run over every tone of the part.
pub fn apply_part_performance(
    tones: &mut Vec<PerformedTone>,
    perf: &PartPerformanceData,
    part_id: &str,
    spine: &FormSpine,
) -> Result<PerformanceOutcome, PerformError> {
    let clock = PartClock::new(spine, part_id);
    let mut outcome = PerformanceOutcome::default();
    let mut perform = |tones: &mut Vec<PerformedTone>,
                       modifiers: &[PerformModifier],
                       ordinal_base: u64|
     -> Result<(), (Option<usize>, PerformError)> {
        let program = lower_modifiers_located(modifiers, ordinal_base)?;
        if program.ops.is_empty() {
            return Ok(());
        }
        program.execute_located(tones, &clock, &mut outcome)
    };

    let mut pending = std::mem::take(tones);
    for (index, scope) in perf.scopes.iter().enumerate() {
        let (mut scoped, rest): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|t| scope.tones.contains(&t.tone_id));
        pending = rest;
        perform(&mut scoped, &scope.modifiers, 0).map_err(|(modifier, error)| {
            PerformError::InClause {
                scope: index,
                modifier,
                error: Box::new(error),
            }
        })?;
        tones.append(&mut scoped);
    }
    tones.append(&mut pending);
    perform(tones, &perf.modifiers, PART_WIDE_ORDINAL).map_err(|(_, e)| e)?;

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
            if let Some(st) = meta.bend_semitones {
                extra_gestures.push((t.onset, GestureKind::PitchBend { semitones: st }));
                extra_gestures.push((t.release, GestureKind::PitchBend { semitones: 0.0 }));
            }
        }
    }

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{DefId, Seconds, TickSpan};

    #[test]
    fn immutable_neighbor_window_and_register_validation() {
        let tone = PerformedTone {
            tone_id: DefId(0),
            voicing_id: DefId(1),
            tick_span: TickSpan::default(),
            onset: Seconds(1.),
            release: Seconds(2.),
            pitch_midi: 60.,
            velocity: 0.,
            tie_from: None,
            phones: vec![],
            lyric: String::new(),
        };
        let mut tones = vec![tone; 4];
        tones[0].velocity = 1.;
        let copy = [
            PerformOp::LoadVelocity {
                register: 0,
                neighbor_offset: -1,
            },
            PerformOp::MixVelocity {
                register: 0,
                weight: 1.,
            },
        ];
        let program = PerformProgram::new(copy.repeat(2), Vec::new());
        assert_eq!(program.radius, 1);
        let spine = FormSpine::default();
        program
            .execute(
                &mut tones,
                &PartClock::new(&spine, "p"),
                &mut PerformanceOutcome::default(),
            )
            .unwrap();
        assert_eq!(
            tones.iter().map(|t| t.velocity).collect::<Vec<_>>(),
            [1., 1., 0., 0.]
        );
        assert_eq!(
            PerformProgram::new(vec![copy[1]], Vec::new()).verify(),
            Err(PerformError::UninitializedRegister(0))
        );
        assert_eq!(
            PerformProgram::new(
                vec![PerformOp::LoadVelocity {
                    register: 8,
                    neighbor_offset: 0
                }],
                Vec::new()
            )
            .verify(),
            Err(PerformError::InvalidRegister(8))
        );
    }

    #[test]
    fn slur_ties_adjacent_notes_but_never_across_rests() {
        let mk_tone = |id: u64, start_beats: f64, end_beats: f64, pitch: f64| PerformedTone {
            tone_id: DefId(id),
            voicing_id: DefId(id),
            tick_span: TickSpan {
                start: ScoreTick((start_beats * CANONICAL_PPQ as f64).round() as i64),
                end: ScoreTick((end_beats * CANONICAL_PPQ as f64).round() as i64),
            },
            onset: Seconds(start_beats * 0.5),
            release: Seconds(end_beats * 0.5),
            pitch_midi: pitch,
            velocity: 0.8,
            tie_from: None,
            phones: vec![],
            lyric: String::new(),
        };
        // Note 0 -> Note 1: gap = 0.08 beats (<= 0.125 beats, typical 92% gate) -> MUST slur
        // Note 1 -> Note 2: gap = 0.5 beats (rest) -> MUST NOT slur
        // Note 2 -> Note 3: gap = 0.125 beats (exact boundary) -> MUST slur
        let mut tones = vec![
            mk_tone(1, 0.0, 0.92, 60.0),
            mk_tone(2, 1.0, 1.92, 62.0),
            mk_tone(3, 2.5, 3.0, 64.0),
            mk_tone(4, 3.125, 4.0, 65.0),
        ];
        let perf = PartPerformanceData {
            modifiers: vec![PerformModifier::Slur { glide_s: 0.03 }],
            ..Default::default()
        };
        apply_part_performance(&mut tones, &perf, "p", &FormSpine::default()).unwrap();
        assert!(tones[0].tie_from.is_none());
        assert_eq!(tones[1].tie_from.map(|t| t.prev_tone), Some(DefId(1)));
        assert!(
            tones[2].tie_from.is_none(),
            "slur must not tie across a rest (> 0.125 beats)"
        );
        assert_eq!(tones[3].tie_from.map(|t| t.prev_tone), Some(DefId(3)));
    }
}
