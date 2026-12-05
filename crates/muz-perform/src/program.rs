use super::PerformedTone;
use muz_score::{
    ModifierError, PartPerformanceData, PerformModifier, ScoreGesture, TonePerformanceMeta,
};
use muz_types::{
    CANONICAL_PPQ, DefId, FormSpine, GestureKind, Meter, ScoreTick, Seconds, TickSpan, TieFrom,
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub enum PerformOp {
    HumanizeTiming { max_seconds: f64, seed: u64 },
    HumanizeVelocity { max_delta: f32, seed: u64 },
    SwingEighths { ratio: f64 },
    SwingGrid { ratio: f64, grid_ticks: i64 },
    Displace { offset_seconds: f64 },
    Rubato { amount_seconds: f64, period_beats: f64 },
    GateScale { factor: f64 },
    AccentBarStart { boost: f32 },
    NeighborVelocitySmooth { weight: f32 },
    LoadVelocity { register: u8, neighbor_offset: i16 },
    MixVelocity { register: u8, weight: f32 },
}

impl PerformOp {
    fn name(self) -> &'static str {
        match self {
            Self::HumanizeTiming { .. } => "humanize_timing",
            Self::HumanizeVelocity { .. } => "humanize_velocity",
            Self::SwingEighths { .. } => "swing_eighths",
            Self::SwingGrid { .. } => "swing_grid",
            Self::Displace { .. } => "displace",
            Self::Rubato { .. } => "rubato",
            Self::GateScale { .. } => "gate_scale",
            Self::AccentBarStart { .. } => "accent_bar_start",
            Self::NeighborVelocitySmooth { .. } => "neighbor_velocity_smooth",
            Self::LoadVelocity { .. } => "load_velocity",
            Self::MixVelocity { .. } => "mix_velocity",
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
    InvalidOperand {
        op: &'static str,
    },
    InvalidRegister(u8),
    UninitializedRegister(u8),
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
}

impl PerformError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NeighborOutOfRadius { .. }
            | Self::InvalidOperand { .. }
            | Self::InvalidRegister(_)
            | Self::UninitializedRegister(_) => "E0516",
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
            Self::InvalidOperand { op } => write!(f, "performance op `{op}` has an invalid operand"),
            Self::InvalidRegister(r) => write!(f, "performance op uses register {r}, which does not exist"),
            Self::UninitializedRegister(r) => {
                write!(f, "performance op reads register {r} before it is loaded")
            }
            Self::Lower(msg) => f.write_str(msg),
            Self::Modifier(e) => e.fmt(f),
            Self::OnsetBeforeStart {
                modifier,
                onset_s,
                ..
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

pub struct PerformProgram {
    pub radius: u8,
    pub ops: Vec<PerformOp>,
}

fn mix64(mut bits: u64) -> u64 {
    bits = bits.wrapping_add(0x9e3779b97f4a7c15);
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d049bb133111eb);
    bits ^ (bits >> 31)
}

/// Deterministic noise in `[-1, 1)` that depends only on the seed and the tone's own ids.
fn noise(tone: &PerformedTone, seed: u64) -> f64 {
    let bits = mix64(seed ^ tone.voicing_id.0.rotate_left(23) ^ tone.tone_id.0);
    (bits >> 11) as f64 / (1u64 << 52) as f64 - 1.
}

/// Id for a tone that a modifier adds (a grace note, a roll hit, a release sample). It is
/// derived from the tone it belongs to and the modifier's place in its clause, so a note
/// keeps its humanisation when other notes are added or removed around it.
fn derived_id(parent: DefId, ordinal: u64, role: u64, index: u64) -> DefId {
    let bits = mix64(mix64(mix64(parent.0) ^ ordinal) ^ (role << 32 | index));
    DefId(bits | 1 << 63)
}

/// Where a tick sits in its bar and section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarPosition {
    /// Ticks since the start of the bar.
    pub in_bar: i64,
    /// Length of the bar.
    pub bar_ticks: i64,
    /// Whole bars since the meter last changed, or since the section began.
    pub bar_in_run: i64,
    /// Ticks since the start of the section.
    pub in_section: i64,
}

struct Bar {
    start: i64,
    len: i64,
    index_in_run: i64,
}

struct SectionBars {
    span: TickSpan,
    bars: Vec<Bar>,
}

/// Bar lines of one part across the form, following section meters, meter changes inside a
/// section and the part's own local meter. Swing, groove, rubato and bar accents read their
/// phase from here, so a bar of odd length does not shift them in what follows.
pub struct PartClock<'a> {
    spine: &'a FormSpine,
    sections: Vec<SectionBars>,
}

impl<'a> PartClock<'a> {
    pub fn new(spine: &'a FormSpine, part_id: &str) -> Self {
        let sections = spine
            .sections
            .iter()
            .map(|sec| {
                let local = spine
                    .part_overrides
                    .get(&(sec.id.clone(), part_id.to_owned()))
                    .and_then(|scope| scope.local_meter);
                let meter_at = |tick: i64| {
                    local.unwrap_or_else(|| {
                        let upto = sec.meter_changes.partition_point(|(t, _)| t.0 <= tick);
                        upto.checked_sub(1)
                            .map_or(sec.meter, |i| sec.meter_changes[i].1)
                    })
                };
                let mut bars = Vec::new();
                let mut start = sec.span.start.0;
                let mut run: Option<(Meter, i64)> = None;
                while start < sec.span.end.0 {
                    let meter = meter_at(start);
                    let mut len = meter.bar_ticks().0.max(1);
                    // A meter change that lands inside a bar starts a new bar there.
                    if local.is_none()
                        && let Some((change, _)) =
                            sec.meter_changes.iter().find(|(t, _)| t.0 > start)
                        && change.0 < start + len
                    {
                        len = change.0 - start;
                    }
                    let index_in_run = match run {
                        Some((m, n)) if m == meter => n + 1,
                        _ => 0,
                    };
                    run = Some((meter, index_in_run));
                    bars.push(Bar {
                        start,
                        len,
                        index_in_run,
                    });
                    start += len;
                }
                SectionBars {
                    span: sec.span,
                    bars,
                }
            })
            .collect();
        Self { spine, sections }
    }

    /// Position of `tick` within its bar. A tick past the last section continues that
    /// section's final bar grid; a spine with no sections is read as 4/4 from tick zero.
    pub fn locate(&self, tick: ScoreTick) -> BarPosition {
        // The last section starting at or before `tick` (the first one for a tick before it).
        let upto = self.sections.partition_point(|s| s.span.start <= tick);
        let section = self
            .sections
            .get(upto.saturating_sub(1))
            .filter(|s| !s.bars.is_empty());
        let Some(section) = section else {
            let bar_ticks = 4 * CANONICAL_PPQ;
            return BarPosition {
                in_bar: tick.0.rem_euclid(bar_ticks),
                bar_ticks,
                bar_in_run: tick.0.div_euclid(bar_ticks),
                in_section: tick.0,
            };
        };
        let upto = section.bars.partition_point(|b| b.start <= tick.0);
        let bar = &section.bars[upto.saturating_sub(1)];
        let past = (tick.0 - bar.start).div_euclid(bar.len);
        BarPosition {
            in_bar: (tick.0 - bar.start).rem_euclid(bar.len),
            bar_ticks: bar.len,
            bar_in_run: bar.index_in_run + past,
            in_section: tick.0 - section.span.start.0,
        }
    }
}

/// Moves a tone by `shift` seconds. A push that would start it before the piece does is
/// cut short at time zero and reported, or refused when it asks for more than
/// [`MAX_START_CLAMP_S`].
fn shift_tone(
    tone: &mut PerformedTone,
    shift: f64,
    modifier: &'static str,
    warnings: &mut Vec<PerformWarning>,
) -> Result<(), PerformError> {
    let onset = clamp_at_start(tone.onset.0 + shift, modifier, tone.tone_id, warnings)?;
    let applied = onset - tone.onset.0;
    tone.onset.0 = onset;
    tone.release.0 += applied;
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

impl PerformProgram {
    pub fn verify(&self) -> Result<(), PerformError> {
        let mut initialized = [false; 8];
        for &op in &self.ops {
            let offset = match op {
                PerformOp::NeighborVelocitySmooth { .. } => 1,
                PerformOp::LoadVelocity {
                    neighbor_offset, ..
                } => neighbor_offset,
                _ => 0,
            };
            if offset.unsigned_abs() > self.radius.into() {
                return Err(PerformError::NeighborOutOfRadius {
                    neighbor_offset: offset,
                    radius: self.radius,
                });
            }
            match op {
                PerformOp::LoadVelocity { register, .. } => {
                    *initialized
                        .get_mut(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))? = true
                }
                PerformOp::MixVelocity { register, .. } => {
                    if !*initialized
                        .get(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))?
                    {
                        return Err(PerformError::UninitializedRegister(register));
                    }
                }
                _ => {}
            }
            let valid = match op {
                PerformOp::HumanizeTiming { max_seconds: v, .. }
                | PerformOp::GateScale { factor: v } => v.is_finite() && v >= 0.,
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
                    max_delta.is_finite() && max_delta >= 0.
                }
                PerformOp::AccentBarStart { boost } => boost.is_finite(),
                PerformOp::NeighborVelocitySmooth { weight }
                | PerformOp::MixVelocity { weight, .. } => (0.0..=1.0).contains(&weight),
                PerformOp::LoadVelocity { .. } => true,
            };
            if !valid {
                return Err(PerformError::InvalidOperand { op: op.name() });
            }
        }
        Ok(())
    }

    /// Runs the program over `tones`. Positional ops (swing, rubato, bar accents) read each
    /// tone's place in its bar and section from `clock`.
    pub fn execute(
        &self,
        tones: &mut [PerformedTone],
        clock: &PartClock,
        warnings: &mut Vec<PerformWarning>,
    ) -> Result<(), PerformError> {
        self.verify()?;
        let spine = clock.spine;
        let prior: Vec<_> = if self.ops.iter().any(|op| {
            matches!(
                op,
                PerformOp::LoadVelocity { .. } | PerformOp::NeighborVelocitySmooth { .. }
            )
        }) {
            tones.iter().map(|t| t.velocity).collect()
        } else {
            Vec::new()
        };
        for (i, t) in tones.iter_mut().enumerate() {
            let mut registers = [0.0; 8];
            let tick = t.tick_span.start;
            let at = clock.locate(tick);
            // Seconds between this tone's written tick and a tick `delta` later.
            let seconds_from = |delta: i64| {
                spine.ticks_to_seconds(ScoreTick(tick.0 + delta)).0
                    - spine.ticks_to_seconds(tick).0
            };
            for &op in &self.ops {
                match op {
                    PerformOp::HumanizeTiming { max_seconds, seed } => {
                        // Near time zero the jitter narrows to the room there is, which
                        // keeps it centred on the written onset instead of piling up at 0.
                        let reach = max_seconds.min(t.onset.0.max(0.0));
                        let shift = reach * noise(t, seed);
                        t.onset.0 += shift;
                        t.release.0 += shift;
                    }
                    PerformOp::HumanizeVelocity { max_delta, seed } => {
                        t.velocity = (t.velocity + max_delta * noise(t, seed) as f32).clamp(0., 1.)
                    }
                    PerformOp::SwingEighths { ratio } => {
                        if at.in_bar.rem_euclid(CANONICAL_PPQ) == CANONICAL_PPQ / 2 {
                            let swung = (CANONICAL_PPQ as f64 * ratio).round() as i64;
                            let shift = seconds_from(swung - CANONICAL_PPQ / 2);
                            shift_tone(t, shift, "swing", warnings)?;
                        }
                    }
                    PerformOp::SwingGrid { ratio, grid_ticks } => {
                        let pair_ticks = grid_ticks * 2;
                        if at.in_bar.rem_euclid(pair_ticks) == grid_ticks {
                            let swung = (pair_ticks as f64 * ratio).round() as i64;
                            let shift = seconds_from(swung - grid_ticks);
                            shift_tone(t, shift, "swing", warnings)?;
                        }
                    }
                    PerformOp::Displace { offset_seconds } => {
                        shift_tone(t, offset_seconds, "displace", warnings)?;
                    }
                    PerformOp::Rubato {
                        amount_seconds,
                        period_beats,
                    } => {
                        let beats = at.in_section as f64 / CANONICAL_PPQ as f64;
                        let phase = std::f64::consts::TAU * beats / period_beats;
                        shift_tone(t, amount_seconds * phase.sin(), "rubato", warnings)?;
                    }
                    PerformOp::GateScale { factor } => {
                        t.release.0 = t.onset.0 + (t.release.0 - t.onset.0).max(0.) * factor
                    }
                    PerformOp::AccentBarStart { boost } => {
                        if at.in_bar == 0 {
                            t.velocity = (t.velocity + boost).clamp(0., 1.);
                        }
                    }
                    PerformOp::NeighborVelocitySmooth { weight } => {
                        let neighbors = [i.checked_sub(1), Some(i + 1)];
                        let mut sum = 0.;
                        let mut count = 0;
                        for v in neighbors.into_iter().flatten().filter_map(|n| prior.get(n)) {
                            sum += v;
                            count += 1;
                        }
                        if count > 0 {
                            t.velocity += (sum / count as f32 - t.velocity) * weight;
                        }
                    }
                    PerformOp::LoadVelocity {
                        register,
                        neighbor_offset,
                    } => {
                        registers[register as usize] = i
                            .checked_add_signed(neighbor_offset as isize)
                            .and_then(|j| prior.get(j))
                            .copied()
                            .unwrap_or(prior[i]);
                    }
                    PerformOp::MixVelocity { register, weight } => {
                        t.velocity += (registers[register as usize] - t.velocity) * weight
                    }
                }
            }
        }
        Ok(())
    }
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

/// What performing a part's modifiers produced besides the edited tones.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerformanceOutcome {
    pub extra_gestures: Vec<(Seconds, GestureKind)>,
    pub warnings: Vec<PerformWarning>,
}

/// Ordinal base for part-wide modifiers, apart from every scope's own numbering.
const PART_WIDE_ORDINAL: u64 = 1 << 32;

/// Executes all `.mz` `with ...` performance modifiers and attaches score-level & per-tone
/// CC, PitchBend, Keyswitch, and MPE expression gestures.
///
/// Each [`muz_score::ModifierScope`] is applied once, in written order, to the tones of the
/// declaration it was written on; `perf.modifiers` then apply to every tone of the part.
pub fn apply_part_performance(
    tones: &mut Vec<PerformedTone>,
    perf: &PartPerformanceData,
    part_id: &str,
    spine: &FormSpine,
) -> Result<PerformanceOutcome, PerformError> {
    let clock = PartClock::new(spine, part_id);
    let mut outcome = PerformanceOutcome::default();

    let mut pending = std::mem::take(tones);
    for scope in &perf.scopes {
        let (mut scoped, rest): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|t| scope.tones.contains(&t.tone_id));
        pending = rest;
        apply_modifiers(&mut scoped, &scope.modifiers, 0, &clock, &mut outcome)?;
        tones.append(&mut scoped);
    }
    tones.append(&mut pending);
    apply_modifiers(
        tones,
        &perf.modifiers,
        PART_WIDE_ORDINAL,
        &clock,
        &mut outcome,
    )?;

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
                extra_gestures.push((
                    spine.ticks_to_seconds(at),
                    GestureKind::Keyswitch { key },
                ));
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

/// Applies one clause to `tones` in written order. Pointwise timing and velocity
/// modifiers are batched into a [`PerformProgram`], which is run before any modifier that
/// adds tones or reads the clause's tones as a whole.
fn apply_modifiers(
    tones: &mut Vec<PerformedTone>,
    modifiers: &[PerformModifier],
    ordinal_base: u64,
    clock: &PartClock,
    outcome: &mut PerformanceOutcome,
) -> Result<(), PerformError> {
    let spine = clock.spine;
    let mut ops: Vec<PerformOp> = Vec::new();
    let flush = |ops: &mut Vec<PerformOp>,
                 tones: &mut Vec<PerformedTone>,
                 outcome: &mut PerformanceOutcome| {
        if ops.is_empty() {
            return Ok(());
        }
        let program = PerformProgram {
            radius: 0,
            ops: std::mem::take(ops),
        };
        program.execute(tones, clock, &mut outcome.warnings)
    };
    let by_onset = |tones: &mut Vec<PerformedTone>| {
        tones.sort_by(|a, b| a.onset.0.total_cmp(&b.onset.0));
    };

    for (index, m) in modifiers.iter().enumerate() {
        m.check().map_err(PerformError::Modifier)?;
        let ordinal = ordinal_base + index as u64;
        match m {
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
                continue;
            }
            PerformModifier::Swing { ratio, grid_beats } => {
                ops.push(PerformOp::SwingGrid {
                    ratio: *ratio,
                    grid_ticks: grid_ticks(*grid_beats),
                });
                continue;
            }
            PerformModifier::Displace { offset_s } => {
                ops.push(PerformOp::Displace {
                    offset_seconds: *offset_s,
                });
                continue;
            }
            PerformModifier::Rubato {
                amount_s,
                period_beats,
            } => {
                ops.push(PerformOp::Rubato {
                    amount_seconds: *amount_s,
                    period_beats: *period_beats,
                });
                continue;
            }
            PerformModifier::AccentBarStart { boost } => {
                ops.push(PerformOp::AccentBarStart { boost: *boost });
                continue;
            }
            // Strum and gate are applied when the score is lowered.
            PerformModifier::Strum { .. } | PerformModifier::Gate { .. } => continue,
            _ => flush(&mut ops, tones, outcome)?,
        }
        let extra_gestures = &mut outcome.extra_gestures;
        match m {
            PerformModifier::Groove {
                timing_offsets_s,
                velocity_scales,
                grid_beats,
            } => {
                let grid = grid_ticks(*grid_beats);
                for t in tones.iter_mut() {
                    let at = clock.locate(t.tick_span.start);
                    // The template restarts on every bar line; one longer than the bar
                    // runs on across bars for as long as the meter stays the same.
                    let step = at.in_bar.div_euclid(grid);
                    let per_bar = (at.bar_ticks + grid - 1) / grid;
                    let slot = |len: usize| {
                        let len = len as i64;
                        let step = if len <= per_bar {
                            step
                        } else {
                            at.bar_in_run * per_bar + step
                        };
                        step.rem_euclid(len) as usize
                    };
                    if !timing_offsets_s.is_empty() {
                        let off = timing_offsets_s[slot(timing_offsets_s.len())];
                        shift_tone(t, off, "groove", &mut outcome.warnings)?;
                    }
                    if !velocity_scales.is_empty() {
                        let sc = velocity_scales[slot(velocity_scales.len())];
                        t.velocity = (t.velocity * sc).clamp(0.0, 1.0);
                    }
                }
            }
            PerformModifier::Dynamics {
                start_scale,
                end_scale,
            } => {
                // The hairpin runs from the earliest to the latest onset, whatever order
                // earlier modifiers left the tones in.
                let first = tones.iter().map(|t| t.onset.0).reduce(f64::min);
                let last = tones.iter().map(|t| t.onset.0).reduce(f64::max);
                if let (Some(t0), Some(t1)) = (first, last)
                    && tones.len() >= 2
                {
                    let span = (t1 - t0).max(1e-6);
                    for t in tones.iter_mut() {
                        let u = ((t.onset.0 - t0) / span).clamp(0.0, 1.0) as f32;
                        let sc = start_scale + (end_scale - start_scale) * u;
                        t.velocity = (t.velocity * sc).clamp(0.0, 1.0);
                    }
                }
            }
            PerformModifier::Flam {
                grace_offset_s,
                velocity_scale,
            } => {
                let mut expanded = Vec::with_capacity(tones.len() * 2);
                for t in tones.iter() {
                    let mut grace = t.clone();
                    grace.tone_id = derived_id(t.tone_id, ordinal, 1, 0);
                    grace.voicing_id = derived_id(t.tone_id, ordinal, 2, 0);
                    grace.onset = Seconds(clamp_at_start(
                        t.onset.0 - *grace_offset_s,
                        "flam",
                        grace.tone_id,
                        &mut outcome.warnings,
                    )?);
                    grace.release = Seconds(t.onset.0.max(grace.onset.0 + 0.01));
                    grace.velocity = (t.velocity * *velocity_scale).clamp(0.05, 1.0);
                    grace.tie_from = None;
                    expanded.push(grace);
                    expanded.push(t.clone());
                }
                *tones = expanded;
            }
            PerformModifier::Roll {
                subdivisions,
                start_vel_scale,
                end_vel_scale,
            } => {
                let n = *subdivisions;
                let mut expanded = Vec::with_capacity(tones.len() * n as usize);
                for t in tones.iter() {
                    let dur = (t.release.0 - t.onset.0).max(0.01);
                    let step = dur / n as f64;
                    for k in 0..n {
                        let mut hit = t.clone();
                        if k > 0 {
                            hit.tone_id = derived_id(t.tone_id, ordinal, 3, k.into());
                            hit.voicing_id = derived_id(t.tone_id, ordinal, 4, k.into());
                            hit.tie_from = None;
                        }
                        let u = k as f32 / (n - 1) as f32;
                        let sc = start_vel_scale + (end_vel_scale - start_vel_scale) * u;
                        hit.onset = Seconds(t.onset.0 + k as f64 * step);
                        hit.release = Seconds(t.onset.0 + (k + 1) as f64 * step * 0.9);
                        hit.velocity = (t.velocity * sc).clamp(0.05, 1.0);
                        expanded.push(hit);
                    }
                }
                *tones = expanded;
            }
            PerformModifier::Releases {
                release_pitch_offset,
                velocity_scale,
                duration_s,
            } => {
                let mut extra = Vec::with_capacity(tones.len());
                for t in tones.iter() {
                    let mut rel = t.clone();
                    rel.tone_id = derived_id(t.tone_id, ordinal, 5, 0);
                    rel.voicing_id = derived_id(t.tone_id, ordinal, 6, 0);
                    rel.onset = t.release;
                    rel.release = Seconds(t.release.0 + duration_s);
                    rel.pitch_midi = t.pitch_midi + *release_pitch_offset;
                    rel.velocity = (t.velocity * *velocity_scale).clamp(0.05, 1.0);
                    rel.tie_from = None;
                    extra.push(rel);
                }
                tones.extend(extra);
                by_onset(tones);
            }
            PerformModifier::Slur { glide_s } => {
                // Only tie/slur consecutive notes when the gap between previous note end
                // and next note start is <= 0.125 beats (never across rests — avoids stuck notes).
                const MAX_SLUR_GAP_TICKS: i64 = CANONICAL_PPQ / 8;
                by_onset(tones);
                for idx in 1..tones.len() {
                    if tones[idx].voicing_id != tones[idx - 1].voicing_id
                        && tones[idx].tie_from.is_none()
                    {
                        let prev = &tones[idx - 1];
                        let has_tick_spans = prev.tick_span.end.0 > prev.tick_span.start.0
                            || tones[idx].tick_span.start.0 > 0;
                        let within_gap = if has_tick_spans {
                            let gap_ticks = tones[idx].tick_span.start.0 - prev.tick_span.end.0;
                            gap_ticks <= MAX_SLUR_GAP_TICKS
                        } else {
                            let beat_s = (spine
                                .ticks_to_seconds(ScoreTick(CANONICAL_PPQ))
                                .0
                                - spine.ticks_to_seconds(ScoreTick::ZERO).0)
                                .max(0.05);
                            (tones[idx].onset.0 - prev.release.0) <= 0.125 * beat_s + 1e-6
                        };
                        if within_gap {
                            let prev_id = prev.tone_id;
                            tones[idx].tie_from = Some(TieFrom {
                                prev_tone: prev_id,
                                glide: Seconds(*glide_s),
                            });
                        }
                    }
                }
            }
            PerformModifier::Pedal {
                cc,
                re_pedal_gap_s,
                half_pedal,
            } => {
                by_onset(tones);
                let mut seen_onsets: Vec<f64> = Vec::new();
                for t in tones.iter() {
                    if seen_onsets
                        .last()
                        .is_none_or(|&prev| (t.onset.0 - prev).abs() > 0.01)
                    {
                        seen_onsets.push(t.onset.0);
                    }
                }
                for (idx, &on) in seen_onsets.iter().enumerate() {
                    if idx > 0 {
                        let lift_at = (on - *re_pedal_gap_s).max(0.0);
                        extra_gestures.push((
                            Seconds(lift_at),
                            GestureKind::ControlChange {
                                cc: *cc,
                                value: 0.0,
                            },
                        ));
                    }
                    extra_gestures.push((
                        Seconds(on),
                        GestureKind::ControlChange {
                            cc: *cc,
                            value: *half_pedal,
                        },
                    ));
                }
                if let Some(last_rel) = tones.iter().map(|t| t.release.0).reduce(f64::max) {
                    extra_gestures.push((
                        Seconds(last_rel),
                        GestureKind::ControlChange {
                            cc: *cc,
                            value: 0.0,
                        },
                    ));
                }
            }
            PerformModifier::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } => {
                let depth_st = (*depth_cents / 100.0) as f32;
                for t in tones.iter() {
                    let dur = t.release.0 - t.onset.0;
                    if dur <= *delay_s + 0.02 {
                        continue;
                    }
                    let start = t.onset.0 + *delay_s;
                    let step = (1.0 / (rate_hz * 8.0)).clamp(0.005, 0.025);
                    let mut cur = start;
                    while cur < t.release.0 {
                        let elapsed = cur - start;
                        let ramp = (elapsed / 0.12).clamp(0.0, 1.0) as f32;
                        let semitones =
                            depth_st * ramp * (std::f64::consts::TAU * rate_hz * elapsed).sin() as f32;
                        extra_gestures.push((Seconds(cur), GestureKind::PitchBend { semitones }));
                        cur += step;
                    }
                    extra_gestures.push((Seconds(t.release.0), GestureKind::PitchBend { semitones: 0.0 }));
                }
            }
            _ => {}
        }
    }
    flush(&mut ops, tones, outcome)
}

fn grid_ticks(grid_beats: f64) -> i64 {
    (grid_beats * CANONICAL_PPQ as f64).round().max(1.0) as i64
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
        let program = PerformProgram {
            radius: 1,
            ops: copy.repeat(2),
        };
        let spine = FormSpine::default();
        program
            .execute(&mut tones, &PartClock::new(&spine, "p"), &mut Vec::new())
            .unwrap();
        assert_eq!(
            tones.iter().map(|t| t.velocity).collect::<Vec<_>>(),
            [1., 1., 0., 0.]
        );
        assert_eq!(
            PerformProgram {
                radius: 1,
                ops: vec![copy[1]]
            }
            .verify(),
            Err(PerformError::UninitializedRegister(0))
        );
        assert_eq!(
            PerformProgram {
                radius: 1,
                ops: vec![PerformOp::LoadVelocity {
                    register: 8,
                    neighbor_offset: 0
                }]
            }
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
