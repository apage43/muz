//! The built-in performance programs, written in the VM's instruction set. Every modifier
//! the language has lowers to these (see [`crate::lower_modifiers`]), and the written
//! timing of [`crate::lower_part`] (onsets and articulation gates) is [`voicing`].
//!
//! Where a built-in computes in `f32` (velocities, scales, pitch-bend depths) the code
//! rounds each intermediate with [`UnaryOp::Single`], so the result is the same, bit for
//! bit, as the `f32` arithmetic it describes.

use crate::program::{
    BinaryOp, Column, ConstRange, Gesture, IdColumn, Insn, Kernel, Layout, PerformOp, UnaryOp,
};
use muz_score::ModifierError;
use muz_score::perform_fn::{FnBinary, FnNode, FnUnary, NoteField, PerformFn};
use muz_types::{CANONICAL_PPQ, StrumDirection};

/// A register.
#[derive(Clone, Copy)]
struct R(u8);

/// Builds the code of one kernel, section by section, handing out registers in order.
struct Asm {
    label: &'static str,
    next: u8,
    sections: [Vec<Insn>; 3],
    at: usize,
}

const INIT: usize = 0;
const ROW: usize = 1;
const FINISH: usize = 2;

impl Asm {
    fn new(label: &'static str) -> Self {
        Self {
            label,
            next: 0,
            sections: Default::default(),
            at: ROW,
        }
    }

    fn section(&mut self, at: usize) -> &mut Self {
        self.at = at;
        self
    }

    fn push(&mut self, insn: Insn) {
        self.sections[self.at].push(insn);
    }

    fn reg(&mut self) -> R {
        let r = R(self.next);
        self.next += 1;
        r
    }

    fn konst(&mut self, value: f64) -> R {
        let dst = self.reg();
        self.set(dst, value);
        dst
    }

    fn set(&mut self, dst: R, value: f64) {
        self.push(Insn::Const { dst: dst.0, value });
    }

    fn load(&mut self, col: Column) -> R {
        self.load_at(col, 0)
    }

    fn load_at(&mut self, col: Column, offset: i16) -> R {
        let dst = self.reg();
        self.push(Insn::Load {
            dst: dst.0,
            col,
            offset,
        });
        dst
    }

    fn store(&mut self, col: Column, src: R) {
        self.push(Insn::Store { col, src: src.0 });
    }

    fn un(&mut self, op: UnaryOp, src: R) -> R {
        let dst = self.reg();
        self.un_into(dst, op, src);
        dst
    }

    fn un_into(&mut self, dst: R, op: UnaryOp, src: R) {
        self.push(Insn::Unary {
            op,
            dst: dst.0,
            src: src.0,
        });
    }

    /// Rounds to `f32`.
    fn single(&mut self, src: R) -> R {
        self.un(UnaryOp::Single, src)
    }

    fn bin(&mut self, op: BinaryOp, a: R, b: R) -> R {
        let dst = self.reg();
        self.bin_into(dst, op, a, b);
        dst
    }

    fn bin_into(&mut self, dst: R, op: BinaryOp, a: R, b: R) {
        self.push(Insn::Binary {
            op,
            dst: dst.0,
            a: a.0,
            b: b.0,
        });
    }

    /// `a op b` rounded to `f32`.
    fn bin32(&mut self, op: BinaryOp, a: R, b: R) -> R {
        let v = self.bin(op, a, b);
        self.single(v)
    }

    fn clamp(&mut self, src: R, lo: f64, hi: f64) -> R {
        let (lo, hi) = (self.konst(lo), self.konst(hi));
        let dst = self.reg();
        self.push(Insn::Clamp {
            dst: dst.0,
            src: src.0,
            lo: lo.0,
            hi: hi.0,
        });
        dst
    }

    fn select_into(&mut self, dst: R, cond: R, then: R, otherwise: R) {
        self.push(Insn::Select {
            dst: dst.0,
            cond: cond.0,
            then: then.0,
            otherwise: otherwise.0,
        });
    }

    fn select(&mut self, cond: R, then: R, otherwise: R) -> R {
        let dst = self.reg();
        self.select_into(dst, cond, then, otherwise);
        dst
    }

    fn seconds(&mut self, tick: R) -> R {
        let dst = self.reg();
        self.push(Insn::Seconds {
            dst: dst.0,
            tick: tick.0,
        });
        dst
    }

    fn const_at(&mut self, pool: ConstRange, index: R) -> R {
        let dst = self.reg();
        self.push(Insn::ConstAt {
            dst: dst.0,
            pool,
            index: index.0,
        });
        dst
    }

    fn emit(&mut self, gesture: Gesture, at: R, value: R) {
        self.push(Insn::Emit {
            gesture,
            at: at.0,
            value: value.0,
        });
    }

    /// Code written by `body` that runs only when `cond` is true.
    fn when(&mut self, cond: R, body: impl FnOnce(&mut Self)) {
        self.block(cond, false, body);
    }

    /// Code written by `body` that runs again while `cond` is true.
    fn repeat_while(&mut self, cond: R, body: impl FnOnce(&mut Self)) {
        self.block(cond, true, body);
    }

    fn block(&mut self, cond: R, repeat: bool, body: impl FnOnce(&mut Self)) {
        let header = self.sections[self.at].len();
        self.push(Insn::If {
            cond: cond.0,
            len: 0,
        });
        body(self);
        let len = (self.sections[self.at].len() - header - 1) as u16;
        self.sections[self.at][header] = if repeat {
            Insn::While { cond: cond.0, len }
        } else {
            Insn::If { cond: cond.0, len }
        };
    }

    /// Moves the row's onset by `shift` seconds and its note-off with it. A push that would
    /// start it before the piece does is cut short at time zero and reported, or refused
    /// when it asks for more than [`crate::MAX_START_CLAMP_S`].
    fn shift_onset(&mut self, shift: R, modifier: &'static str) {
        let onset = self.load(Column::Onset);
        let moved = self.bin(BinaryOp::Add, onset, shift);
        let clamped = self.reg();
        self.push(Insn::ClampAtStart {
            dst: clamped.0,
            src: moved.0,
            modifier,
        });
        let applied = self.bin(BinaryOp::Sub, clamped, onset);
        self.store(Column::Onset, clamped);
        let release = self.load(Column::Release);
        let release = self.bin(BinaryOp::Add, release, applied);
        self.store(Column::Release, release);
    }

    /// Scales the velocity by `scale` (an `f32`) and clamps it to `[lo, hi]`.
    fn scale_velocity(&mut self, scale: R, lo: f64, hi: f64) {
        let velocity = self.load(Column::Velocity);
        let scaled = self.bin32(BinaryOp::Mul, velocity, scale);
        let clamped = self.clamp(scaled, lo, hi);
        self.store(Column::Velocity, clamped);
    }

    /// Gives the row ids derived from its tone id: `voicing_role` for the voicing and
    /// `tone_role` for the tone, both with index `index`.
    fn derive_ids(&mut self, ordinal: u64, tone_role: u64, voicing_role: u64, index: R) {
        // The voicing first: both derive from the tone id the row had.
        for (id, role) in [
            (IdColumn::Voicing, voicing_role),
            (IdColumn::Tone, tone_role),
        ] {
            self.push(Insn::DeriveId {
                id,
                ordinal,
                role,
                index: index.0,
            });
        }
    }

    fn kernel(self) -> PerformOp {
        let [init, row, finish] = self.sections;
        PerformOp::Kernel(Kernel {
            label: self.label,
            init,
            row,
            finish,
        })
    }
}

/// Grid of `grid_beats` beats in ticks, at least one.
pub fn grid_ticks(grid_beats: f64) -> i64 {
    (grid_beats * CANONICAL_PPQ as f64).round().max(1.0) as i64
}

fn pool(consts: &mut Vec<f64>, values: &[f64]) -> ConstRange {
    let start = consts.len() as u32;
    consts.extend_from_slice(values);
    ConstRange {
        start,
        len: values.len() as u32,
    }
}

/// Moves each onset (and note-off) by up to `max_seconds`, by noise keyed on `seed` and the
/// tone's ids. Near time zero the jitter narrows to the room there is, which keeps it
/// centred on the written onset instead of piling up at 0.
pub fn humanize_timing(max_seconds: f64, seed: u64) -> PerformOp {
    let mut a = Asm::new("humanize_timing");
    let onset = a.load(Column::Onset);
    let zero = a.konst(0.0);
    let max = a.konst(max_seconds);
    let room = a.bin(BinaryOp::Max, onset, zero);
    let reach = a.bin(BinaryOp::Min, max, room);
    let n = a.reg();
    a.push(Insn::Noise { dst: n.0, seed });
    let shift = a.bin(BinaryOp::Mul, reach, n);
    let onset = a.bin(BinaryOp::Add, onset, shift);
    a.store(Column::Onset, onset);
    let release = a.load(Column::Release);
    let release = a.bin(BinaryOp::Add, release, shift);
    a.store(Column::Release, release);
    a.kernel()
}

/// Moves each velocity by up to `max_delta`, by noise keyed like [`humanize_timing`].
pub fn humanize_velocity(max_delta: f32, seed: u64) -> PerformOp {
    let mut a = Asm::new("humanize_velocity");
    let n = a.reg();
    a.push(Insn::Noise { dst: n.0, seed });
    let n = a.single(n);
    let delta = a.konst(max_delta.into());
    let delta = a.bin32(BinaryOp::Mul, delta, n);
    let velocity = a.load(Column::Velocity);
    let moved = a.bin32(BinaryOp::Add, velocity, delta);
    let clamped = a.clamp(moved, 0.0, 1.0);
    a.store(Column::Velocity, clamped);
    a.kernel()
}

/// Delays the second of every pair of `grid_ticks` units in the bar to `ratio` of the pair.
pub fn swing(ratio: f64, grid_ticks: i64) -> PerformOp {
    swing_anchored(ratio, grid_ticks, muz_score::SwingAnchor::Bar, 0)
}

/// Delays the second of every pair of `grid_ticks` units measured from `anchor` shifted by
/// `phase_ticks` to `ratio` of the pair.
pub fn swing_anchored(
    ratio: f64,
    grid_ticks: i64,
    anchor: muz_score::SwingAnchor,
    phase_ticks: i64,
) -> PerformOp {
    let pair_ticks = grid_ticks * 2;
    let swung = (pair_ticks as f64 * ratio).round() as i64;
    let mut a = Asm::new("swing");
    let origin = match anchor {
        muz_score::SwingAnchor::Bar => a.load(Column::InBar),
        muz_score::SwingAnchor::Section => a.load(Column::InSection),
        muz_score::SwingAnchor::Beat => a.load(Column::TickStart),
    };
    let shifted = if phase_ticks != 0 {
        let offset = a.konst(phase_ticks as f64);
        a.bin(BinaryOp::Sub, origin, offset)
    } else {
        origin
    };
    let pair = a.konst(pair_ticks as f64);
    let phase = a.bin(BinaryOp::IRem, shifted, pair);
    let grid = a.konst(grid_ticks as f64);
    let off_beat = a.bin(BinaryOp::Eq, phase, grid);
    a.when(off_beat, |a| {
        let tick = a.load(Column::TickStart);
        let delta = a.konst((swung - grid_ticks) as f64);
        let later = a.bin(BinaryOp::Add, tick, delta);
        let to = a.seconds(later);
        let from = a.seconds(tick);
        let shift = a.bin(BinaryOp::Sub, to, from);
        a.shift_onset(shift, "swing");
    });
    a.kernel()
}

/// Moves every tone by `offset_seconds`.
pub fn displace(offset_seconds: f64) -> PerformOp {
    let mut a = Asm::new("displace");
    let shift = a.konst(offset_seconds);
    a.shift_onset(shift, "displace");
    a.kernel()
}

/// Moves onsets by `amount_seconds` times a sine of the position in the section, with a
/// period of `period_beats`.
pub fn rubato(amount_seconds: f64, period_beats: f64) -> PerformOp {
    let mut a = Asm::new("rubato");
    let in_section = a.load(Column::InSection);
    let ppq = a.konst(CANONICAL_PPQ as f64);
    let beats = a.bin(BinaryOp::Div, in_section, ppq);
    let tau = a.konst(std::f64::consts::TAU);
    let turns = a.bin(BinaryOp::Mul, tau, beats);
    let period = a.konst(period_beats);
    let phase = a.bin(BinaryOp::Div, turns, period);
    let sine = a.un(UnaryOp::Sin, phase);
    let amount = a.konst(amount_seconds);
    let shift = a.bin(BinaryOp::Mul, amount, sine);
    a.shift_onset(shift, "rubato");
    a.kernel()
}

/// `gate(ratio)`: scales every row's sounding length by `ratio` over the default gate
/// ([`muz_score::score_lower::DEFAULT_GATE`]) that notes are written with, so that a plain
/// note sounds for `ratio` of its written length and an articulated one keeps its
/// proportion. It scales whatever length the row has where it is written in the clause.
pub fn gate(ratio: f64) -> PerformOp {
    let mut a = Asm::new("gate");
    let onset = a.load(Column::Onset);
    let release = a.load(Column::Release);
    let length = a.bin(BinaryOp::Sub, release, onset);
    let zero = a.konst(0.0);
    let length = a.bin(BinaryOp::Max, length, zero);
    let ratio = a.konst(ratio);
    let length = a.bin(BinaryOp::Mul, length, ratio);
    // The default gate as written: widened from its `f32` it would carry that type's
    // rounding, and `gate(100%)` would miss the written length by nanoseconds.
    let written = (f64::from(muz_score::score_lower::DEFAULT_GATE) * 1e6).round() / 1e6;
    let written = a.konst(written);
    let length = a.bin(BinaryOp::Div, length, written);
    let release = a.bin(BinaryOp::Add, onset, length);
    a.store(Column::Release, release);
    a.kernel()
}

/// `strum(direction, step_s)`: within every voicing, the tones from the lowest pitch up
/// (`down`) or from the highest down (`up`) start `step_s` apart, the first where it
/// stands. Note-offs stay where they are. The rows end in onset order.
pub fn strum(direction: StrumDirection, step_s: f64) -> [PerformOp; 3] {
    let mut a = Asm::new("strum");
    a.section(INIT);
    let rank = a.konst(0.0);
    a.section(ROW);
    let same = a.reg();
    a.push(Insn::SameId {
        dst: same.0,
        id: IdColumn::Voicing,
        offset: -1,
    });
    let one = a.konst(1.0);
    let next = a.bin(BinaryOp::Add, rank, one);
    let zero = a.konst(0.0);
    a.select_into(rank, same, next, zero);
    let step = a.konst(step_s);
    let delay = a.bin(BinaryOp::Mul, rank, step);
    let onset = a.load(Column::Onset);
    let onset = a.bin(BinaryOp::Add, onset, delay);
    a.store(Column::Onset, onset);
    [
        PerformOp::Group {
            id: IdColumn::Voicing,
            key: Column::Pitch,
            descending: direction == StrumDirection::Up,
        },
        a.kernel(),
        sort_by_onset(),
    ]
}

/// Adds `boost` to the velocity of a tone on a bar line.
pub fn accent_bar_start(boost: f32) -> PerformOp {
    let mut a = Asm::new("accent_bar_start");
    let in_bar = a.load(Column::InBar);
    let zero = a.konst(0.0);
    let on_bar = a.bin(BinaryOp::Eq, in_bar, zero);
    a.when(on_bar, |a| {
        let velocity = a.load(Column::Velocity);
        let boost = a.konst(boost.into());
        let boosted = a.bin32(BinaryOp::Add, velocity, boost);
        let clamped = a.clamp(boosted, 0.0, 1.0);
        a.store(Column::Velocity, clamped);
    });
    a.kernel()
}

/// Which entry of a groove template of `len` steps on a `grid`-tick grid the row takes.
/// The template restarts on every bar line; one longer than the bar runs on across bars
/// for as long as the meter stays the same.
fn groove_slot(a: &mut Asm, grid: i64, len: usize) -> R {
    let in_bar = a.load(Column::InBar);
    let grid_r = a.konst(grid as f64);
    let step = a.bin(BinaryOp::IDiv, in_bar, grid_r);
    let bar_ticks = a.load(Column::BarTicks);
    let round_up = a.konst((grid - 1) as f64);
    let bar_ticks = a.bin(BinaryOp::Add, bar_ticks, round_up);
    let per_bar = a.bin(BinaryOp::IDiv, bar_ticks, grid_r);
    let len = a.konst(len as f64);
    let fits = a.bin(BinaryOp::Le, len, per_bar);
    let bar = a.load(Column::BarInRun);
    let bars = a.bin(BinaryOp::Mul, bar, per_bar);
    let running = a.bin(BinaryOp::Add, bars, step);
    let step = a.select(fits, step, running);
    a.bin(BinaryOp::IRem, step, len)
}

/// Moves each onset by the `offsets` template entry for its grid step. The template is
/// added to `consts`.
pub fn groove_timing(offsets: &[f64], grid_ticks: i64, consts: &mut Vec<f64>) -> PerformOp {
    let offsets = pool(consts, offsets);
    let mut a = Asm::new("groove_timing");
    let slot = groove_slot(&mut a, grid_ticks, offsets.len as usize);
    let shift = a.const_at(offsets, slot);
    a.shift_onset(shift, "groove");
    a.kernel()
}

/// Scales each velocity by the `scales` template entry for its grid step. The template is
/// added to `consts`.
pub fn groove_velocity(scales: &[f64], grid_ticks: i64, consts: &mut Vec<f64>) -> PerformOp {
    let scales = pool(consts, scales);
    let mut a = Asm::new("groove_velocity");
    let slot = groove_slot(&mut a, grid_ticks, scales.len as usize);
    let scale = a.const_at(scales, slot);
    let scale = a.single(scale);
    a.scale_velocity(scale, 0.0, 1.0);
    a.kernel()
}

/// Global slots the onset span is handed over in.
const SPAN_FIRST: u8 = 0;
const SPAN_LAST: u8 = 1;
const SPAN_MEASURED: u8 = 2;

/// Scales velocity along a ramp from `start_scale` at the earliest onset to `end_scale` at
/// the latest: one kernel measures the span, the next applies the ramp. A table of fewer
/// than two rows is left alone.
pub fn dynamics(start_scale: f32, end_scale: f32) -> [PerformOp; 2] {
    let mut a = Asm::new("onset_span");
    a.section(INIT);
    let (first, last) = (a.konst(0.0), a.konst(0.0));
    a.section(ROW);
    let onset = a.load(Column::Onset);
    let row = a.load(Column::Row);
    let zero = a.konst(0.0);
    let is_first = a.bin(BinaryOp::Eq, row, zero);
    let lower = a.bin(BinaryOp::Min, first, onset);
    a.select_into(first, is_first, onset, lower);
    let higher = a.bin(BinaryOp::Max, last, onset);
    a.select_into(last, is_first, onset, higher);
    a.section(FINISH);
    let rows = a.reg();
    a.push(Insn::RowCount { dst: rows.0 });
    let two = a.konst(2.0);
    let measured = a.bin(BinaryOp::Ge, rows, two);
    for (slot, src) in [
        (SPAN_FIRST, first),
        (SPAN_LAST, last),
        (SPAN_MEASURED, measured),
    ] {
        a.push(Insn::SetGlobal { slot, src: src.0 });
    }
    let measure = a.kernel();

    let mut a = Asm::new("ramp_velocity");
    a.section(INIT);
    let global = |a: &mut Asm, slot: u8| {
        let dst = a.reg();
        a.push(Insn::GetGlobal { dst: dst.0, slot });
        dst
    };
    let measured = global(&mut a, SPAN_MEASURED);
    let first = global(&mut a, SPAN_FIRST);
    let last = global(&mut a, SPAN_LAST);
    let span = a.bin(BinaryOp::Sub, last, first);
    let floor = a.konst(1e-6);
    let span = a.bin(BinaryOp::Max, span, floor);
    a.section(ROW);
    a.when(measured, |a| {
        let onset = a.load(Column::Onset);
        let since = a.bin(BinaryOp::Sub, onset, first);
        let u = a.bin(BinaryOp::Div, since, span);
        let u = a.clamp(u, 0.0, 1.0);
        let u = a.single(u);
        let start = a.konst(start_scale.into());
        let rise = a.konst((end_scale - start_scale).into());
        let up = a.bin32(BinaryOp::Mul, rise, u);
        let scale = a.bin32(BinaryOp::Add, start, up);
        a.scale_velocity(scale, 0.0, 1.0);
    });
    [measure, a.kernel()]
}

/// Emits pitch-bend gestures across each tone after `delay_s`: a sine of `rate_hz` and
/// `depth_cents` that fades in over 120 ms, then a return to 0 at the note-off. A tone not
/// longer than the delay and 20 ms gets none.
pub fn vibrato(rate_hz: f64, depth_cents: f64, delay_s: f64) -> PerformOp {
    let depth_st = f64::from((depth_cents / 100.0) as f32);
    let step = (1.0 / (rate_hz * 8.0)).clamp(0.005, 0.025);
    let mut a = Asm::new("vibrato");
    let onset = a.load(Column::Onset);
    let release = a.load(Column::Release);
    let length = a.bin(BinaryOp::Sub, release, onset);
    let shortest = a.konst(delay_s + 0.02);
    let short = a.bin(BinaryOp::Le, length, shortest);
    let long = a.un(UnaryOp::Not, short);
    a.when(long, |a| {
        let delay = a.konst(delay_s);
        let start = a.bin(BinaryOp::Add, onset, delay);
        let (fade, zero, one) = (a.konst(0.12), a.konst(0.0), a.konst(1.0));
        let turn = a.konst(std::f64::consts::TAU * rate_hz);
        let depth = a.konst(depth_st);
        let step = a.konst(step);
        let cur = a.un(UnaryOp::Move, start);
        let more = a.bin(BinaryOp::Lt, cur, release);
        a.repeat_while(more, |a| {
            let elapsed = a.bin(BinaryOp::Sub, cur, start);
            let ramp = a.bin(BinaryOp::Div, elapsed, fade);
            let ramp = a.reg_clamp(ramp, zero, one);
            let ramp = a.single(ramp);
            let phase = a.bin(BinaryOp::Mul, turn, elapsed);
            let sine = a.un(UnaryOp::Sin, phase);
            let sine = a.single(sine);
            let amount = a.bin32(BinaryOp::Mul, depth, ramp);
            let semitones = a.bin32(BinaryOp::Mul, amount, sine);
            a.emit(Gesture::PitchBend, cur, semitones);
            a.bin_into(cur, BinaryOp::Add, cur, step);
            a.bin_into(more, BinaryOp::Lt, cur, release);
        });
        a.emit(Gesture::PitchBend, release, zero);
    });
    a.kernel()
}

impl Asm {
    fn reg_clamp(&mut self, src: R, lo: R, hi: R) -> R {
        let dst = self.reg();
        self.push(Insn::Clamp {
            dst: dst.0,
            src: src.0,
            lo: lo.0,
            hi: hi.0,
        });
        dst
    }
}

/// Moves each velocity towards the mean of the rows either side (those there are), by
/// `weight`.
pub fn smooth_velocity(weight: f32) -> PerformOp {
    let mut a = Asm::new("smooth_velocity");
    let zero = a.konst(0.0);
    let mut sum = zero;
    let mut count = zero;
    for offset in [-1, 1] {
        let there = a.reg();
        a.push(Insn::Exists {
            dst: there.0,
            offset,
        });
        let velocity = a.load_at(Column::Velocity, offset);
        let term = a.select(there, velocity, zero);
        sum = a.bin32(BinaryOp::Add, sum, term);
        count = a.bin(BinaryOp::Add, count, there);
    }
    let any = a.bin(BinaryOp::Gt, count, zero);
    a.when(any, |a| {
        let mean = a.bin32(BinaryOp::Div, sum, count);
        let velocity = a.load(Column::Velocity);
        let towards = a.bin32(BinaryOp::Sub, mean, velocity);
        let weight = a.konst(weight.into());
        let step = a.bin32(BinaryOp::Mul, towards, weight);
        let moved = a.bin32(BinaryOp::Add, velocity, step);
        a.store(Column::Velocity, moved);
    });
    a.kernel()
}

/// Ties each row to the row before it when they belong to different voicings, the row is
/// not tied already, and the gap between them is at most `max_gap_ticks` (measured in
/// seconds at the opening tempo when the rows carry no written ticks). Expects the table
/// in onset order.
pub fn tie_to_previous(glide_s: f64, max_gap_ticks: i64) -> PerformOp {
    let mut a = Asm::new("tie_to_previous");
    let there = a.reg();
    a.push(Insn::Exists {
        dst: there.0,
        offset: -1,
    });
    a.when(there, |a| {
        let same = a.reg();
        a.push(Insn::SameId {
            dst: same.0,
            id: IdColumn::Voicing,
            offset: -1,
        });
        let tied = a.load(Column::Tied);
        let blocked = a.bin(BinaryOp::Max, same, tied);
        let free = a.un(UnaryOp::Not, blocked);
        a.when(free, |a| {
            // Only consecutive notes are joined, never across a rest (which would leave a
            // note stuck on).
            let prev_start = a.load_at(Column::TickStart, -1);
            let prev_end = a.load_at(Column::TickEnd, -1);
            let start = a.load(Column::TickStart);
            let zero = a.konst(0.0);
            let spans = a.bin(BinaryOp::Gt, prev_end, prev_start);
            let placed = a.bin(BinaryOp::Gt, start, zero);
            let has_ticks = a.bin(BinaryOp::Max, spans, placed);
            let gap = a.bin(BinaryOp::Sub, start, prev_end);
            let max_gap = a.konst(max_gap_ticks as f64);
            let near_in_ticks = a.bin(BinaryOp::Le, gap, max_gap);
            let onset = a.load(Column::Onset);
            let prev_release = a.load_at(Column::Release, -1);
            let gap_s = a.bin(BinaryOp::Sub, onset, prev_release);
            let ppq = a.konst(CANONICAL_PPQ as f64);
            let beat_end = a.seconds(ppq);
            let beat_start = a.seconds(zero);
            let beat = a.bin(BinaryOp::Sub, beat_end, beat_start);
            let shortest = a.konst(0.05);
            let beat = a.bin(BinaryOp::Max, beat, shortest);
            let gap_beats = a.konst(max_gap_ticks as f64 / CANONICAL_PPQ as f64);
            let limit = a.bin(BinaryOp::Mul, gap_beats, beat);
            let slack = a.konst(1e-6);
            let limit = a.bin(BinaryOp::Add, limit, slack);
            let near_in_seconds = a.bin(BinaryOp::Le, gap_s, limit);
            let near = a.select(has_ticks, near_in_ticks, near_in_seconds);
            a.when(near, |a| {
                let glide = a.konst(glide_s);
                a.push(Insn::Tie {
                    offset: -1,
                    glide: glide.0,
                });
            });
        });
    });
    a.kernel()
}

/// Stable sort of the rows by onset.
pub fn sort_by_onset() -> PerformOp {
    PerformOp::Sort { key: Column::Onset }
}

/// Puts a grace note `grace_offset_s` before every row, at `velocity_scale` of its
/// velocity. `ordinal` is the modifier's place in its clause, for the grace notes' ids.
pub fn flam(grace_offset_s: f64, velocity_scale: f32, ordinal: u64) -> [PerformOp; 2] {
    let mut a = Asm::new("flam");
    let copy = a.load(Column::Copy);
    let zero = a.konst(0.0);
    let grace = a.bin(BinaryOp::Eq, copy, zero);
    a.when(grace, |a| {
        a.derive_ids(ordinal, 1, 2, zero);
        let onset = a.load(Column::Onset);
        let offset = a.konst(grace_offset_s);
        let early = a.bin(BinaryOp::Sub, onset, offset);
        let at = a.reg();
        a.push(Insn::ClampAtStart {
            dst: at.0,
            src: early.0,
            modifier: "flam",
        });
        a.store(Column::Onset, at);
        let shortest = a.konst(0.01);
        let end = a.bin(BinaryOp::Add, at, shortest);
        let end = a.bin(BinaryOp::Max, onset, end);
        a.store(Column::Release, end);
        let scale = a.konst(velocity_scale.into());
        a.scale_velocity(scale, 0.05, 1.0);
        a.push(Insn::Untie);
    });
    [
        PerformOp::Expand {
            copies: 2,
            layout: Layout::Interleave,
        },
        a.kernel(),
    ]
}

/// Splits every row into `subdivisions` hits across its sounding length, with velocity
/// scaled along a ramp from `start_vel_scale` to `end_vel_scale`. `ordinal` is the
/// modifier's place in its clause, for the added hits' ids.
pub fn roll(
    subdivisions: u32,
    start_vel_scale: f32,
    end_vel_scale: f32,
    ordinal: u64,
) -> [PerformOp; 2] {
    let mut a = Asm::new("roll");
    let k = a.load(Column::Copy);
    let onset = a.load(Column::Onset);
    let release = a.load(Column::Release);
    let length = a.bin(BinaryOp::Sub, release, onset);
    let shortest = a.konst(0.01);
    let length = a.bin(BinaryOp::Max, length, shortest);
    let n = a.konst(subdivisions.into());
    let step = a.bin(BinaryOp::Div, length, n);
    let last = a.konst(f64::from(subdivisions.saturating_sub(1) as f32));
    let u = a.bin32(BinaryOp::Div, k, last);
    let start = a.konst(start_vel_scale.into());
    let rise = a.konst((end_vel_scale - start_vel_scale).into());
    let up = a.bin32(BinaryOp::Mul, rise, u);
    let scale = a.bin32(BinaryOp::Add, start, up);
    let into = a.bin(BinaryOp::Mul, k, step);
    let hit = a.bin(BinaryOp::Add, onset, into);
    a.store(Column::Onset, hit);
    let one = a.konst(1.0);
    let next = a.bin(BinaryOp::Add, k, one);
    let end = a.bin(BinaryOp::Mul, next, step);
    let ninety = a.konst(0.9);
    let end = a.bin(BinaryOp::Mul, end, ninety);
    let end = a.bin(BinaryOp::Add, onset, end);
    a.store(Column::Release, end);
    a.scale_velocity(scale, 0.05, 1.0);
    let zero = a.konst(0.0);
    let added = a.bin(BinaryOp::Gt, k, zero);
    a.when(added, |a| {
        a.derive_ids(ordinal, 3, 4, k);
        a.push(Insn::Untie);
    });
    [
        PerformOp::Expand {
            // Fewer than two hits is no roll: an expansion of no copies, which the program
            // refuses.
            copies: if (2..=256).contains(&subdivisions) {
                subdivisions as u16
            } else {
                0
            },
            layout: Layout::Interleave,
        },
        a.kernel(),
    ]
}

/// Appends a release tone at every row's note-off, `pitch_offset` semitones away, at
/// `velocity_scale` of its velocity, lasting `duration_s`. `ordinal` is the modifier's
/// place in its clause, for the release tones' ids.
pub fn releases(
    pitch_offset: f64,
    velocity_scale: f32,
    duration_s: f64,
    ordinal: u64,
) -> [PerformOp; 2] {
    let mut a = Asm::new("releases");
    let copy = a.load(Column::Copy);
    let one = a.konst(1.0);
    let added = a.bin(BinaryOp::Eq, copy, one);
    a.when(added, |a| {
        let zero = a.konst(0.0);
        a.derive_ids(ordinal, 5, 6, zero);
        let release = a.load(Column::Release);
        a.store(Column::Onset, release);
        let duration = a.konst(duration_s);
        let end = a.bin(BinaryOp::Add, release, duration);
        a.store(Column::Release, end);
        let pitch = a.load(Column::Pitch);
        let offset = a.konst(pitch_offset);
        let pitch = a.bin(BinaryOp::Add, pitch, offset);
        a.store(Column::Pitch, pitch);
        let scale = a.konst(velocity_scale.into());
        a.scale_velocity(scale, 0.05, 1.0);
        a.push(Insn::Untie);
    });
    [
        PerformOp::Expand {
            copies: 2,
            layout: Layout::Append,
        },
        a.kernel(),
    ]
}

/// Emits sustain-pedal gestures on controller `cc`: down (to `half_pedal`) at each new
/// onset, lifted `re_pedal_gap_s` before it, and lifted at the last note-off. Onsets within
/// 10 ms of the last one pedalled share its pedal. Expects the table in onset order.
pub fn pedal(cc: u8, re_pedal_gap_s: f64, half_pedal: f32) -> PerformOp {
    let gesture = Gesture::ControlChange { cc };
    let mut a = Asm::new("pedal");
    a.section(INIT);
    let (pedalled, last, last_off) = (a.konst(0.0), a.konst(0.0), a.konst(0.0));
    a.section(ROW);
    let onset = a.load(Column::Onset);
    let release = a.load(Column::Release);
    let row = a.load(Column::Row);
    let zero = a.konst(0.0);
    let is_first = a.bin(BinaryOp::Eq, row, zero);
    let later = a.bin(BinaryOp::Max, last_off, release);
    a.select_into(last_off, is_first, release, later);
    let fresh = a.un(UnaryOp::Not, pedalled);
    let since = a.bin(BinaryOp::Sub, onset, last);
    let since = a.un(UnaryOp::Abs, since);
    let apart = a.konst(0.01);
    let apart = a.bin(BinaryOp::Gt, since, apart);
    let down = a.bin(BinaryOp::Max, fresh, apart);
    a.when(down, |a| {
        a.when(pedalled, |a| {
            let gap = a.konst(re_pedal_gap_s);
            let lift = a.bin(BinaryOp::Sub, onset, gap);
            let lift = a.bin(BinaryOp::Max, lift, zero);
            a.emit(gesture, lift, zero);
        });
        let depth = a.konst(half_pedal.into());
        a.emit(gesture, onset, depth);
        a.un_into(last, UnaryOp::Move, onset);
        a.set(pedalled, 1.0);
    });
    a.section(FINISH);
    let rows = a.reg();
    a.push(Insn::RowCount { dst: rows.0 });
    let zero = a.konst(0.0);
    let any = a.bin(BinaryOp::Gt, rows, zero);
    a.when(any, |a| a.emit(gesture, last_off, zero));
    a.kernel()
}

/// The written timing [`crate::lower_part`] gives the rows: each row's onset at its written
/// start and its note-off at `gates[row]` of its written length (rounded to a tick). The
/// per-row gates are added to `consts`.
pub fn voicing(gates: &[f64], consts: &mut Vec<f64>) -> PerformOp {
    let gates = pool(consts, gates);
    let mut a = Asm::new("voicing");
    let row = a.load(Column::Row);
    let start = a.load(Column::TickStart);
    let end = a.load(Column::TickEnd);
    let length = a.bin(BinaryOp::Sub, end, start);
    let gate = a.const_at(gates, row);
    let gated = a.bin(BinaryOp::Mul, length, gate);
    let gated = a.un(UnaryOp::Round, gated);
    let off = a.bin(BinaryOp::Add, start, gated);
    let release = a.seconds(off);
    a.store(Column::Release, release);
    let onset = a.seconds(start);
    a.store(Column::Onset, onset);
    a.kernel()
}

/// The kernel of a pure `.mz` performance function: its nodes in order, each in the
/// register [`PerformFn::registers`] gives it; then its faults, in order; then its writes.
/// A new onset passes through [`Insn::ClampAtStart`] like every built-in timing push.
pub fn user_fn(f: &PerformFn) -> Result<PerformOp, ModifierError> {
    let invalid = |reason| ModifierError::InvalidFunction { reason };
    f.check().map_err(invalid)?;
    let regs = f
        .registers()
        .ok_or(invalid("too many values are live at once"))?;
    let mut row = Vec::with_capacity(f.nodes.len() + f.faults.len() + f.writes.len() + 1);
    for (i, node) in f.nodes.iter().enumerate() {
        let dst = regs[i];
        let r = |n: u32| regs[n as usize];
        row.push(match *node {
            FnNode::Const(value) => Insn::Const { dst, value },
            FnNode::Load { field, offset } => Insn::Load {
                dst,
                col: column(field),
                offset: offset.into(),
            },
            FnNode::Exists { offset } => Insn::Exists {
                dst,
                offset: offset.into(),
            },
            FnNode::Count => Insn::RowCount { dst },
            FnNode::Unary(op, a) => Insn::Unary {
                op: unary_op(op),
                dst,
                src: r(a),
            },
            FnNode::Binary(op, a, b) => Insn::Binary {
                op: binary_op(op),
                dst,
                a: r(a),
                b: r(b),
            },
            FnNode::Select(cond, then, otherwise) => Insn::Select {
                dst,
                cond: r(cond),
                then: r(then),
                otherwise: r(otherwise),
            },
        });
    }
    for &(cond, fault) in &f.faults {
        row.push(Insn::Fault {
            cond: regs[cond as usize],
            fault,
        });
    }
    // Every other column first, so that the onset may be clamped in its own register.
    let mut onset = None;
    for &(field, node) in &f.writes {
        let src = regs[node as usize];
        if field == NoteField::Onset {
            onset = Some(src);
        } else {
            row.push(Insn::Store {
                col: column(field),
                src,
            });
        }
    }
    if let Some(src) = onset {
        row.push(Insn::ClampAtStart {
            dst: src,
            src,
            modifier: "fn",
        });
        row.push(Insn::Store {
            col: Column::Onset,
            src,
        });
    }
    Ok(PerformOp::Kernel(Kernel {
        label: "fn",
        init: Vec::new(),
        row,
        finish: Vec::new(),
    }))
}

fn column(field: NoteField) -> Column {
    match field {
        NoteField::Onset => Column::Onset,
        NoteField::Release => Column::Release,
        NoteField::Pitch => Column::Pitch,
        NoteField::Velocity => Column::Velocity,
        NoteField::At => Column::TickStart,
        NoteField::End => Column::TickEnd,
        NoteField::InBar => Column::InBar,
        NoteField::BarLen => Column::BarTicks,
        NoteField::Bar => Column::BarInRun,
        NoteField::InSection => Column::InSection,
        NoteField::Occurrence => Column::Occurrence,
        NoteField::Index => Column::Row,
        NoteField::Tied => Column::Tied,
    }
}

fn unary_op(op: FnUnary) -> UnaryOp {
    match op {
        FnUnary::Neg => UnaryOp::Neg,
        FnUnary::Abs => UnaryOp::Abs,
        FnUnary::Not => UnaryOp::Not,
        FnUnary::Floor => UnaryOp::Floor,
        FnUnary::Ceil => UnaryOp::Ceil,
        FnUnary::Round => UnaryOp::Round,
        FnUnary::Trunc => UnaryOp::Trunc,
        FnUnary::Sqrt => UnaryOp::Sqrt,
        FnUnary::Exp => UnaryOp::Exp,
        FnUnary::Exp2 => UnaryOp::Exp2,
        FnUnary::Ln => UnaryOp::Ln,
        FnUnary::Log2 => UnaryOp::Log2,
        FnUnary::Sin => UnaryOp::Sin,
        FnUnary::Cos => UnaryOp::Cos,
        FnUnary::Tan => UnaryOp::Tan,
        FnUnary::Tanh => UnaryOp::Tanh,
        FnUnary::Atan => UnaryOp::Atan,
    }
}

fn binary_op(op: FnBinary) -> BinaryOp {
    match op {
        FnBinary::Add => BinaryOp::Add,
        FnBinary::Sub => BinaryOp::Sub,
        FnBinary::Mul => BinaryOp::Mul,
        FnBinary::Div => BinaryOp::Div,
        FnBinary::Rem => BinaryOp::Rem,
        FnBinary::Pow => BinaryOp::Pow,
        FnBinary::Atan2 => BinaryOp::Atan2,
        FnBinary::Min => BinaryOp::Min,
        FnBinary::Max => BinaryOp::Max,
        FnBinary::Lt => BinaryOp::Lt,
        FnBinary::Le => BinaryOp::Le,
        FnBinary::Gt => BinaryOp::Gt,
        FnBinary::Ge => BinaryOp::Ge,
        FnBinary::Eq => BinaryOp::ApproxEq,
        FnBinary::Ne => BinaryOp::ApproxNe,
    }
}
