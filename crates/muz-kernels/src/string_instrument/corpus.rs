//! The radiation of the body, in stereo.
//!
//! Nothing of the string reaches the output directly. What is heard is the
//! sum of three parts that share no pole: what the modes inside the string
//! loop radiate from their own motion, a recursive bank of the remaining
//! modes below [`RADIATION_SPLIT_HZ`](super::calibration::RADIATION_SPLIT_HZ)
//! driven by the force on the bridge feet, and a finite impulse response for
//! everything above it. The bank and the residual run at the output rate.
//!
//! The bank is laid out mode by mode in lanes, so that a block of frames
//! goes through it a few modes at a time. A coarse body keeps the bank in
//! single precision.

use std::f64::consts::{PI, TAU};

use rustfft::num_complex::Complex64;

use super::calibration::{InstrumentCalibration, RadiationModeSpec};
use super::waveguide::DECIMATED_CHANNELS;

/// Modes that go through the bank side by side.
const LANES: usize = 4;

/// The coefficients of [`LANES`] modes of the recursive bank; a bank is
/// padded to a whole number of groups with modes that do nothing.
#[derive(Clone, Copy, Debug, Default)]
struct Group<T> {
    /// Rotation per sample, already shrunk by the decay per sample.
    cos: [T; LANES],
    sin: [T; LANES],
    /// What a unit force along and across the bowing plane drives.
    along: [T; LANES],
    across: [T; LANES],
    /// Each channel hears the mode's two quadratures with these gains.
    left: [[T; LANES]; 2],
    right: [[T; LANES]; 2],
}

/// How much of a mode's state a channel listening at `phase` hears when a
/// real force of unit amplitude drives the mode at its own frequency (`w`
/// radians a sample, `r` kept from each sample to the next), the drive
/// scaled by `1 - r`. A real force is two drives turning opposite ways: the
/// one that turns with the mode fills it to a half, and the other adds its
/// small share with the phase the channel listens at.
fn heard(w: f64, r: f64, phase: f64) -> f64 {
    let with = Complex64::from_polar(1.0, -phase);
    let against =
        Complex64::from_polar(1.0 - r, phase) / (1.0 - Complex64::from_polar(r, -2.0 * w));
    0.5 * (with + against).norm()
}

macro_rules! bank {
    ($float:ty, $build:ident, $run:ident) => {
        fn $build(modes: &[RadiationModeSpec], rate: f64) -> Vec<Group<$float>> {
            let mut bank = vec![Group::<$float>::default(); modes.len().div_ceil(LANES)];
            for (i, m) in modes.iter().enumerate() {
                let (group, k) = (&mut bank[i / LANES], i % LANES);
                let w = TAU * m.freq_hz / rate;
                let r = (-PI * m.freq_hz / (m.q * rate)).exp();
                // Under a turning drive at the mode's own frequency the
                // state stands at 1 / (1 - r) per unit drive.
                let level = 1.0 - r;
                let (gain_l, gain_r) = (
                    m.gain_l / heard(w, r, m.phase_l),
                    m.gain_r / heard(w, r, m.phase_r),
                );
                group.cos[k] = (r * w.cos()) as $float;
                group.sin[k] = (r * w.sin()) as $float;
                group.along[k] = (level * m.drive_angle.cos()) as $float;
                group.across[k] = (level * m.drive_angle.sin()) as $float;
                group.left[0][k] = (gain_l * m.phase_l.cos()) as $float;
                group.left[1][k] = (gain_l * m.phase_l.sin()) as $float;
                group.right[0][k] = (gain_r * m.phase_r.cos()) as $float;
                group.right[1][k] = (gain_r * m.phase_r.sin()) as $float;
            }
            bank
        }

        /// One frame through the bank: what it adds to the two channels.
        #[inline(always)]
        fn $run(
            bank: &[Group<$float>],
            state: &mut [[[$float; LANES]; 2]],
            along: $float,
            across: $float,
        ) -> [$float; 2] {
            let mut sum_l = [0.0 as $float; LANES];
            let mut sum_r = [0.0 as $float; LANES];
            for (g, s) in bank.iter().zip(state.iter_mut()) {
                let [su, sv] = *s;
                let (mut u, mut v) = ([0.0 as $float; LANES], [0.0 as $float; LANES]);
                for k in 0..LANES {
                    u[k] = g.cos[k] * su[k] - g.sin[k] * sv[k]
                        + (g.along[k] * along + g.across[k] * across);
                    v[k] = g.sin[k] * su[k] + g.cos[k] * sv[k];
                }
                for k in 0..LANES {
                    sum_l[k] += g.left[0][k] * u[k] + g.left[1][k] * v[k];
                    sum_r[k] += g.right[0][k] * u[k] + g.right[1][k] * v[k];
                }
                *s = [u, v];
            }
            [
                (sum_l[0] + sum_l[1]) + (sum_l[2] + sum_l[3]),
                (sum_r[0] + sum_r[1]) + (sum_r[2] + sum_r[3]),
            ]
        }
    };
}

bank!(f64, build_fine, run_fine);
bank!(f32, build_coarse, run_coarse);

/// The sum of the products of `window` and `taps`, taken in lanes.
#[inline(always)]
fn dot(window: &[f32], taps: &[f32]) -> f32 {
    let mut acc = [0.0f32; FIR_LANES];
    let (window, taps) = (
        window.as_chunks::<FIR_LANES>().0,
        taps.as_chunks::<FIR_LANES>().0,
    );
    for (h, a) in window.iter().zip(taps) {
        for lane in 0..FIR_LANES {
            acc[lane] += h[lane] * a[lane];
        }
    }
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]))
}

/// Share of the force across the bowing plane in what drives the residual.
const RESIDUAL_CROSS: f64 = 0.6;
const DC_CORNER_HZ: f64 = 12.0;
/// Accumulators of the residual's sum of products.
const FIR_LANES: usize = 8;

/// The body: the recursive radiation bank and the high-frequency residual.
#[derive(Clone, Debug)]
pub struct DirectionalCorpus {
    fine: Vec<Group<f64>>,
    coarse: Vec<Group<f32>>,
    taps: usize,
    fir: [Vec<f32>; 2],
    gain: f64,
    dc_keep: f64,
    /// The bank's two quadratures, a group of lanes at a time; one of the
    /// two is empty.
    bank: Vec<[[f64; LANES]; 2]>,
    bank_coarse: Vec<[[f32; LANES]; 2]>,
    /// The residual's input, twice over so that a window never wraps.
    history: Vec<f32>,
    at: u32,
    dc_in: [f64; 2],
    dc_out: [f64; 2],
}

payload!(
    DirectionalCorpus,
    bank,
    bank_coarse,
    history,
    at,
    dc_in,
    dc_out
);

impl DirectionalCorpus {
    /// The body of `calibration` at an output rate of `rate` Hz.
    pub fn new(calibration: &InstrumentCalibration, rate: f64) -> Self {
        let coarse = calibration.tier.coarse_nut();
        let groups = calibration.radiation.len().div_ceil(LANES);
        let fir = calibration.residual_fir(rate);
        let taps = fir[0].len();
        assert!(taps.is_multiple_of(FIR_LANES));
        let (fine, coarse_bank) = if coarse {
            (Vec::new(), build_coarse(&calibration.radiation, rate))
        } else {
            (build_fine(&calibration.radiation, rate), Vec::new())
        };
        Self {
            fine,
            coarse: coarse_bank,
            taps,
            fir,
            gain: calibration.output_gain,
            dc_keep: 1.0 - TAU * DC_CORNER_HZ / rate,
            bank: vec![[[0.0; LANES]; 2]; if coarse { 0 } else { groups }],
            bank_coarse: vec![[[0.0; LANES]; 2]; if coarse { groups } else { 0 }],
            history: vec![0.0; 2 * taps],
            at: 0,
            dc_in: [0.0; 2],
            dc_out: [0.0; 2],
        }
    }

    pub fn clear(&mut self) {
        self.bank.fill([[0.0; LANES]; 2]);
        self.bank_coarse.fill([[0.0; LANES]; 2]);
        self.history.fill(0.0);
        self.at = 0;
        self.dc_in = [0.0; 2];
        self.dc_out = [0.0; 2];
    }

    /// One output sample from one decimated frame: what the modes in the
    /// string loop radiated (left, right) and the bridge-foot force (along,
    /// across).
    #[inline]
    pub fn process(&mut self, frame: [f64; DECIMATED_CHANNELS]) -> [f32; 2] {
        let (mut left, mut right) = ([0.0f32; 1], [0.0f32; 1]);
        self.process_block(&[frame], &mut left, &mut right);
        [left[0], right[0]]
    }

    /// One output sample per decimated frame. What comes out does not depend
    /// on how a stream of frames is cut into blocks.
    pub fn process_block(
        &mut self,
        frames: &[[f64; DECIMATED_CHANNELS]],
        left: &mut [f32],
        right: &mut [f32],
    ) {
        let taps = self.taps;
        let (fir_l, fir_r) = (&self.fir[0][..taps], &self.fir[1][..taps]);
        let mut at = self.at as usize;
        for ((frame, out_l), out_r) in frames.iter().zip(left.iter_mut()).zip(right.iter_mut()) {
            let [mut l, mut r, along, across] = *frame;
            if self.bank_coarse.is_empty() {
                let [bl, br] = run_fine(&self.fine, &mut self.bank, along, across);
                l += bl;
                r += br;
            } else {
                let [bl, br] = run_coarse(
                    &self.coarse,
                    &mut self.bank_coarse,
                    along as f32,
                    across as f32,
                );
                l += f64::from(bl);
                r += f64::from(br);
            }

            at = if at == 0 { taps - 1 } else { at - 1 };
            let x = (along + RESIDUAL_CROSS * across) as f32;
            self.history[at] = x;
            self.history[at + taps] = x;
            let window = &self.history[at..at + taps];
            l += f64::from(dot(window, fir_l));
            r += f64::from(dot(window, fir_r));

            // A body radiates nothing at rest, whatever steady force leans
            // on it.
            let yl = l - self.dc_in[0] + self.dc_keep * self.dc_out[0];
            let yr = r - self.dc_in[1] + self.dc_keep * self.dc_out[1];
            self.dc_in = [l, r];
            self.dc_out = [yl, yr];
            *out_l = (self.gain * yl) as f32;
            *out_r = (self.gain * yr) as f32;
        }
        self.at = at as u32;
    }

    /// Whether everything the body still holds is below `floor`.
    pub(crate) fn is_quiet(&self, floor: f64) -> bool {
        self.bank
            .iter()
            .flatten()
            .flatten()
            .all(|x| x.abs() < floor)
            && (self.bank_coarse.iter().flatten().flatten()).all(|x| f64::from(x.abs()) < floor)
            && self.history.iter().all(|x| f64::from(x.abs()) < floor)
            && self.dc_out.iter().all(|x| x.abs() < floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::string_instrument::calibration::{QualityTier, StringFamily};

    #[test]
    fn body_rings_at_its_modes_and_passes_no_steady_force() {
        for tier in [QualityTier::Standard, QualityTier::Monitor] {
            let cal = InstrumentCalibration::build(StringFamily::Violin, tier, 0, false);
            let mut corpus = DirectionalCorpus::new(&cal, 48_000.0);
            // A steady force dies away.
            let mut last = [0.0; 2];
            for _ in 0..96_000 {
                last = corpus.process([0.0, 0.0, 1.0, 0.0]);
            }
            assert!(last[0].abs() < 1e-3 && last[1].abs() < 1e-3, "{last:?}");
            // A tone on a bank mode comes out near that mode's gain; the two
            // channels are not copies of each other.
            corpus.clear();
            let mode = cal.radiation[cal.radiation.len() / 2];
            let (mut l, mut r, mut lr) = (0.0, 0.0, 0.0);
            for n in 0..96_000 {
                let x = (TAU * mode.freq_hz * n as f64 / 48_000.0).sin();
                let out = corpus.process([
                    0.0,
                    0.0,
                    x * mode.drive_angle.cos(),
                    x * mode.drive_angle.sin(),
                ]);
                if n >= 48_000 {
                    l += f64::from(out[0]).powi(2);
                    r += f64::from(out[1]).powi(2);
                    lr += f64::from(out[0] * out[1]);
                }
            }
            let level = (2.0 * l / 48_000.0).sqrt() / cal.output_gain;
            assert!(
                level > 0.1 * mode.gain_l && level < 6.0 * mode.gain_l.max(1.0),
                "{level}"
            );
            assert!(lr.abs() / (l * r).sqrt() < 0.9999);
            assert!(!corpus.is_quiet(1e-30));
        }
    }

    /// Amplitude of what the two channels make of a unit force at `hz`
    /// along `angle`, once the body has settled.
    fn heard_at(corpus: &mut DirectionalCorpus, rate: f64, hz: f64, angle: f64) -> [f64; 2] {
        corpus.clear();
        let settle = rate as usize;
        let (mut l, mut r) = (0.0, 0.0);
        for n in 0..2 * settle {
            let x = (TAU * hz * n as f64 / rate).sin();
            let out = corpus.process([0.0, 0.0, x * angle.cos(), x * angle.sin()]);
            if n >= settle {
                l += f64::from(out[0]).powi(2);
                r += f64::from(out[1]).powi(2);
            }
        }
        [
            (2.0 * l / settle as f64).sqrt(),
            (2.0 * r / settle as f64).sqrt(),
        ]
    }

    #[test]
    fn a_mode_alone_is_heard_at_its_gain_at_every_rate() {
        let cal =
            InstrumentCalibration::build(StringFamily::Cello, QualityTier::Standard, 0, false);
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            // A mode of the bank with nothing else in the body.
            for index in [0, cal.radiation.len() / 2, cal.radiation.len() - 1] {
                let mode = cal.radiation[index];
                let alone = InstrumentCalibration {
                    radiation: vec![mode],
                    residual: Vec::new(),
                    output_gain: 1.0,
                    ..cal.clone()
                };
                let mut corpus = DirectionalCorpus::new(&alone, rate);
                let [l, r] = heard_at(&mut corpus, rate, mode.freq_hz, mode.drive_angle);
                assert!(
                    (l / mode.gain_l - 1.0).abs() < 0.01,
                    "{rate} Hz, {} Hz: left {l} of {}",
                    mode.freq_hz,
                    mode.gain_l
                );
                assert!(
                    (r / mode.gain_r - 1.0).abs() < 0.01,
                    "{rate} Hz, {} Hz: right {r} of {}",
                    mode.freq_hz,
                    mode.gain_r
                );
            }
            // A mode of the residual with nothing else in the body: the
            // same frequency and the same level whatever the rate.
            for index in [0, cal.residual.len() / 3, 2 * cal.residual.len() / 3] {
                let mode = cal.residual[index];
                let alone = InstrumentCalibration {
                    radiation: Vec::new(),
                    residual: vec![mode],
                    output_gain: 1.0,
                    ..cal.clone()
                };
                let mut corpus = DirectionalCorpus::new(&alone, rate);
                let [l, r] = heard_at(&mut corpus, rate, mode.freq_hz, 0.0);
                assert!(
                    (l / mode.gain_l - 1.0).abs() < 0.06,
                    "{rate} Hz, {} Hz: left {l} of {}",
                    mode.freq_hz,
                    mode.gain_l
                );
                assert!(
                    (r / mode.gain_r - 1.0).abs() < 0.06,
                    "{rate} Hz, {} Hz: right {r} of {}",
                    mode.freq_hz,
                    mode.gain_r
                );
                // Off the mode by a third of an octave it has all but gone.
                let [off, _] = heard_at(&mut corpus, rate, 1.26 * mode.freq_hz, 0.0);
                assert!(
                    off < 0.35 * l,
                    "{rate} Hz, {} Hz: {off} beside {l}",
                    mode.freq_hz
                );
            }
        }
    }

    #[test]
    fn blocks_of_any_length_come_to_the_same_samples() {
        for tier in [QualityTier::Standard, QualityTier::Monitor] {
            let cal = InstrumentCalibration::build(StringFamily::Cello, tier, 0, false);
            let frames: Vec<[f64; 4]> = (0..2000)
                .map(|n| {
                    let t = n as f64;
                    [
                        0.0,
                        0.0,
                        (0.05 * t).sin() + (0.9 * t).sin(),
                        (0.31 * t).cos(),
                    ]
                })
                .collect();
            let mut whole = DirectionalCorpus::new(&cal, 48_000.0);
            let (mut l, mut r) = (vec![0.0f32; 2000], vec![0.0f32; 2000]);
            whole.process_block(&frames, &mut l, &mut r);
            let mut cut = DirectionalCorpus::new(&cal, 48_000.0);
            let (mut cl, mut cr) = (vec![0.0f32; 2000], vec![0.0f32; 2000]);
            let mut at = 0;
            for size in [1usize, 7, 64, 3, 500, 129].into_iter().cycle() {
                let end = (at + size).min(2000);
                cut.process_block(&frames[at..end], &mut cl[at..end], &mut cr[at..end]);
                at = end;
                if at == 2000 {
                    break;
                }
            }
            assert!(l == cl && r == cr, "{tier:?}");
            assert!(l.iter().any(|x| x.abs() > 1e-6));
        }
    }
}
