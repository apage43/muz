//! String physics and acoustic truth harness: typed measurements of bowed and
//! plucked string renders, bow-regime map scanners, impostor signals the
//! measurements must reject, and the gate suite that turns measurements into
//! [`GateMetric`] records.
//!
//! Everything here is a pure function of audio (or bridge force) samples. A
//! measurement the signal leaves undefined is NaN, and a gate on a NaN fails.
//! Every threshold in [`StringGateSuite::solo_grade`] has provenance `prior`.

use crate::acoustic::DB_FLOOR;
use crate::{StereoSignal, bound_metric};
use muz_types::{GateBound, GateMetric, GateSeverity};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex;
use std::f64::consts::TAU;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

// ---------------------------------------------------------------------------
// Signal helpers
// ---------------------------------------------------------------------------

fn amplitude_db(ratio: f64) -> f64 {
    if ratio > 0.0 {
        (20.0 * ratio.log10()).max(DB_FLOOR)
    } else if ratio.is_nan() {
        f64::NAN
    } else {
        DB_FLOOR
    }
}

fn power_db(ratio: f64) -> f64 {
    if ratio > 0.0 {
        (10.0 * ratio.log10()).max(DB_FLOOR)
    } else if ratio.is_nan() {
        f64::NAN
    } else {
        DB_FLOOR
    }
}

fn cents(ratio: f64) -> f64 {
    1200.0 * ratio.log2()
}

fn rms(signal: &[f32]) -> f64 {
    if signal.is_empty() {
        return 0.0;
    }
    let power: f64 = signal.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (power / signal.len() as f64).sqrt()
}

fn frames(sample_rate: u32, seconds: f64) -> usize {
    (seconds * f64::from(sample_rate)).round().max(0.0) as usize
}

/// The part of `signal` between two times, clamped to its length.
fn span(signal: &[f32], sample_rate: u32, from_s: f64, to_s: f64) -> &[f32] {
    let from = frames(sample_rate, from_s).min(signal.len());
    let to = frames(sample_rate, to_s).clamp(from, signal.len());
    &signal[from..to]
}

/// RMS of consecutive chunks of `chunk` samples.
fn rms_envelope(signal: &[f32], chunk: usize) -> Vec<f64> {
    signal.chunks(chunk.max(1)).map(rms).collect()
}

fn mono_mix(signal: &StereoSignal) -> Vec<f32> {
    signal
        .0
        .iter()
        .zip(&signal.1)
        .map(|(l, r)| 0.5 * (l + r))
        .collect()
}

/// Frequency of a MIDI note number at A4 = 440 Hz.
pub fn midi_hz(midi: f64) -> f64 {
    440.0 * 2f64.powf((midi - 69.0) / 12.0)
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let at = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = at.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (at - lo as f64)
}

fn sorted(values: &[f64]) -> Vec<f64> {
    let mut v: Vec<f64> = values.iter().copied().filter(|x| x.is_finite()).collect();
    v.sort_by(f64::total_cmp);
    v
}

fn mean_sd(values: &[f64]) -> (f64, f64) {
    if values.is_empty() {
        return (f64::NAN, f64::NAN);
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
    (mean, var.sqrt())
}

/// Least-squares slope of `y` against `x`; NaN with fewer than two distinct points.
fn slope(points: &[(f64, f64)]) -> f64 {
    let n = points.len() as f64;
    if points.len() < 2 {
        return f64::NAN;
    }
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxy: f64 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let sxx: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
    if sxx > 0.0 { sxy / sxx } else { f64::NAN }
}

#[derive(Clone, Copy)]
pub(crate) enum Window {
    Hann,
    BlackmanHarris,
}

impl Window {
    fn weight(self, i: usize, n: usize) -> f64 {
        let x = TAU * i as f64 / n as f64;
        match self {
            Self::Hann => 0.5 - 0.5 * x.cos(),
            Self::BlackmanHarris => {
                0.35875 - 0.48829 * x.cos() + 0.14128 * (2.0 * x).cos() - 0.01168 * (3.0 * x).cos()
            }
        }
    }

    /// Half width of the main lobe, in bins of the unpadded window.
    fn main_lobe_bins(self) -> f64 {
        match self {
            Self::Hann => 2.0,
            Self::BlackmanHarris => 4.0,
        }
    }
}

/// Amplitude spectrum of one windowed, zero-padded frame. A stationary
/// sinusoid of amplitude `a` reads `a` at its peak.
pub(crate) struct Spectrum {
    amplitude: Vec<f64>,
    bin_hz: f64,
    /// Bin width of the window before zero padding.
    window_bin_hz: f64,
    window: Window,
}

impl Spectrum {
    pub(crate) fn of(signal: &[f32], sample_rate: u32, window: Window, pad: usize) -> Self {
        let n = signal.len().max(2);
        let fft_len = (n * pad.max(1)).next_power_of_two();
        let fft = RealFftPlanner::<f64>::new().plan_fft_forward(fft_len);
        let mut input = fft.make_input_vec();
        let mut output = fft.make_output_vec();
        let mut gain = 0.0;
        for (i, &x) in signal.iter().enumerate() {
            let w = window.weight(i, n);
            input[i] = f64::from(x) * w;
            gain += w;
        }
        fft.process(&mut input, &mut output)
            .expect("FFT buffers are sized by the plan");
        let scale = if gain > 0.0 { 2.0 / gain } else { 0.0 };
        Self {
            amplitude: output.iter().map(|c| scale * c.norm()).collect(),
            bin_hz: f64::from(sample_rate) / fft_len as f64,
            window_bin_hz: f64::from(sample_rate) / n as f64,
            window,
        }
    }

    fn nyquist(&self) -> f64 {
        self.bin_hz * (self.amplitude.len() - 1) as f64
    }

    /// Largest component within `tolerance_hz` of `hz`: `(amplitude, hz)`,
    /// interpolated between bins.
    pub(crate) fn peak(&self, hz: f64, tolerance_hz: f64) -> (f64, f64) {
        let last = self.amplitude.len().saturating_sub(2).max(1);
        let bin = |f: f64| ((f / self.bin_hz).max(1.0) as usize).min(last);
        let (lo, hi) = (bin(hz - tolerance_hz), bin(hz + tolerance_hz + self.bin_hz));
        let mut best = lo;
        for i in lo..=hi {
            if self.amplitude[i] > self.amplitude[best] {
                best = i;
            }
        }
        let (l, c, r) = (
            self.amplitude[best - 1],
            self.amplitude[best],
            self.amplitude[best + 1],
        );
        if l > 0.0 && c > 0.0 && r > 0.0 && c >= l && c >= r {
            let (l, c, r) = (l.ln(), c.ln(), r.ln());
            let den = l - 2.0 * c + r;
            if den < 0.0 {
                let delta = 0.5 * (l - r) / den;
                return (
                    (c - 0.25 * (l - r) * delta).exp(),
                    (best as f64 + delta) * self.bin_hz,
                );
            }
        }
        (c, best as f64 * self.bin_hz)
    }
}

fn mean(frame: &[f32]) -> f64 {
    frame.iter().map(|&x| f64::from(x)).sum::<f64>() / frame.len().max(1) as f64
}

/// McLeod normalized square difference of `frame` for lags `0..=max_lag`:
/// `2 r(lag) / m(lag)` with both sums over the samples the lag leaves. The
/// frame's mean is removed first: a bridge force rides on a steady offset
/// that would otherwise correlate at every lag.
fn nsdf(frame: &[f32], max_lag: usize) -> Vec<f64> {
    let n = frame.len();
    if n < 2 {
        return vec![0.0; max_lag + 1];
    }
    let max_lag = max_lag.min(n - 1);
    let fft_len = (n + max_lag + 1).next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(fft_len);
    let inverse = planner.plan_fft_inverse(fft_len);
    let mut time = forward.make_input_vec();
    let mut freq = forward.make_output_vec();
    let mut prefix = vec![0.0; n + 1];
    let offset = mean(frame);
    for (i, &x) in frame.iter().enumerate() {
        let x = f64::from(x) - offset;
        time[i] = x;
        prefix[i + 1] = prefix[i] + x * x;
    }
    forward
        .process(&mut time, &mut freq)
        .expect("FFT buffers are sized by the plan");
    for c in &mut freq {
        *c = Complex::new(c.norm_sqr(), 0.0);
    }
    inverse
        .process(&mut freq, &mut time)
        .expect("FFT buffers are sized by the plan");
    (0..=max_lag)
        .map(|lag| {
            let energy = prefix[n - lag] + prefix[n] - prefix[lag];
            if energy > 0.0 {
                2.0 * time[lag] / fft_len as f64 / energy
            } else {
                0.0
            }
        })
        .collect()
}

/// Parabolic refinement of a local maximum at `index`: `(position, value)`.
fn refine_peak(values: &[f64], index: usize) -> (f64, f64) {
    if index == 0 || index + 1 >= values.len() {
        return (index as f64, values[index]);
    }
    let (l, c, r) = (values[index - 1], values[index], values[index + 1]);
    let den = l - 2.0 * c + r;
    if den < 0.0 && c >= l && c >= r {
        let delta = 0.5 * (l - r) / den;
        (index as f64 + delta, c - 0.25 * (l - r) * delta)
    } else {
        (index as f64, c)
    }
}

/// Maxima of the positive lobes of an NSDF between two lags, skipping the
/// lobe around lag zero.
fn key_maxima(values: &[f64], from_lag: usize, to_lag: usize) -> Vec<usize> {
    let to_lag = to_lag.min(values.len().saturating_sub(2));
    let mut start = 1;
    while start < to_lag && values[start] > 0.0 {
        start += 1;
    }
    let mut peaks = Vec::new();
    let mut i = start.max(from_lag).max(1);
    while i <= to_lag {
        if values[i] <= 0.0 {
            i += 1;
            continue;
        }
        let mut best = i;
        let mut j = i;
        while j <= to_lag && values[j] > 0.0 {
            if values[j] > values[best] {
                best = j;
            }
            j += 1;
        }
        if values[best] >= values[best - 1] && values[best] >= values[best + 1] {
            peaks.push(best);
        }
        i = j;
    }
    peaks
}

/// Best normalized autocorrelation of `frame` (less its mean) over integer
/// lags `lo_lag..=hi_lag`, every lag summed over the same samples:
/// `(lag, clarity)`.
fn periodicity(frame: &[f32], lo_lag: usize, hi_lag: usize) -> (f64, f64) {
    if lo_lag < 1 || lo_lag > hi_lag || hi_lag + 8 >= frame.len() {
        return (f64::NAN, 0.0);
    }
    let offset = mean(frame);
    let frame: Vec<f64> = frame.iter().map(|&x| f64::from(x) - offset).collect();
    let terms = frame.len() - hi_lag;
    let energy = |from: usize| -> f64 { frame[from..from + terms].iter().map(|x| x * x).sum() };
    let head = energy(0);
    let values: Vec<f64> = (lo_lag..=hi_lag)
        .map(|lag| {
            let cross: f64 = frame[..terms]
                .iter()
                .zip(&frame[lag..lag + terms])
                .map(|(a, b)| a * b)
                .sum();
            let total = head + energy(lag);
            if total > 0.0 {
                2.0 * cross / total
            } else {
                0.0
            }
        })
        .collect();
    let mut best = 0;
    for (i, v) in values.iter().enumerate() {
        if *v > values[best] {
            best = i;
        }
    }
    let (at, value) = refine_peak(&values, best);
    (lo_lag as f64 + at, value)
}

// ---------------------------------------------------------------------------
// Fundamental frequency
// ---------------------------------------------------------------------------

/// Range searched by [`estimate_f0`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct F0Search {
    pub min_hz: f64,
    pub max_hz: f64,
}

impl Default for F0Search {
    fn default() -> Self {
        Self {
            min_hz: 40.0,
            max_hz: 4500.0,
        }
    }
}

/// A fundamental estimated without being told the pitch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct F0Estimate {
    /// NaN when no periodicity was found.
    pub hz: f64,
    /// Normalized autocorrelation at the period, 0..1.
    pub clarity: f64,
    /// 1 when half the period is uncorrelated (the pitch is surely not an
    /// octave higher), 0 when half the period repeats as well as the period.
    pub octave_confidence: f64,
    /// 1 when twice the period repeats no better than the period, 0 when it
    /// repeats clearly better (period doubling under the reported pitch). NaN
    /// when the signal is too short to tell.
    pub subharmonic_confidence: f64,
}

impl F0Estimate {
    const UNPITCHED: Self = Self {
        hz: f64::NAN,
        clarity: 0.0,
        octave_confidence: 0.0,
        subharmonic_confidence: f64::NAN,
    };
}

/// Broadband fundamental estimate over at most the first 16384 samples.
pub fn estimate_f0(signal: &[f32], sample_rate: u32, search: F0Search) -> F0Estimate {
    let frame = &signal[..signal.len().min(16_384)];
    let sr = f64::from(sample_rate);
    if frame.len() < 64 || !(search.min_hz > 0.0 && search.max_hz > search.min_hz) {
        return F0Estimate::UNPITCHED;
    }
    let period_cap = ((sr / search.min_hz).ceil() as usize).min(frame.len() / 3);
    let max_lag = (2 * frame.len() / 3).max(period_cap + 2);
    let values = nsdf(frame, max_lag);
    let min_lag = ((sr / search.max_hz).floor() as usize).max(2);
    let peaks = key_maxima(&values, min_lag, period_cap);
    let Some(best) = peaks.iter().map(|&p| values[p]).reduce(f64::max) else {
        return F0Estimate::UNPITCHED;
    };
    let Some(&first) = peaks.iter().find(|&&p| values[p] >= 0.9 * best) else {
        return F0Estimate::UNPITCHED;
    };
    let (mut period, clarity) = refine_peak(&values, first);

    // Many periods apart, the same peak pins the period down more finely.
    let multiple = (((values.len() - 3) as f64 / period).floor() as usize).min(16);
    if multiple >= 2 {
        let center = multiple as f64 * period;
        let reach = 1.5 + 0.01 * center;
        let lo = ((center - reach).ceil() as usize).max(1);
        let hi = ((center + reach).floor() as usize).min(values.len() - 2);
        let mut at = lo;
        for lag in lo..=hi {
            if values[lag] > values[at] {
                at = lag;
            }
        }
        if at > lo && at < hi && values[at] > 0.5 * clarity {
            period = refine_peak(&values, at).0 / multiple as f64;
        }
    }

    let sample = |lag: f64| -> Option<f64> {
        let lo = lag.floor() as usize;
        (lo >= 1 && lo + 1 < values.len())
            .then(|| values[lo] + (values[lo + 1] - values[lo]) * (lag - lo as f64))
    };
    let octave_confidence = match sample(0.5 * period) {
        Some(half) if clarity > 0.0 && period >= 4.0 => {
            (1.0 - half.max(0.0) / clarity).clamp(0.0, 1.0)
        }
        _ => 1.0,
    };
    let subharmonic_confidence = match sample(2.0 * period) {
        Some(double) => (1.0 - (double - clarity) / 0.1).clamp(0.0, 1.0),
        None => f64::NAN,
    };
    F0Estimate {
        hz: sr / period,
        clarity,
        octave_confidence,
        subharmonic_confidence,
    }
}

// ---------------------------------------------------------------------------
// Harmonics, noise and the comb-notched residual
// ---------------------------------------------------------------------------

/// One sinusoidal component of a signal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PartialPeak {
    pub hz: f64,
    /// Peak amplitude of the sinusoid, in the signal's units.
    pub amplitude: f64,
}

/// The strongest component within `tolerance_hz` of each of `near_hz`, read
/// off one Hann-windowed spectrum of the whole signal and interpolated between
/// bins. The partials of a free decay a few tenths of a second long are placed
/// to a small fraction of a cent.
pub fn measure_partials(
    signal: &[f32],
    sample_rate: u32,
    near_hz: &[f64],
    tolerance_hz: f64,
) -> Vec<PartialPeak> {
    let spectrum = Spectrum::of(signal, sample_rate, Window::Hann, 8);
    near_hz
        .iter()
        .map(|&hz| {
            let (amplitude, hz) = spectrum.peak(hz, tolerance_hz);
            PartialPeak { hz, amplitude }
        })
        .collect()
}

/// Number of partials reported individually.
pub const PARTIALS: usize = 12;

/// Steady-state spectrum of a pitched string tone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringHarmonicAnalysis {
    pub f0: F0Estimate,
    /// Partials 1..=12 in dB relative to the strongest of them.
    pub harmonics_db_re_max: [f64; PARTIALS],
    /// Partials 1..=12 in dB relative to the first.
    pub harmonics_db_re_h1: [f64; PARTIALS],
    /// 1-based index of the strongest of the first twelve partials.
    pub strongest_partial: usize,
    /// Level of the first partial over the strongest other one, dB.
    pub h1_dominance_db: f64,
    /// Power-weighted mean frequency of all partials below 16 kHz.
    pub centroid_hz: f64,
    /// Power of odd partials over even ones among the first twelve, dB.
    pub odd_even_db: f64,
    /// Power at the partials over power between them, dB.
    pub hnr_db: f64,
    pub level_dbfs: f64,
}

struct CombSplit {
    harmonic_power: f64,
    residual_power: f64,
    carrier_power: f64,
    carrier_amplitude: f64,
    worst_spur_amplitude: f64,
    worst_spur_hz: f64,
    analyzed_fraction: f64,
}

/// Frequency of partial `k` of a stiff string, `k f0 sqrt(1 + B k^2)`.
pub fn stretched_partial_hz(f0_hz: f64, inharmonicity_b: f64, k: usize) -> f64 {
    let k = k as f64;
    k * f0_hz * (1.0 + inharmonicity_b * k * k).sqrt()
}

/// Half width of the notch around a partial at `hz`: the window's main lobe
/// with a margin, plus 0.15% for pitch drift.
fn notch_half_width(spectrum: &Spectrum, hz: f64) -> f64 {
    (spectrum.window.main_lobe_bins() + 2.0) * spectrum.window_bin_hz + 0.0015 * hz
}

/// Marks each bin with the 1-based partial whose notch covers it (0: none).
fn comb_mask(spectrum: &Spectrum, f0_hz: f64, inharmonicity_b: f64) -> Vec<u32> {
    let mut mask = vec![0u32; spectrum.amplitude.len()];
    let nyquist = spectrum.nyquist();
    if !(f0_hz.is_finite() && f0_hz > 0.0) {
        return mask;
    }
    let mut k = 1;
    loop {
        let hz = stretched_partial_hz(f0_hz, inharmonicity_b, k);
        if hz >= nyquist || k > 4096 {
            break;
        }
        let half = notch_half_width(spectrum, hz);
        let lo = ((hz - half) / spectrum.bin_hz).ceil().max(0.0) as usize;
        let hi = (((hz + half) / spectrum.bin_hz).floor() as usize).min(mask.len() - 1);
        for slot in &mut mask[lo.min(hi + 1)..=hi] {
            *slot = k as u32;
        }
        k += 1;
    }
    mask
}

fn comb_split(spectrum: &Spectrum, f0_hz: f64, inharmonicity_b: f64) -> CombSplit {
    let mask = comb_mask(spectrum, f0_hz, inharmonicity_b);
    // Below this the window's own skirt around DC is all there is.
    let first = ((20.0f64.max(spectrum.window.main_lobe_bins() * spectrum.window_bin_hz))
        / spectrum.bin_hz)
        .ceil() as usize;
    let mut per_partial: Vec<(f64, f64)> = Vec::new();
    let (mut residual_power, mut residual_bins) = (0.0, 0usize);
    let (mut worst, mut worst_bin) = (0.0, 0usize);
    for (bin, &a) in spectrum.amplitude.iter().enumerate().skip(first) {
        match mask[bin] {
            0 => {
                residual_power += a * a;
                residual_bins += 1;
                if a > worst {
                    (worst, worst_bin) = (a, bin);
                }
            }
            k => {
                let k = k as usize;
                if per_partial.len() < k {
                    per_partial.resize(k, (0.0, 0.0));
                }
                per_partial[k - 1].0 += a * a;
                per_partial[k - 1].1 = per_partial[k - 1].1.max(a);
            }
        }
    }
    let carrier = per_partial
        .iter()
        .copied()
        .fold((0.0, 0.0), |best, p| if p.0 > best.0 { p } else { best });
    let total_bins = spectrum.amplitude.len().saturating_sub(first).max(1);
    CombSplit {
        harmonic_power: per_partial.iter().map(|p| p.0).sum(),
        residual_power,
        carrier_power: carrier.0,
        carrier_amplitude: carrier.1,
        worst_spur_amplitude: worst,
        worst_spur_hz: worst_bin as f64 * spectrum.bin_hz,
        analyzed_fraction: residual_bins as f64 / total_bins as f64,
    }
}

/// Longest frame the steady-state analyses transform.
const STEADY_FRAME: usize = 32_768;

/// Measures the steady part of a tone: `signal` should hold only the sustain.
pub fn analyze_harmonics(
    signal: &[f32],
    sample_rate: u32,
    search: F0Search,
) -> StringHarmonicAnalysis {
    let frame = &signal[..signal.len().min(STEADY_FRAME)];
    let f0 = estimate_f0(frame, sample_rate, search);
    let level_dbfs = amplitude_db(rms(frame));
    let mut out = StringHarmonicAnalysis {
        f0,
        harmonics_db_re_max: [f64::NAN; PARTIALS],
        harmonics_db_re_h1: [f64::NAN; PARTIALS],
        strongest_partial: 0,
        h1_dominance_db: f64::NAN,
        centroid_hz: f64::NAN,
        odd_even_db: f64::NAN,
        hnr_db: f64::NAN,
        level_dbfs,
    };
    if !f0.hz.is_finite() || frame.len() < 256 {
        return out;
    }
    let spectrum = Spectrum::of(frame, sample_rate, Window::BlackmanHarris, 2);
    let limit = 16_000f64.min(0.45 * f64::from(sample_rate));
    let mut amplitudes = Vec::new();
    let mut k = 1;
    while k as f64 * f0.hz < limit {
        let hz = k as f64 * f0.hz;
        let reach = (0.003 * hz + 1.5 * spectrum.window_bin_hz).min(0.45 * f0.hz);
        amplitudes.push(spectrum.peak(hz, reach).0);
        k += 1;
    }
    if amplitudes.is_empty() {
        return out;
    }
    let first: Vec<f64> = (0..PARTIALS)
        .map(|i| amplitudes.get(i).copied().unwrap_or(0.0))
        .collect();
    let top = first.iter().copied().fold(0.0, f64::max);
    for i in 0..PARTIALS {
        if i < amplitudes.len() && top > 0.0 {
            out.harmonics_db_re_max[i] = amplitude_db(first[i] / top);
            out.harmonics_db_re_h1[i] = if first[0] > 0.0 {
                amplitude_db(first[i] / first[0])
            } else {
                f64::NAN
            };
        }
    }
    out.strongest_partial =
        1 + (0..PARTIALS).fold(0, |b, i| if first[i] > first[b] { i } else { b });
    let others = first[1..].iter().copied().fold(0.0, f64::max);
    out.h1_dominance_db = if others > 0.0 && first[0] > 0.0 {
        amplitude_db(first[0] / others)
    } else {
        f64::NAN
    };
    let power: f64 = amplitudes.iter().map(|a| a * a).sum();
    if power > 0.0 {
        out.centroid_hz = amplitudes
            .iter()
            .enumerate()
            .map(|(i, a)| (i + 1) as f64 * f0.hz * a * a)
            .sum::<f64>()
            / power;
    }
    let odd: f64 = first.iter().step_by(2).map(|a| a * a).sum();
    let even: f64 = first.iter().skip(1).step_by(2).map(|a| a * a).sum();
    if odd > 0.0 && even > 0.0 {
        out.odd_even_db = power_db(odd / even);
    }
    let split = comb_split(&spectrum, f0.hz, 0.0);
    if split.harmonic_power > 0.0 {
        out.hnr_db = if split.residual_power > 0.0 {
            power_db(split.harmonic_power / split.residual_power).min(-DB_FLOOR)
        } else {
            -DB_FLOOR
        };
    }
    out
}

/// What is left between the partials of a tone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AliasFloorResult {
    pub f0_hz: f64,
    pub inharmonicity_b: f64,
    /// Power outside the comb of notches at `k f0 sqrt(1 + B k^2)`, relative
    /// to the strongest partial, dBc.
    pub inharmonic_floor_db: f64,
    /// Strongest single component outside the notches, dBc.
    pub worst_spur_dbc: f64,
    pub worst_spur_hz: f64,
    /// Share of the spectrum the notches leave to inspect.
    pub analyzed_fraction: f64,
}

/// Comb-notched residual of a steady tone whose partials sit at
/// `k f0 sqrt(1 + B k^2)`. Aliased partials fold to frequencies off that
/// series and count as residual, as does any broadband noise.
pub fn alias_floor(
    signal: &[f32],
    sample_rate: u32,
    f0_hz: f64,
    inharmonicity_b: f64,
) -> AliasFloorResult {
    let frame = &signal[..signal.len().min(STEADY_FRAME)];
    let mut out = AliasFloorResult {
        f0_hz,
        inharmonicity_b,
        inharmonic_floor_db: f64::NAN,
        worst_spur_dbc: f64::NAN,
        worst_spur_hz: f64::NAN,
        analyzed_fraction: 0.0,
    };
    if frame.len() < 256 || !(f0_hz.is_finite() && f0_hz > 0.0) {
        return out;
    }
    let spectrum = Spectrum::of(frame, sample_rate, Window::BlackmanHarris, 2);
    let split = comb_split(&spectrum, f0_hz, inharmonicity_b);
    out.analyzed_fraction = split.analyzed_fraction;
    if split.carrier_power > 0.0 {
        out.inharmonic_floor_db = power_db(split.residual_power / split.carrier_power);
        out.worst_spur_dbc = amplitude_db(split.worst_spur_amplitude / split.carrier_amplitude);
        out.worst_spur_hz = split.worst_spur_hz;
    }
    out
}

/// How the noise between the partials is distributed over the pitch period.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoiseSynchronyAnalysis {
    /// Depth of the once-per-period modulation of the residual's energy,
    /// 0 (stationary hiss) to 1 (one burst per period). NaN when the residual
    /// is more than 60 dB under the signal: there is no noise to time.
    pub synchrony: f64,
    /// Residual power relative to the whole signal, dB.
    pub residual_db: f64,
}

/// Removes the partials of a steady tone in the frequency domain and folds
/// the energy of what remains over the pitch period.
pub fn analyze_noise_synchrony(
    signal: &[f32],
    sample_rate: u32,
    f0_hz: f64,
) -> NoiseSynchronyAnalysis {
    let n = signal.len().min(STEADY_FRAME);
    let mut out = NoiseSynchronyAnalysis {
        synchrony: f64::NAN,
        residual_db: f64::NAN,
    };
    let period = f64::from(sample_rate) / f0_hz;
    if n < 1024 || !(period.is_finite() && period >= 4.0) {
        return out;
    }
    let fft_len = n.next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(fft_len);
    let inverse = planner.plan_fft_inverse(fft_len);
    let mut time = forward.make_input_vec();
    let mut freq = forward.make_output_vec();
    let mut total = 0.0;
    for (i, &x) in signal[..n].iter().enumerate() {
        time[i] = f64::from(x) * Window::BlackmanHarris.weight(i, n);
        total += time[i] * time[i];
    }
    forward
        .process(&mut time, &mut freq)
        .expect("FFT buffers are sized by the plan");
    let shape = Spectrum {
        amplitude: vec![0.0; freq.len()],
        bin_hz: f64::from(sample_rate) / fft_len as f64,
        window_bin_hz: f64::from(sample_rate) / n as f64,
        window: Window::BlackmanHarris,
    };
    let mask = comb_mask(&shape, f0_hz, 0.0);
    let first = (4.0 * shape.window_bin_hz / shape.bin_hz).ceil() as usize;
    for (bin, c) in freq.iter_mut().enumerate() {
        if mask[bin] != 0 || bin < first {
            *c = Complex::new(0.0, 0.0);
        }
    }
    if let Some(last) = freq.last_mut() {
        last.im = 0.0;
    }
    inverse
        .process(&mut freq, &mut time)
        .expect("FFT buffers are sized by the plan");
    let bins = (period.floor() as usize).clamp(4, 16);
    let mut folded = vec![0.0; bins];
    let mut residual = 0.0;
    for (i, &r) in time[..n].iter().enumerate() {
        let r = r / fft_len as f64;
        let phase = (i as f64 / period).fract();
        folded[((phase * bins as f64) as usize).min(bins - 1)] += r * r;
        residual += r * r;
    }
    if total <= 0.0 {
        return out;
    }
    out.residual_db = power_db(residual / total);
    // That far down there is no bow noise to time, only the skirts of the
    // partials, and those are periodic by construction.
    if residual > 0.0 && out.residual_db > -60.0 {
        let (mut re, mut im) = (0.0, 0.0);
        for (b, e) in folded.iter().enumerate() {
            let angle = TAU * b as f64 / bins as f64;
            re += e * angle.cos();
            im += e * angle.sin();
        }
        out.synchrony = (re.hypot(im) / residual).clamp(0.0, 1.0);
    }
    out
}

// ---------------------------------------------------------------------------
// Onsets
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnsetConfig {
    /// Where the tone is taken to be steady, seconds from the onset.
    pub sustain_window_s: (f64, f64),
    /// Autocorrelation at the pitch period that counts as locked.
    pub lock_clarity: f64,
    /// Span whose peak is compared with the sustain.
    pub attack_window_ms: f64,
    /// Level relative to the sustain under which the tone has not begun, dB.
    pub dead_threshold_db: f64,
    pub envelope_ms: f64,
}

impl Default for OnsetConfig {
    fn default() -> Self {
        Self {
            sustain_window_s: (0.6, 0.95),
            lock_clarity: 0.92,
            attack_window_ms: 200.0,
            dead_threshold_db: -20.0,
            envelope_ms: 5.0,
        }
    }
}

/// How a bowed note starts. Times are milliseconds from the first sample,
/// which is the note onset; a time that never comes is NaN.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnsetAndSlipAnalysis {
    /// Silence or near-silence before the envelope first passes
    /// `dead_threshold_db` under the sustain level.
    pub dead_time_ms: f64,
    /// Envelope first at half the sustain level.
    pub t50_ms: f64,
    /// Envelope first at 90% of the sustain level.
    pub t90_ms: f64,
    /// First of two consecutive windows whose autocorrelation at the pitch
    /// period exceeds `lock_clarity`.
    pub helmholtz_lock_ms: f64,
    /// Sounding but not yet periodic: lock time less dead time, never negative.
    pub pre_helmholtz_ms: f64,
    /// Peak of the first `attack_window_ms` over the sustain level, dB.
    pub attack_peak_vs_sustain_db: f64,
    pub sustain_dbfs: f64,
}

/// `signal` starts at the note onset and `f0_hz` is the pitch it settles on.
pub fn analyze_onset(
    signal: &[f32],
    sample_rate: u32,
    f0_hz: f64,
    config: &OnsetConfig,
) -> OnsetAndSlipAnalysis {
    let sustain = rms(span(
        signal,
        sample_rate,
        config.sustain_window_s.0,
        config.sustain_window_s.1,
    ));
    let chunk = frames(sample_rate, config.envelope_ms / 1000.0).max(1);
    let envelope = rms_envelope(signal, chunk);
    let first_above = |level: f64| -> f64 {
        if sustain <= 0.0 {
            return f64::NAN;
        }
        envelope
            .iter()
            .position(|&e| e > level)
            .map_or(f64::NAN, |i| i as f64 * config.envelope_ms)
    };
    let dead_time_ms = first_above(sustain * 10f64.powf(config.dead_threshold_db / 20.0));
    let attack_chunks = (config.attack_window_ms / config.envelope_ms).ceil() as usize;
    let peak = envelope
        .iter()
        .take(attack_chunks.max(1))
        .copied()
        .fold(0.0, f64::max);

    let period = f64::from(sample_rate) / f0_hz;
    let mut helmholtz_lock_ms = f64::NAN;
    if period.is_finite() && period >= 2.0 {
        let window = frames(sample_rate, 0.02).max((4.0 * period).ceil() as usize);
        let hop = frames(sample_rate, 0.0025).max(1);
        let (lo, hi) = (
            (period * 0.97).floor() as usize,
            (period * 1.03).ceil() as usize,
        );
        let end = frames(sample_rate, config.sustain_window_s.1).min(signal.len());
        let (mut start, mut run) = (0, 0);
        while start + window + hi <= end {
            let (_, clarity) = periodicity(&signal[start..start + window + hi], lo.max(1), hi);
            run = if clarity > config.lock_clarity {
                run + 1
            } else {
                0
            };
            if run == 2 {
                helmholtz_lock_ms = (start - hop) as f64 * 1000.0 / f64::from(sample_rate);
                break;
            }
            start += hop;
        }
    }
    OnsetAndSlipAnalysis {
        dead_time_ms,
        t50_ms: first_above(0.5 * sustain),
        t90_ms: first_above(0.9 * sustain),
        helmholtz_lock_ms,
        pre_helmholtz_ms: if helmholtz_lock_ms.is_nan() {
            f64::NAN
        } else {
            (helmholtz_lock_ms - dead_time_ms).max(0.0)
        },
        attack_peak_vs_sustain_db: if sustain > 0.0 {
            amplitude_db(peak / sustain)
        } else {
            f64::NAN
        },
        sustain_dbfs: amplitude_db(sustain),
    }
}

/// How alike repeated attacks of the same note are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AttackRepeatability {
    pub strikes: usize,
    /// Pearson correlation of the envelopes (20 ms RMS every 5 ms: long enough
    /// to hold a few periods, so that it is the shape of the stroke that is
    /// compared and not where in its period each strike began), over all pairs.
    pub mean_envelope_correlation: f64,
    pub min_envelope_correlation: f64,
    pub max_envelope_correlation: f64,
    /// Mean over pairs of the power of the sample-by-sample difference
    /// relative to the mean power of the pair, dB. Identical strikes read the
    /// floor; unrelated ones about +3 dB.
    pub waveform_null_db: f64,
}

/// Compares the first `window_ms` of strikes that each start at their onset.
pub fn attack_repeatability(
    strikes: &[&[f32]],
    sample_rate: u32,
    window_ms: f64,
) -> AttackRepeatability {
    let mut out = AttackRepeatability {
        strikes: strikes.len(),
        mean_envelope_correlation: f64::NAN,
        min_envelope_correlation: f64::NAN,
        max_envelope_correlation: f64::NAN,
        waveform_null_db: f64::NAN,
    };
    let length = strikes
        .iter()
        .map(|s| s.len())
        .min()
        .unwrap_or(0)
        .min(frames(sample_rate, window_ms / 1000.0));
    let hop = frames(sample_rate, 0.005).max(1);
    let span = 4 * hop;
    if strikes.len() < 2 || length < 2 * span {
        return out;
    }
    let envelopes: Vec<Vec<f64>> = strikes
        .iter()
        .map(|s| s[..length].windows(span).step_by(hop).map(rms).collect())
        .collect();
    let (mut correlations, mut nulls) = (Vec::new(), Vec::new());
    for a in 0..strikes.len() {
        for b in a + 1..strikes.len() {
            let (ea, eb) = (&envelopes[a], &envelopes[b]);
            let (ma, _) = mean_sd(ea);
            let (mb, _) = mean_sd(eb);
            let num: f64 = ea.iter().zip(eb).map(|(x, y)| (x - ma) * (y - mb)).sum();
            let da: f64 = ea.iter().map(|x| (x - ma).powi(2)).sum();
            let db: f64 = eb.iter().map(|y| (y - mb).powi(2)).sum();
            if da > 0.0 && db > 0.0 {
                correlations.push(num / (da * db).sqrt());
            }
            let (mut diff, mut power) = (0.0, 0.0);
            for (&x, &y) in strikes[a][..length].iter().zip(&strikes[b][..length]) {
                let (x, y) = (f64::from(x), f64::from(y));
                diff += (x - y) * (x - y);
                power += 0.5 * (x * x + y * y);
            }
            if power > 0.0 {
                nulls.push(power_db(diff / power));
            }
        }
    }
    if !correlations.is_empty() {
        out.mean_envelope_correlation = mean_sd(&correlations).0;
        out.min_envelope_correlation = correlations.iter().copied().fold(f64::INFINITY, f64::min);
        out.max_envelope_correlation = correlations
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
    }
    if !nulls.is_empty() {
        out.waveform_null_db = mean_sd(&nulls).0;
    }
    out
}

// ---------------------------------------------------------------------------
// Vibrato
// ---------------------------------------------------------------------------

/// Partials whose amplitude modulation is tracked: 2..=10.
pub const SHIMMER_PARTIALS: usize = 9;

/// Pitch vibrato and the amplitude modulation it draws out of each partial.
/// A string through a resonant body turns one pitch modulation into a
/// different level swing, at a different phase, on every partial; a flat
/// filter with a gain LFO moves them all together.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VibratoShimmerAnalysis {
    pub rate_hz: f64,
    /// Peak-to-peak pitch excursion, cents (2nd to 98th percentile).
    pub extent_cents_pp: f64,
    /// Peak-to-peak level swing of partials 2..=10, dB (5th to 95th
    /// percentile). NaN for a partial too weak to track.
    pub partial_swing_db: [f64; SHIMMER_PARTIALS],
    /// Mean of the tracked swings.
    pub mean_swing_db: f64,
    /// Standard deviation of the tracked swings across partials.
    pub am_depth_sd_db: f64,
    /// Circular standard deviation, across partials, of the phase of each
    /// partial's level modulation at the vibrato rate, weighted by its depth;
    /// degrees, at most 180.
    pub am_phase_dispersion_deg: f64,
    pub partials_tracked: usize,
}

/// Tracks pitch and partials 1..=10 over the steady, vibrated part of a tone.
pub fn analyze_vibrato(signal: &[f32], sample_rate: u32, f0_hz: f64) -> VibratoShimmerAnalysis {
    let mut out = VibratoShimmerAnalysis {
        rate_hz: f64::NAN,
        extent_cents_pp: f64::NAN,
        partial_swing_db: [f64::NAN; SHIMMER_PARTIALS],
        mean_swing_db: f64::NAN,
        am_depth_sd_db: f64::NAN,
        am_phase_dispersion_deg: f64::NAN,
        partials_tracked: 0,
    };
    let sr = f64::from(sample_rate);
    let period = sr / f0_hz;
    if !(period.is_finite() && period >= 4.0) {
        return out;
    }
    let (lo, hi) = (
        (period * 0.96).floor() as usize,
        (period * 1.04).ceil() as usize,
    );
    let frame_len = frames(sample_rate, 0.0427).max((6.0 * period).ceil() as usize);
    let hop = frames(sample_rate, 0.01).max(1);
    if signal.len() < frame_len + hi + 16 * hop {
        return out;
    }
    let (mut pitch, mut levels) = (Vec::new(), vec![Vec::new(); SHIMMER_PARTIALS + 1]);
    let mut clarities = Vec::new();
    let mut start = 0;
    while start + frame_len + hi <= signal.len() {
        let (lag, clarity) = periodicity(&signal[start..start + frame_len + hi], lo, hi);
        clarities.push(clarity);
        let f = sr / lag;
        pitch.push(cents(f / f0_hz));
        let spectrum = Spectrum::of(
            &signal[start..start + frame_len],
            sample_rate,
            Window::Hann,
            4,
        );
        for (k, track) in levels.iter_mut().enumerate() {
            let hz = (k + 1) as f64 * f;
            let reach = spectrum.window_bin_hz.min(0.45 * f);
            track.push(if hz + reach < spectrum.nyquist() {
                amplitude_db(spectrum.peak(hz, reach).0)
            } else {
                f64::NAN
            });
        }
        start += hop;
    }
    // Without a pitch there is no vibrato to follow.
    if pitch.iter().any(|c| !c.is_finite()) || percentile(&sorted(&clarities), 0.5) < 0.8 {
        return out;
    }
    let ordered = sorted(&pitch);
    out.extent_cents_pp = percentile(&ordered, 0.98) - percentile(&ordered, 0.02);

    // Component of a track at `hz`, as (amplitude, phase), Hann weighted.
    let hop_s = hop as f64 / sr;
    let count = pitch.len();
    let component = |track: &[f64], hz: f64| -> (f64, f64) {
        let mean = track.iter().sum::<f64>() / count as f64;
        let (mut re, mut im, mut gain) = (0.0, 0.0, 0.0);
        for (j, v) in track.iter().enumerate() {
            let w = Window::Hann.weight(j, count);
            let angle = TAU * hz * j as f64 * hop_s;
            re += w * (v - mean) * angle.cos();
            im -= w * (v - mean) * angle.sin();
            gain += w;
        }
        (2.0 * re.hypot(im) / gain, im.atan2(re))
    };
    let (mut rate, mut strongest) = (f64::NAN, 0.0);
    let mut hz = 2.0;
    while hz <= 12.0 {
        let (amp, _) = component(&pitch, hz);
        if amp > strongest {
            (rate, strongest) = (hz, amp);
        }
        hz += 0.05;
    }
    // Less than a cent of wobble is not vibrato.
    if strongest < 1.0 {
        return out;
    }
    out.rate_hz = rate;
    let (_, pitch_phase) = component(&pitch, rate);

    let means: Vec<f64> = levels.iter().map(|t| mean_sd(t).0).collect();
    let top = means
        .iter()
        .copied()
        .filter(|m| m.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let (mut swings, mut re, mut im, mut weight) = (Vec::new(), 0.0, 0.0, 0.0);
    for k in 1..=SHIMMER_PARTIALS {
        let track = &levels[k];
        // A partial far under the strongest one is neither stable nor heard.
        if !means[k].is_finite() || means[k] < top - 30.0 {
            continue;
        }
        let ordered = sorted(track);
        let swing = percentile(&ordered, 0.95) - percentile(&ordered, 0.05);
        out.partial_swing_db[k - 1] = swing;
        swings.push(swing);
        let (depth, phase) = component(track, rate);
        re += depth * (phase - pitch_phase).cos();
        im += depth * (phase - pitch_phase).sin();
        weight += depth;
    }
    out.partials_tracked = swings.len();
    if swings.len() >= 3 {
        (out.mean_swing_db, out.am_depth_sd_db) = mean_sd(&swings);
        if weight > 0.0 {
            let resultant = (re.hypot(im) / weight).clamp(1e-9, 1.0);
            out.am_phase_dispersion_deg = (-2.0 * resultant.ln()).sqrt().to_degrees().min(180.0);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Decay
// ---------------------------------------------------------------------------

/// Decay of one band of a freely ringing tone. Each time is a reverberation
/// time: seconds to fall 60 dB at the fitted rate. NaN where the band never
/// falls far enough to fit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandDecay {
    /// From the slope between -5 and -25 dB under the peak.
    pub t20_s: f64,
    /// From the slope between -5 and -35 dB under the peak.
    pub t30_s: f64,
    /// The widest fit available: `t30_s`, else `t20_s`, else the slope of
    /// whatever decay the signal holds (infinite when the band does not fall).
    pub t60_s: f64,
    /// Lowest level reached after the peak, dB relative to it.
    pub reached_db: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecayConfig {
    /// Centre of the low octave band.
    pub low_band_hz: f64,
    /// Centre of the high octave band.
    pub high_band_hz: f64,
}

impl Default for DecayConfig {
    fn default() -> Self {
        Self {
            low_band_hz: 250.0,
            high_band_hz: 4000.0,
        }
    }
}

/// Decay of a plucked or released tone overall and in two octave bands. A
/// real string loses its upper partials first, so `tilt_ratio` is well under 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecayTiltAnalysis {
    pub overall: BandDecay,
    pub low: BandDecay,
    pub high: BandDecay,
    /// `high.t60_s / low.t60_s`.
    pub tilt_ratio: f64,
}

/// Short-time transform with a Hann window, one frame at a time.
struct Stft {
    window: Vec<f64>,
    fft: std::sync::Arc<dyn realfft::RealToComplex<f64>>,
    input: Vec<f64>,
    output: Vec<Complex<f64>>,
    bin_hz: f64,
}

impl Stft {
    fn new(window_len: usize, sample_rate: u32) -> Self {
        let fft_len = window_len.next_power_of_two();
        let fft = RealFftPlanner::<f64>::new().plan_fft_forward(fft_len);
        Self {
            window: (0..window_len)
                .map(|i| Window::Hann.weight(i, window_len))
                .collect(),
            input: fft.make_input_vec(),
            output: fft.make_output_vec(),
            fft,
            bin_hz: f64::from(sample_rate) / fft_len as f64,
        }
    }

    fn frame(&mut self, samples: &[f32]) -> &[Complex<f64>] {
        self.input.fill(0.0);
        for ((slot, &x), w) in self.input.iter_mut().zip(samples).zip(&self.window) {
            *slot = f64::from(x) * w;
        }
        self.fft
            .process(&mut self.input, &mut self.output)
            .expect("FFT buffers are sized by the plan");
        &self.output
    }

    fn bins(&self, low_hz: f64, high_hz: f64) -> std::ops::Range<usize> {
        let last = self.output.len();
        let lo = ((low_hz / self.bin_hz).ceil() as usize).min(last);
        let hi = ((high_hz / self.bin_hz).floor() as usize + 1).clamp(lo, last);
        lo..hi
    }
}

fn band_decay(power: &[f64], hop_s: f64) -> BandDecay {
    let mut out = BandDecay {
        t20_s: f64::NAN,
        t30_s: f64::NAN,
        t60_s: f64::NAN,
        reached_db: f64::NAN,
    };
    let Some(peak) = (0..power.len()).reduce(|b, i| if power[i] > power[b] { i } else { b }) else {
        return out;
    };
    // Nothing in the band at all.
    if power[peak] <= 1e-18 {
        return out;
    }
    let levels: Vec<(f64, f64)> = power[peak..]
        .iter()
        .enumerate()
        .map(|(i, &p)| (i as f64 * hop_s, power_db(p / power[peak])))
        .collect();
    out.reached_db = levels.iter().map(|l| l.1).fold(0.0, f64::min);
    let from = levels.iter().position(|l| l.1 <= -5.0);
    let fit = |to_db: f64| -> f64 {
        let Some(from) = from else { return f64::NAN };
        let Some(len) = levels[from..].iter().position(|l| l.1 < to_db) else {
            return f64::NAN;
        };
        // A band that crosses the span in a hop or two is timed by the frames
        // either side of it: no faster than the window lets it be seen.
        let span = if len < 3 {
            &levels[from.saturating_sub(1)..=from + len]
        } else {
            &levels[from..from + len]
        };
        let rate = slope(span);
        if rate < 0.0 { -60.0 / rate } else { f64::NAN }
    };
    out.t20_s = fit(-25.0);
    out.t30_s = fit(-35.0);
    out.t60_s = if out.t30_s.is_finite() {
        out.t30_s
    } else if out.t20_s.is_finite() {
        out.t20_s
    } else {
        // The tone outlasts the render: take the rate of what there is.
        let tail = &levels[from.unwrap_or(levels.len().min(2))..];
        let rate = slope(tail);
        if rate.is_nan() {
            f64::NAN
        } else if rate < -1e-3 {
            -60.0 / rate
        } else {
            f64::INFINITY
        }
    };
    out
}

/// `signal` starts at the pluck (or release) and holds the free decay.
pub fn analyze_decay(signal: &[f32], sample_rate: u32, config: &DecayConfig) -> DecayTiltAnalysis {
    let window_len = frames(sample_rate, 0.0213).max(64);
    let hop = (window_len / 4).max(1);
    let mut stft = Stft::new(window_len, sample_rate);
    let nyquist = 0.5 * f64::from(sample_rate);
    let octave = |centre: f64| (centre / 2f64.sqrt(), (centre * 2f64.sqrt()).min(nyquist));
    let bands = [
        (30.0, nyquist),
        octave(config.low_band_hz),
        octave(config.high_band_hz),
    ];
    let ranges = bands.map(|(lo, hi)| stft.bins(lo, hi));
    let mut power: [Vec<f64>; 3] = Default::default();
    let mut start = 0;
    while start + window_len <= signal.len() {
        let spectrum = stft.frame(&signal[start..start + window_len]);
        for (track, range) in power.iter_mut().zip(&ranges) {
            track.push(spectrum[range.clone()].iter().map(|c| c.norm_sqr()).sum());
        }
        start += hop;
    }
    let hop_s = hop as f64 / f64::from(sample_rate);
    // A band 90 dB under the whole tone holds the skirts of the other bands'
    // partials, not a decay of its own.
    let loudest = power[0].iter().copied().fold(0.0, f64::max);
    for track in &mut power[1..] {
        if track.iter().all(|&p| p <= 1e-9 * loudest) {
            track.clear();
        }
    }
    let [overall, low, high] = power.map(|track| band_decay(&track, hop_s));
    DecayTiltAnalysis {
        overall,
        low,
        high,
        tilt_ratio: high.t60_s / low.t60_s,
    }
}

// ---------------------------------------------------------------------------
// Stereo image of the dry instrument
// ---------------------------------------------------------------------------

/// Inter-channel relations of a dry stereo render. An instrument is small
/// next to its low wavelengths and radiates them alike in all directions,
/// while above a kilohertz or so each direction hears a different mix of
/// modes: low coherence near 1, high correlation well under 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DirectionalWidthAnalysis {
    /// Mean coherence magnitude under 300 Hz (insensitive to delay).
    pub low_coherence: f64,
    /// Zero-lag correlation of the 1.5-6 kHz band.
    pub high_correlation: f64,
    /// Mean coherence magnitude of the 1.5-6 kHz band.
    pub high_coherence: f64,
}

pub fn analyze_directional_width(
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
) -> DirectionalWidthAnalysis {
    let mut out = DirectionalWidthAnalysis {
        low_coherence: f64::NAN,
        high_correlation: f64::NAN,
        high_coherence: f64::NAN,
    };
    let window_len = frames(sample_rate, 0.0427).max(64);
    let hop = (window_len / 4).max(1);
    let n = left.len().min(right.len());
    if n < window_len + 8 * hop {
        return out;
    }
    let mut stft = Stft::new(window_len, sample_rate);
    let bins = stft.output.len();
    let mut ll = vec![0.0; bins];
    let mut rr = vec![0.0; bins];
    let mut lr = vec![Complex::new(0.0, 0.0); bins];
    let mut held = vec![Complex::new(0.0, 0.0); bins];
    let mut start = 0;
    while start + window_len <= n {
        held.copy_from_slice(stft.frame(&left[start..start + window_len]));
        let r = stft.frame(&right[start..start + window_len]);
        for bin in 0..bins {
            ll[bin] += held[bin].norm_sqr();
            rr[bin] += r[bin].norm_sqr();
            lr[bin] += held[bin] * r[bin].conj();
        }
        start += hop;
    }
    let band = |low_hz: f64, high_hz: f64| -> (f64, f64) {
        let range = stft.bins(low_hz, high_hz);
        let (mut cross_mag, mut cross_re, mut geo, mut pl, mut pr) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for bin in range {
            cross_mag += lr[bin].norm();
            cross_re += lr[bin].re;
            geo += (ll[bin] * rr[bin]).sqrt();
            pl += ll[bin];
            pr += rr[bin];
        }
        if geo > 0.0 && pl > 0.0 && pr > 0.0 {
            (cross_mag / geo, cross_re / (pl * pr).sqrt())
        } else {
            (f64::NAN, f64::NAN)
        }
    };
    (out.low_coherence, _) = band(40.0, 300.0);
    (out.high_coherence, out.high_correlation) = band(1500.0, 6000.0);
    out
}

// ---------------------------------------------------------------------------
// Note transitions
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransitionConfig {
    /// Distance from the new pitch that counts as arrived, cents.
    pub tolerance_cents: f64,
    /// Autocorrelation a window needs to count as pitched.
    pub clarity: f64,
    /// How long after the transition to look, ms.
    pub search_ms: f64,
}

impl Default for TransitionConfig {
    fn default() -> Self {
        Self {
            tolerance_cents: 10.0,
            clarity: 0.9,
            search_ms: 300.0,
        }
    }
}

/// What happens when one note gives way to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransitionIntegrityAnalysis {
    /// Start of the first analysis window after the transition from which the
    /// pitch stays within tolerance of the new note, ms. An instant change
    /// reads 0; NaN if the pitch never settles.
    pub pitch_settle_ms: f64,
    /// Time spent clearly pitched yet between the two notes, ms: a glide
    /// nobody asked for.
    pub intermediate_pitch_ms: f64,
    /// Lowest 5 ms level in the search span relative to the level before the
    /// transition, dB (negative is a dip).
    pub amplitude_dip_db: f64,
    /// Highest 5 ms level in the search span relative to the level before, dB.
    pub amplitude_overshoot_db: f64,
}

/// `signal` holds a note at `from_hz` that changes to `to_hz` at
/// `transition_at_s`. For a re-bowed note the two pitches are equal and only
/// the amplitude fields carry information.
pub fn analyze_transition(
    signal: &[f32],
    sample_rate: u32,
    transition_at_s: f64,
    from_hz: f64,
    to_hz: f64,
    config: &TransitionConfig,
) -> TransitionIntegrityAnalysis {
    let mut out = TransitionIntegrityAnalysis {
        pitch_settle_ms: f64::NAN,
        intermediate_pitch_ms: f64::NAN,
        amplitude_dip_db: f64::NAN,
        amplitude_overshoot_db: f64::NAN,
    };
    let sr = f64::from(sample_rate);
    let at = frames(sample_rate, transition_at_s);
    let search = frames(sample_rate, config.search_ms / 1000.0);
    if at >= signal.len() {
        return out;
    }
    let before = rms(span(
        signal,
        sample_rate,
        (transition_at_s - 0.2).max(0.0),
        transition_at_s - 0.01,
    ));
    let chunk = frames(sample_rate, 0.005).max(1);
    let after = rms_envelope(&signal[at..(at + search).min(signal.len())], chunk);
    if before > 0.0 && !after.is_empty() {
        out.amplitude_dip_db =
            amplitude_db(after.iter().copied().fold(f64::INFINITY, f64::min) / before);
        out.amplitude_overshoot_db =
            amplitude_db(after.iter().copied().fold(0.0, f64::max) / before);
    }

    let (low_hz, high_hz) = (from_hz.min(to_hz), from_hz.max(to_hz));
    if !(low_hz > 0.0 && high_hz.is_finite()) {
        return out;
    }
    // Wide enough to follow the pitch from 60 cents outside one note to 60
    // cents outside the other.
    let reach = 2f64.powf(60.0 / 1200.0);
    let lo = ((sr / (high_hz * reach)).floor() as usize).max(1);
    let hi = (sr / (low_hz / reach)).ceil() as usize;
    let window = frames(sample_rate, 0.01).max((6.0 * sr / low_hz).ceil() as usize);
    let hop = frames(sample_rate, 0.001).max(1);
    let hop_ms = hop as f64 * 1000.0 / sr;
    let hold = (5.0 / hop_ms).ceil() as usize;
    let moving = cents(high_hz / low_hz) > 2.0 * config.tolerance_cents;
    let (mut run, mut intermediate, mut index) = (0usize, 0usize, 0usize);
    let mut start = at;
    while start + window + hi <= signal.len() && start <= at + search {
        let (lag, clarity) = periodicity(&signal[start..start + window + hi], lo, hi);
        let offset = cents(sr / lag / to_hz);
        let arrived = clarity >= config.clarity && offset.abs() <= config.tolerance_cents;
        if arrived {
            run += 1;
            if run == hold {
                out.pitch_settle_ms = (index + 1 - hold) as f64 * hop_ms;
                break;
            }
        } else {
            run = 0;
            let from_offset = cents(sr / lag / from_hz);
            let between = offset.signum() != from_offset.signum()
                && offset.abs() > config.tolerance_cents
                && from_offset.abs() > config.tolerance_cents;
            if moving && clarity >= config.clarity && between {
                intermediate += 1;
            }
        }
        index += 1;
        start += hop;
    }
    out.intermediate_pitch_ms = intermediate as f64 * hop_ms;
    out
}

// ---------------------------------------------------------------------------
// Sympathetic ring and control response
// ---------------------------------------------------------------------------

/// What rings on after the bow stops. With the bow lifted from a note that
/// an open string shares a partial with, that string keeps sounding; a stopped
/// note with no open partner is damped by the finger.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SympatheticContrastAnalysis {
    /// Level 150-350 ms after the stop relative to the peak before it, for
    /// the note with an open-string partner, dB.
    pub open_ring_db: f64,
    /// The same for the note without one.
    pub stopped_ring_db: f64,
    /// `open_ring_db - stopped_ring_db`.
    pub contrast_db: f64,
}

/// Both signals hold a bowed note whose bow stops at `mute_at_s`.
pub fn analyze_sympathetic_contrast(
    open: &[f32],
    stopped: &[f32],
    sample_rate: u32,
    mute_at_s: f64,
) -> SympatheticContrastAnalysis {
    let ring = |signal: &[f32]| -> f64 {
        let chunk = frames(sample_rate, 0.01).max(1);
        let peak = rms_envelope(span(signal, sample_rate, 0.0, mute_at_s), chunk)
            .into_iter()
            .fold(0.0, f64::max);
        let tail = rms(span(
            signal,
            sample_rate,
            mute_at_s + 0.15,
            mute_at_s + 0.35,
        ));
        if peak > 0.0 {
            amplitude_db(tail / peak)
        } else {
            f64::NAN
        }
    };
    let (open_ring_db, stopped_ring_db) = (ring(open), ring(stopped));
    SympatheticContrastAnalysis {
        open_ring_db,
        stopped_ring_db,
        contrast_db: open_ring_db - stopped_ring_db,
    }
}

/// How the steady tone answers one control taken from its low to its high end.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlResponseAnalysis {
    /// Level at the high setting over the low one, dB.
    pub level_span_db: f64,
    /// Harmonic centroid at the high setting over the low one.
    pub centroid_ratio: f64,
}

pub fn analyze_control_response(
    low: &[f32],
    high: &[f32],
    sample_rate: u32,
) -> ControlResponseAnalysis {
    let (rms_low, rms_high) = (rms(low), rms(high));
    let centroid = |s: &[f32]| analyze_harmonics(s, sample_rate, F0Search::default()).centroid_hz;
    ControlResponseAnalysis {
        level_span_db: if rms_low > 0.0 {
            amplitude_db(rms_high / rms_low)
        } else {
            f64::NAN
        },
        centroid_ratio: centroid(high) / centroid(low),
    }
}

// ---------------------------------------------------------------------------
// Bow regimes and map scanners
// ---------------------------------------------------------------------------

/// One point of a bowing sweep, in whatever units the model under test takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BowSweepPoint {
    /// Bow-bridge distance as a fraction of the string length (beta).
    pub bow_position: f64,
    pub bow_force: f64,
    pub bow_speed: f64,
    /// Bow acceleration from rest; zero where the sweep is steady state.
    pub bow_accel: f64,
}

/// What the string does under the bow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BowRegime {
    /// Nothing, or nothing above the floor.
    Silent,
    /// One slip per period at the string's own pitch.
    Helmholtz,
    /// Periodic at or above the pitch with more than one slip per period.
    MultipleSlip,
    /// Periodic well below the pitch: period doubling or anomalous low frequency.
    Subharmonic,
    /// Not periodic.
    Raucous,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegimeClassifier {
    pub sample_rate: u32,
    /// Pitch of the string, Hz.
    pub f0_hz: f64,
    /// RMS under which the signal is silent, in the signal's own units.
    pub silence_rms: f64,
    /// Autocorrelation that counts as periodic.
    pub clarity: f64,
    /// Fraction either side of the pitch period that still counts as the pitch
    /// (heavy bowing flattens it).
    pub pitch_tolerance: f64,
    /// Count flybacks per period to tell Helmholtz from multiple slip. Only
    /// meaningful on a bridge-force (or string velocity) waveform.
    pub count_slips: bool,
}

impl RegimeClassifier {
    /// A classifier for bridge-force waveforms.
    pub fn bridge_force(sample_rate: u32, f0_hz: f64, silence_rms: f64) -> Self {
        Self {
            sample_rate,
            f0_hz,
            silence_rms,
            clarity: 0.9,
            pitch_tolerance: 0.07,
            count_slips: true,
        }
    }

    /// A classifier for radiated audio, where the slip count is not observable.
    pub fn audio(sample_rate: u32, f0_hz: f64, silence_rms: f64) -> Self {
        Self {
            count_slips: false,
            ..Self::bridge_force(sample_rate, f0_hz, silence_rms)
        }
    }

    fn period(&self) -> f64 {
        f64::from(self.sample_rate) / self.f0_hz
    }

    /// Classifies a steady stretch of signal.
    pub fn classify(&self, steady: &[f32]) -> RegimeObservation {
        let period = self.period();
        let level = rms(steady);
        let mut out = RegimeObservation {
            regime: BowRegime::Silent,
            rms: level,
            clarity: 0.0,
            period_ratio: f64::NAN,
            slips_per_period: f64::NAN,
        };
        let audible = level.is_finite() && level > self.silence_rms;
        if !audible || !(period.is_finite() && period >= 2.0) {
            return out;
        }
        let frame = &steady[..steady.len().min((16.0 * period).ceil() as usize)];
        let max_lag = ((3.6 * period).ceil() as usize).min(frame.len() / 2);
        let values = nsdf(frame, max_lag);
        let peaks = key_maxima(&values, (0.35 * period) as usize, max_lag);
        let best = peaks.iter().map(|&p| values[p]).fold(0.0, f64::max);
        out.clarity = best;
        out.regime = BowRegime::Raucous;
        if best < self.clarity {
            return out;
        }
        let Some(&first) = peaks.iter().find(|&&p| values[p] >= 0.92 * best) else {
            return out;
        };
        out.period_ratio = refine_peak(&values, first).0 / period;
        out.regime = if out.period_ratio > 1.0 + self.pitch_tolerance {
            BowRegime::Subharmonic
        } else if out.period_ratio < 1.0 - self.pitch_tolerance {
            BowRegime::MultipleSlip
        } else if self.count_slips {
            let slips = slip_events(frame, period).len();
            out.slips_per_period = slips as f64 * period * out.period_ratio / frame.len() as f64;
            if out.slips_per_period > 1.4 {
                BowRegime::MultipleSlip
            } else {
                BowRegime::Helmholtz
            }
        } else {
            BowRegime::Helmholtz
        };
        out
    }
}

/// Classification of one sweep point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegimeObservation {
    pub regime: BowRegime,
    pub rms: f64,
    /// Best autocorrelation found between 0.35 and 3.6 pitch periods.
    pub clarity: f64,
    /// Period found over the pitch period; NaN when not periodic.
    pub period_ratio: f64,
    /// Flybacks per period; NaN unless slips were counted.
    pub slips_per_period: f64,
}

/// Sample indices of the flybacks of a sawtooth-like waveform: the largest
/// steps in its dominant flyback direction, at least 40% as large as any
/// within a period either side. A step is taken across a twentieth of a
/// period, so the ripple that rides on a bowed string's sawtooth (whose own
/// steps are small but just as abrupt) does not count.
fn slip_events(signal: &[f32], period: f64) -> Vec<usize> {
    let stride = ((period / 20.0).round() as usize).max(1);
    if signal.len() < 4 * stride {
        return Vec::new();
    }
    let steps: Vec<f64> = signal
        .iter()
        .zip(&signal[stride..])
        .map(|(&a, &b)| f64::from(b) - f64::from(a))
        .collect();
    let tail = &steps[steps.len() / 2..];
    let rise = tail.iter().copied().fold(0.0, f64::max);
    let fall = tail.iter().copied().fold(0.0, |m: f64, s| m.max(-s));
    let sign = if rise >= fall { 1.0 } else { -1.0 };
    let steep: Vec<f64> = steps.iter().map(|s| (sign * s).max(0.0)).collect();
    let global = steep.iter().copied().fold(0.0, f64::max);
    if global <= 0.0 {
        return Vec::new();
    }
    let reach = period.ceil() as usize;
    let merge = (period / 6.0).ceil() as usize;
    // Sliding maximum over a period either side, by monotonic queue.
    let mut local = vec![0.0; steep.len()];
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    let mut next = 0;
    for (i, slot) in local.iter_mut().enumerate() {
        while next < steep.len() && next <= i + reach {
            while queue.back().is_some_and(|&b| steep[b] <= steep[next]) {
                queue.pop_back();
            }
            queue.push_back(next);
            next += 1;
        }
        while queue.front().is_some_and(|&f| f + reach < i) {
            queue.pop_front();
        }
        *slot = queue.front().map_or(0.0, |&f| steep[f]);
    }
    let mut events: Vec<usize> = Vec::new();
    for i in 0..steep.len() {
        if steep[i] < 0.4 * local[i] || steep[i] < 0.05 * global {
            continue;
        }
        let lo = i.saturating_sub(merge);
        let hi = (i + merge).min(steep.len() - 1);
        let is_peak = (lo..=hi).all(|j| steep[j] < steep[i] || (steep[j] == steep[i] && j >= i));
        if is_peak {
            events.push(i);
        }
    }
    events
}

/// Runs `job` for every index on a bounded pool and returns results in order.
fn parallel_map<T: Send>(count: usize, job: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(16)
        .min(count.max(1));
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<T>>> = Mutex::new((0..count).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    let value = job(index);
                    results
                        .lock()
                        .expect("no worker panics while holding the lock")[index] = Some(value);
                }
            });
        }
    });
    results
        .into_inner()
        .expect("no worker panics while holding the lock")
        .into_iter()
        .map(|slot| slot.expect("every index was claimed by a worker"))
        .collect()
}

/// Steady-state map over bow position and bow force at one bow speed.
#[derive(Clone, Debug, PartialEq)]
pub struct SchellengScanner {
    /// Bow positions (beta), ascending.
    pub bow_positions: Vec<f64>,
    /// Bow forces, ascending.
    pub bow_forces: Vec<f64>,
    pub bow_speed: f64,
    /// Time the render is given to settle before it is classified, seconds.
    pub settle_s: f64,
    pub classifier: RegimeClassifier,
}

impl SchellengScanner {
    /// Renders every grid point with `render` (each call starts from rest and
    /// returns the waveform to classify) and classifies what follows
    /// `settle_s`.
    pub fn scan(&self, render: impl Fn(BowSweepPoint) -> Vec<f32> + Sync) -> SchellengMap {
        let forces = self.bow_forces.len();
        let settle = frames(self.classifier.sample_rate, self.settle_s);
        let cells = parallel_map(self.bow_positions.len() * forces, |index| {
            let signal = render(BowSweepPoint {
                bow_position: self.bow_positions[index / forces],
                bow_force: self.bow_forces[index % forces],
                bow_speed: self.bow_speed,
                bow_accel: 0.0,
            });
            self.classifier
                .classify(&signal[settle.min(signal.len())..])
        });
        SchellengMap {
            bow_positions: self.bow_positions.clone(),
            bow_forces: self.bow_forces.clone(),
            cells,
        }
    }
}

/// A classified Schelleng diagram: `cells[position * forces + force]`.
#[derive(Clone, Debug, PartialEq)]
pub struct SchellengMap {
    pub bow_positions: Vec<f64>,
    pub bow_forces: Vec<f64>,
    pub cells: Vec<RegimeObservation>,
}

/// Widths of grid cells along a log axis, in decades: each cell reaches half
/// way to its neighbours.
fn log_cell_widths(axis: &[f64]) -> Vec<f64> {
    let logs: Vec<f64> = axis.iter().map(|v| v.log10()).collect();
    (0..logs.len())
        .map(|i| {
            let below = if i > 0 { logs[i] - logs[i - 1] } else { 0.0 };
            let above = if i + 1 < logs.len() {
                logs[i + 1] - logs[i]
            } else {
                0.0
            };
            match (i > 0, i + 1 < logs.len()) {
                (true, true) => 0.5 * (below + above),
                (true, false) => below,
                (false, true) => above,
                (false, false) => 0.0,
            }
        })
        .collect()
}

impl SchellengMap {
    pub fn regime(&self, position: usize, force: usize) -> BowRegime {
        self.cells[position * self.bow_forces.len() + force].regime
    }

    pub fn count(&self, regime: BowRegime) -> usize {
        self.cells.iter().filter(|c| c.regime == regime).count()
    }

    /// Share of grid points in Helmholtz motion.
    pub fn playable_fraction(&self) -> f64 {
        self.count(BowRegime::Helmholtz) as f64 / self.cells.len().max(1) as f64
    }

    /// Area of the Helmholtz region in decades of position times decades of force.
    pub fn wedge_area_decades(&self) -> f64 {
        let (wp, wf) = (
            log_cell_widths(&self.bow_positions),
            log_cell_widths(&self.bow_forces),
        );
        let mut area = 0.0;
        for (p, width_p) in wp.iter().enumerate() {
            for (f, width_f) in wf.iter().enumerate() {
                if self.regime(p, f) == BowRegime::Helmholtz {
                    area += width_p * width_f;
                }
            }
        }
        area
    }

    /// Longest run of Helmholtz cells at one bow position, as force indices.
    fn wedge(&self, position: usize) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        let mut run: Option<usize> = None;
        for f in 0..=self.bow_forces.len() {
            let inside =
                f < self.bow_forces.len() && self.regime(position, f) == BowRegime::Helmholtz;
            match (inside, run) {
                (true, None) => run = Some(f),
                (false, Some(from)) => {
                    // Of equal runs, keep the one at higher force.
                    if best.is_none_or(|(a, b)| f - from >= b + 1 - a) {
                        best = Some((from, f - 1));
                    }
                    run = None;
                }
                _ => {}
            }
        }
        best
    }

    /// Lowest and highest Helmholtz force at each bow position (the longest
    /// unbroken run); `None` where the position does not speak at all.
    pub fn force_bounds(&self) -> Vec<Option<(f64, f64)>> {
        (0..self.bow_positions.len())
            .map(|p| {
                self.wedge(p)
                    .map(|(lo, hi)| (self.bow_forces[lo], self.bow_forces[hi]))
            })
            .collect()
    }

    /// Bow positions at which no force gives Helmholtz motion.
    pub fn dead_positions(&self) -> Vec<f64> {
        (0..self.bow_positions.len())
            .filter(|&p| self.wedge(p).is_none())
            .map(|p| self.bow_positions[p])
            .collect()
    }

    fn bound_slope(&self, upper: bool) -> f64 {
        let last = self.bow_forces.len().saturating_sub(1);
        let points: Vec<(f64, f64)> = (0..self.bow_positions.len())
            .filter_map(|p| {
                let (lo, hi) = self.wedge(p)?;
                // A bound on the edge of the grid is the grid's, not the string's.
                let index = if upper {
                    (hi < last).then_some(hi)?
                } else {
                    (lo > 0).then_some(lo)?
                };
                Some((
                    self.bow_positions[p].log10(),
                    self.bow_forces[index].log10(),
                ))
            })
            .collect();
        slope(&points)
    }

    /// Slope of log maximum force against log bow position (Schelleng: -1).
    /// NaN unless two positions have an upper bound inside the grid.
    pub fn max_force_slope(&self) -> f64 {
        self.bound_slope(true)
    }

    /// Slope of log minimum force against log bow position (Schelleng: -2).
    /// NaN unless two positions have a lower bound inside the grid.
    pub fn min_force_slope(&self) -> f64 {
        self.bound_slope(false)
    }
}

/// How the onset of each Guettler point is timed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OnsetDetector {
    /// From the spacing of flybacks: Helmholtz motion has begun at the first
    /// slip after which slips stay one pitch period apart. For bridge-force
    /// waveforms.
    SlipIntervals,
    /// From autocorrelation at the pitch period passing `clarity`. For audio.
    Periodicity { clarity: f64 },
}

/// Onset map over bow acceleration and bow force at one bow position.
#[derive(Clone, Debug, PartialEq)]
pub struct GuettlerScanner {
    pub bow_position: f64,
    /// Bow accelerations, ascending.
    pub bow_accels: Vec<f64>,
    /// Bow forces, ascending.
    pub bow_forces: Vec<f64>,
    /// Speed the bow levels off at.
    pub bow_speed: f64,
    pub sample_rate: u32,
    pub f0_hz: f64,
    pub detector: OnsetDetector,
    /// Longest pre-Helmholtz transient that still counts as a clean attack, ms.
    pub acceptable_ms: f64,
}

/// One onset of a Guettler map.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnsetObservation {
    /// First slip (or first sound), ms from the start of the stroke.
    pub first_slip_ms: f64,
    /// From first slip to regular Helmholtz triggering, ms. Zero is a perfect
    /// attack; NaN means Helmholtz motion never came.
    pub pre_helmholtz_ms: f64,
}

/// Summary of the transients of a Guettler map.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OnsetDistribution {
    /// Median over the onsets that reach Helmholtz motion.
    pub median_ms: f64,
    /// 90th percentile over the same.
    pub p90_ms: f64,
    /// Share of onsets that never reach Helmholtz motion.
    pub never_fraction: f64,
}

/// A timed Guettler diagram: `onsets[accel * forces + force]`.
#[derive(Clone, Debug, PartialEq)]
pub struct GuettlerMap {
    pub bow_accels: Vec<f64>,
    pub bow_forces: Vec<f64>,
    pub onsets: Vec<OnsetObservation>,
    pub acceptable_ms: f64,
}

impl GuettlerScanner {
    fn observe(&self, signal: &[f32]) -> OnsetObservation {
        let sr = f64::from(self.sample_rate);
        let period = sr / self.f0_hz;
        let ms = |frame: usize| frame as f64 * 1000.0 / sr;
        let mut out = OnsetObservation {
            first_slip_ms: f64::NAN,
            pre_helmholtz_ms: f64::NAN,
        };
        match self.detector {
            OnsetDetector::SlipIntervals => {
                let events = slip_events(signal, period);
                let Some(&first) = events.first() else {
                    return out;
                };
                out.first_slip_ms = ms(first);
                let gaps: Vec<f64> = events
                    .windows(2)
                    .map(|w| (w[1] - w[0]) as f64 / period)
                    .collect();
                if gaps.len() < 6 {
                    return out;
                }
                // The period the motion settles on, which heavy bowing flattens.
                let settled = percentile(&sorted(&gaps[gaps.len() / 2..]), 0.5);
                if (settled - 1.0).abs() > 0.1 {
                    return out;
                }
                let regular = |gap: f64| (gap / settled - 1.0).abs() <= 0.12;
                let Some(last_bad) = gaps.iter().rposition(|&g| !regular(g)) else {
                    out.pre_helmholtz_ms = 0.0;
                    return out;
                };
                // Regular triggering must be established, not just beginning.
                if gaps.len() - (last_bad + 1) >= 4 {
                    out.pre_helmholtz_ms = ms(events[last_bad + 1] - first);
                }
            }
            OnsetDetector::Periodicity { clarity } => {
                let onset = analyze_onset(
                    signal,
                    self.sample_rate,
                    self.f0_hz,
                    &OnsetConfig {
                        sustain_window_s: (
                            0.75 * signal.len() as f64 / sr,
                            signal.len() as f64 / sr,
                        ),
                        lock_clarity: clarity,
                        ..OnsetConfig::default()
                    },
                );
                out.first_slip_ms = onset.dead_time_ms;
                out.pre_helmholtz_ms = onset.pre_helmholtz_ms;
            }
        }
        out
    }

    /// Renders every grid point with `render` (each call starts the stroke
    /// from rest at time zero) and times its onset.
    pub fn scan(&self, render: impl Fn(BowSweepPoint) -> Vec<f32> + Sync) -> GuettlerMap {
        let forces = self.bow_forces.len();
        let onsets = parallel_map(self.bow_accels.len() * forces, |index| {
            self.observe(&render(BowSweepPoint {
                bow_position: self.bow_position,
                bow_force: self.bow_forces[index % forces],
                bow_speed: self.bow_speed,
                bow_accel: self.bow_accels[index / forces],
            }))
        });
        GuettlerMap {
            bow_accels: self.bow_accels.clone(),
            bow_forces: self.bow_forces.clone(),
            onsets,
            acceptable_ms: self.acceptable_ms,
        }
    }
}

impl GuettlerMap {
    pub fn onset(&self, accel: usize, force: usize) -> OnsetObservation {
        self.onsets[accel * self.bow_forces.len() + force]
    }

    /// Whether the onset at a grid point reaches Helmholtz motion within
    /// `acceptable_ms`.
    pub fn is_acceptable(&self, accel: usize, force: usize) -> bool {
        self.onset(accel, force).pre_helmholtz_ms <= self.acceptable_ms
    }

    /// Share of grid points with an acceptable onset.
    pub fn acceptable_fraction(&self) -> f64 {
        let ok = self
            .onsets
            .iter()
            .filter(|o| o.pre_helmholtz_ms <= self.acceptable_ms)
            .count();
        ok as f64 / self.onsets.len().max(1) as f64
    }

    /// Area of the acceptable region in decades of acceleration times decades
    /// of force.
    pub fn acceptable_area_decades(&self) -> f64 {
        let (wa, wf) = (
            log_cell_widths(&self.bow_accels),
            log_cell_widths(&self.bow_forces),
        );
        let mut area = 0.0;
        for (a, width_a) in wa.iter().enumerate() {
            for (f, width_f) in wf.iter().enumerate() {
                if self.is_acceptable(a, f) {
                    area += width_a * width_f;
                }
            }
        }
        area
    }

    pub fn pre_helmholtz_distribution(&self) -> OnsetDistribution {
        let reached = sorted(
            &self
                .onsets
                .iter()
                .map(|o| o.pre_helmholtz_ms)
                .collect::<Vec<_>>(),
        );
        OnsetDistribution {
            median_ms: percentile(&reached, 0.5),
            p90_ms: percentile(&reached, 0.9),
            never_fraction: 1.0 - reached.len() as f64 / self.onsets.len().max(1) as f64,
        }
    }
}

// ---------------------------------------------------------------------------
// The probe battery
// ---------------------------------------------------------------------------

/// The two ends of the bow force an instrument claims to play at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BowLoad {
    Light,
    Heavy,
}

/// One stimulus of the battery. Every gesture starts from a resting
/// instrument at time zero and is rendered dry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProbeGesture {
    /// One bowed note, no vibrato, held to the end.
    Sustain { midi: f64, seconds: f64 },
    /// The same with the instrument's ordinary vibrato.
    Vibrato { midi: f64, seconds: f64 },
    /// One accented (marcato) note, held to the end.
    Accent { midi: f64, seconds: f64 },
    /// `count` detached notes of `note_s`, one every `period_s`.
    RepeatedStrikes {
        midi: f64,
        count: usize,
        period_s: f64,
        note_s: f64,
    },
    /// One plucked note left to ring.
    Pluck { midi: f64, seconds: f64 },
    /// A note slurred to another at `at_s` with no glide asked for.
    Slur {
        from_midi: f64,
        to_midi: f64,
        at_s: f64,
        seconds: f64,
    },
    /// A note bowed again (a new stroke on the same pitch) at `at_s`.
    Rebow { midi: f64, at_s: f64, seconds: f64 },
    /// A bowed note whose bow stops at `off_at_s`.
    Release {
        midi: f64,
        off_at_s: f64,
        seconds: f64,
    },
    /// A sustained note at one end of the bow force range.
    BowForce {
        midi: f64,
        load: BowLoad,
        seconds: f64,
    },
    /// A sustained note bowed next to the bridge.
    Ponticello { midi: f64, seconds: f64 },
    /// A sustained note with the model's random sources (bow noise, jitter)
    /// switched off as far as it lets them be, so that what is left between
    /// the partials is numerical error and not the instrument's own noise.
    NoiseFree { midi: f64, seconds: f64 },
}

/// A string instrument model that can be put through the battery.
pub trait StringUnderTest: Sync {
    /// Renders `gesture` from rest as dry stereo starting at the gesture's
    /// time zero.
    fn render(&self, gesture: &ProbeGesture, sample_rate: u32) -> StereoSignal;
}

/// The notes one instrument is probed on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringBattery {
    pub sample_rate: u32,
    /// The note most probes are played on.
    pub midi: f64,
    /// Where the slur goes.
    pub slur_to_midi: f64,
    pub pluck_midi: f64,
    /// A note high enough for folded partials to matter, rendered noise-free.
    pub high_midi: f64,
    /// A note an open string of the instrument shares a partial with.
    pub open_midi: f64,
    /// A neighbouring note no open string answers.
    pub stopped_midi: f64,
}

impl StringBattery {
    const SUSTAIN_S: f64 = 1.0;
    const SUSTAIN_WINDOW_S: (f64, f64) = (0.6, 0.95);
    const VIBRATO_S: f64 = 2.4;
    const VIBRATO_FROM_S: f64 = 1.0;
    const ACCENT_S: f64 = 0.8;
    const ACCENT_WINDOW_S: (f64, f64) = (0.5, 0.78);
    const STRIKES: usize = 3;
    const STRIKE_PERIOD_S: f64 = 0.9;
    const STRIKE_NOTE_S: f64 = 0.3;
    const PLUCK_S: f64 = 1.5;
    const TRANSITION_AT_S: f64 = 0.6;
    const TRANSITION_S: f64 = 1.0;
    const SHORT_S: f64 = 0.9;
    const SHORT_WINDOW_S: (f64, f64) = (0.55, 0.88);

    /// A violin: A4, slurred to B4, plucked on open G, aliasing probed at E7.
    pub fn violin(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            midi: 69.0,
            slur_to_midi: 71.0,
            pluck_midi: 55.0,
            high_midi: 100.0,
            open_midi: 69.0,
            stopped_midi: 70.0,
        }
    }

    /// A cello: D3, slurred to E3, plucked on open C, aliasing probed at A5.
    pub fn cello(sample_rate: u32) -> Self {
        Self {
            sample_rate,
            midi: 50.0,
            slur_to_midi: 52.0,
            pluck_midi: 36.0,
            high_midi: 81.0,
            open_midi: 50.0,
            stopped_midi: 51.0,
        }
    }

    /// The gestures of the battery, in the order [`StringProbeSet`] holds them.
    pub fn gestures(&self) -> [ProbeGesture; 13] {
        let release = |midi| ProbeGesture::Release {
            midi,
            off_at_s: Self::TRANSITION_AT_S,
            seconds: Self::TRANSITION_S,
        };
        let force = |load| ProbeGesture::BowForce {
            midi: self.midi,
            load,
            seconds: Self::SHORT_S,
        };
        [
            ProbeGesture::Sustain {
                midi: self.midi,
                seconds: Self::SUSTAIN_S,
            },
            ProbeGesture::Vibrato {
                midi: self.midi,
                seconds: Self::VIBRATO_S,
            },
            ProbeGesture::Accent {
                midi: self.midi,
                seconds: Self::ACCENT_S,
            },
            ProbeGesture::RepeatedStrikes {
                midi: self.midi,
                count: Self::STRIKES,
                period_s: Self::STRIKE_PERIOD_S,
                note_s: Self::STRIKE_NOTE_S,
            },
            ProbeGesture::Pluck {
                midi: self.pluck_midi,
                seconds: Self::PLUCK_S,
            },
            ProbeGesture::Slur {
                from_midi: self.midi,
                to_midi: self.slur_to_midi,
                at_s: Self::TRANSITION_AT_S,
                seconds: Self::TRANSITION_S,
            },
            ProbeGesture::Rebow {
                midi: self.midi,
                at_s: Self::TRANSITION_AT_S,
                seconds: Self::TRANSITION_S,
            },
            release(self.open_midi),
            release(self.stopped_midi),
            force(BowLoad::Light),
            force(BowLoad::Heavy),
            ProbeGesture::Ponticello {
                midi: self.midi,
                seconds: Self::SHORT_S,
            },
            ProbeGesture::NoiseFree {
                midi: self.high_midi,
                seconds: Self::SHORT_S,
            },
        ]
    }

    /// Renders the whole battery on `instrument`, gestures in parallel.
    pub fn capture(&self, instrument: &dyn StringUnderTest) -> StringProbeSet {
        let gestures = self.gestures();
        let mut renders = parallel_map(gestures.len(), |i| {
            instrument.render(&gestures[i], self.sample_rate)
        })
        .into_iter();
        let mut next = || renders.next().expect("one render per gesture");
        StringProbeSet {
            battery: *self,
            sustain: next(),
            vibrato: next(),
            accent: next(),
            strikes: next(),
            pluck: next(),
            slur: next(),
            rebow: next(),
            release_open: next(),
            release_stopped: next(),
            force_light: next(),
            force_heavy: next(),
            ponticello: next(),
            high: next(),
        }
    }
}

/// The battery's renders of one instrument.
#[derive(Clone, Debug, PartialEq)]
pub struct StringProbeSet {
    pub battery: StringBattery,
    pub sustain: StereoSignal,
    pub vibrato: StereoSignal,
    pub accent: StereoSignal,
    pub strikes: StereoSignal,
    pub pluck: StereoSignal,
    pub slur: StereoSignal,
    pub rebow: StereoSignal,
    pub release_open: StereoSignal,
    pub release_stopped: StereoSignal,
    pub force_light: StereoSignal,
    pub force_heavy: StereoSignal,
    pub ponticello: StereoSignal,
    pub high: StereoSignal,
}

/// A note bowed next to the bridge must still be a note.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PonticelloAnalysis {
    pub f0: F0Estimate,
    /// Distance of the estimated pitch from the note asked for; NaN when
    /// unpitched.
    pub pitch_error_cents: f64,
    /// Steady level relative to the same note bowed normally, dB.
    pub level_db_re_ordinario: f64,
    pub level_dbfs: f64,
}

/// Every measurement of the battery on one instrument.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringTruthReport {
    pub harmonics: StringHarmonicAnalysis,
    /// Estimated pitch of the sustained note against the note asked for.
    pub pitch_error_cents: f64,
    pub noise: NoiseSynchronyAnalysis,
    pub onset: OnsetAndSlipAnalysis,
    pub accent: OnsetAndSlipAnalysis,
    pub repeatability: AttackRepeatability,
    pub vibrato: VibratoShimmerAnalysis,
    pub decay: DecayTiltAnalysis,
    pub width: DirectionalWidthAnalysis,
    pub slur: TransitionIntegrityAnalysis,
    pub rebow: TransitionIntegrityAnalysis,
    pub sympathetic: SympatheticContrastAnalysis,
    pub bow_force: ControlResponseAnalysis,
    pub ponticello: PonticelloAnalysis,
    pub alias: AliasFloorResult,
}

impl StringProbeSet {
    /// Runs every analysis on its probe.
    pub fn measure(&self) -> StringTruthReport {
        let b = &self.battery;
        let sr = b.sample_rate;
        let f0 = midi_hz(b.midi);
        let window = |signal: &StereoSignal, (from, to): (f64, f64)| -> Vec<f32> {
            span(&mono_mix(signal), sr, from, to).to_vec()
        };

        let sustain = mono_mix(&self.sustain);
        let steady = window(&self.sustain, StringBattery::SUSTAIN_WINDOW_S);
        let harmonics = analyze_harmonics(&steady, sr, F0Search::default());
        let measured_f0 = if harmonics.f0.hz.is_finite() {
            harmonics.f0.hz
        } else {
            f0
        };
        let onset_config = OnsetConfig {
            sustain_window_s: StringBattery::SUSTAIN_WINDOW_S,
            ..OnsetConfig::default()
        };

        let strikes = mono_mix(&self.strikes);
        let strike_frames = frames(sr, StringBattery::STRIKE_NOTE_S);
        let cuts: Vec<&[f32]> = (0..StringBattery::STRIKES)
            .filter_map(|i| {
                let from = frames(sr, i as f64 * StringBattery::STRIKE_PERIOD_S);
                strikes.get(from..from + strike_frames)
            })
            .collect();

        let vibrato = window(
            &self.vibrato,
            (StringBattery::VIBRATO_FROM_S, StringBattery::VIBRATO_S),
        );
        let at = StringBattery::TRANSITION_AT_S;
        let short = StringBattery::SHORT_WINDOW_S;
        let ponticello = window(&self.ponticello, short);
        let ponticello_f0 = estimate_f0(&ponticello, sr, F0Search::default());
        let high = window(&self.high, short);
        let high_f0 = estimate_f0(&high, sr, F0Search::default());

        StringTruthReport {
            harmonics,
            pitch_error_cents: cents(harmonics.f0.hz / f0),
            noise: analyze_noise_synchrony(&steady, sr, measured_f0),
            onset: analyze_onset(&sustain, sr, measured_f0, &onset_config),
            accent: analyze_onset(
                &mono_mix(&self.accent),
                sr,
                measured_f0,
                &OnsetConfig {
                    sustain_window_s: StringBattery::ACCENT_WINDOW_S,
                    ..OnsetConfig::default()
                },
            ),
            repeatability: attack_repeatability(&cuts, sr, 1000.0 * StringBattery::STRIKE_NOTE_S),
            vibrato: analyze_vibrato(&vibrato, sr, measured_f0),
            decay: analyze_decay(&mono_mix(&self.pluck), sr, &DecayConfig::default()),
            width: analyze_directional_width(
                span(&self.sustain.0, sr, 0.3, StringBattery::SUSTAIN_S),
                span(&self.sustain.1, sr, 0.3, StringBattery::SUSTAIN_S),
                sr,
            ),
            slur: analyze_transition(
                &mono_mix(&self.slur),
                sr,
                at,
                f0,
                midi_hz(b.slur_to_midi),
                &TransitionConfig::default(),
            ),
            rebow: analyze_transition(
                &mono_mix(&self.rebow),
                sr,
                at,
                f0,
                f0,
                &TransitionConfig::default(),
            ),
            sympathetic: analyze_sympathetic_contrast(
                &mono_mix(&self.release_open),
                &mono_mix(&self.release_stopped),
                sr,
                at,
            ),
            bow_force: analyze_control_response(
                &window(&self.force_light, short),
                &window(&self.force_heavy, short),
                sr,
            ),
            ponticello: PonticelloAnalysis {
                f0: ponticello_f0,
                pitch_error_cents: cents(ponticello_f0.hz / f0),
                level_db_re_ordinario: amplitude_db(rms(&ponticello) / rms(&steady).max(1e-12)),
                level_dbfs: amplitude_db(rms(&ponticello)),
            },
            // Bowed, the string's motion is periodic and its partials harmonic
            // however stiff it is: no stretch to allow for.
            alias: alias_floor(&high, sr, high_f0.hz, 0.0),
        }
    }
}

// ---------------------------------------------------------------------------
// Gates
// ---------------------------------------------------------------------------

/// Which verification layer a check belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VerificationLayer {
    /// Numerical integrity.
    V0,
    /// Behavioural physics and invariants.
    V1,
    /// Features referred to a population of real instruments.
    V2,
}

/// One threshold on one measurement.
#[derive(Clone, Copy, Debug)]
pub struct GateCheck {
    pub gate_id: &'static str,
    pub layer: VerificationLayer,
    pub bound: GateBound,
    pub measure: fn(&StringTruthReport) -> f64,
}

/// One judged check.
#[derive(Clone, Debug, PartialEq)]
pub struct GateOutcome {
    pub layer: VerificationLayer,
    pub metric: GateMetric,
}

/// A set of checks over a [`StringTruthReport`].
#[derive(Clone, Debug)]
pub struct StringGateSuite {
    pub checks: Vec<GateCheck>,
}

impl StringGateSuite {
    /// The solo-grade targets. Provenance of every bound: prior.
    pub fn solo_grade() -> Self {
        use VerificationLayer::{V0, V1, V2};
        let check = |gate_id, layer, bound, measure| GateCheck {
            gate_id,
            layer,
            bound,
            measure,
        };
        let at_least = GateBound::at_least;
        let at_most = GateBound::at_most;
        let window = GateBound::window;
        Self {
            checks: vec![
                check(
                    "strings.alias.inharmonic_floor_db",
                    V0,
                    at_most(-70.0),
                    |r| r.alias.inharmonic_floor_db,
                ),
                check("strings.pitch.clarity", V1, at_least(0.95), |r| {
                    r.harmonics.f0.clarity
                }),
                check("strings.pitch.error_cents", V1, window(-10.0, 10.0), |r| {
                    r.pitch_error_cents
                }),
                check("strings.spectrum.centroid_ratio", V1, at_least(2.5), |r| {
                    r.harmonics.centroid_hz / r.harmonics.f0.hz
                }),
                check("strings.spectrum.h1_dominance_db", V1, at_most(12.0), |r| {
                    r.harmonics.h1_dominance_db
                }),
                check("strings.noise.synchrony", V1, at_least(0.15), |r| {
                    r.noise.synchrony
                }),
                check("strings.onset.dead_time_ms", V1, at_most(20.0), |r| {
                    r.onset.dead_time_ms
                }),
                check("strings.onset.pre_helmholtz_ms", V1, at_most(50.0), |r| {
                    r.onset.pre_helmholtz_ms
                }),
                check(
                    "strings.accent.peak_vs_sustain_db",
                    V1,
                    at_least(1.5),
                    |r| r.accent.attack_peak_vs_sustain_db,
                ),
                check(
                    "strings.attack.waveform_null_db",
                    V1,
                    at_least(-40.0),
                    |r| r.repeatability.waveform_null_db,
                ),
                check("strings.vibrato.mean_swing_db", V1, at_least(3.0), |r| {
                    r.vibrato.mean_swing_db
                }),
                check("strings.vibrato.am_depth_sd_db", V1, at_least(2.5), |r| {
                    r.vibrato.am_depth_sd_db
                }),
                check(
                    "strings.vibrato.am_phase_dispersion_deg",
                    V1,
                    at_least(45.0),
                    |r| r.vibrato.am_phase_dispersion_deg,
                ),
                check("strings.decay.t60_s", V1, window(0.4, 7.0), |r| {
                    r.decay.overall.t60_s
                }),
                check("strings.decay.tilt_ratio", V1, at_most(0.5), |r| {
                    r.decay.tilt_ratio
                }),
                check("strings.width.low_coherence", V1, at_least(0.9), |r| {
                    r.width.low_coherence
                }),
                check("strings.width.high_correlation", V1, at_most(0.7), |r| {
                    r.width.high_correlation
                }),
                check("strings.slur.pitch_settle_ms", V1, at_most(8.0), |r| {
                    r.slur.pitch_settle_ms
                }),
                check(
                    "strings.slur.intermediate_pitch_ms",
                    V1,
                    at_most(4.0),
                    |r| r.slur.intermediate_pitch_ms,
                ),
                check("strings.rebow.amplitude_dip_db", V1, at_least(-12.0), |r| {
                    r.rebow.amplitude_dip_db
                }),
                check("strings.sympathetic.contrast_db", V1, at_least(6.0), |r| {
                    r.sympathetic.contrast_db
                }),
                check("strings.force.centroid_ratio", V1, at_least(1.3), |r| {
                    r.bow_force.centroid_ratio
                }),
                check("strings.ponticello.clarity", V1, at_least(0.9), |r| {
                    r.ponticello.f0.clarity
                }),
                check("strings.ponticello.level_db", V1, at_least(-18.0), |r| {
                    r.ponticello.level_db_re_ordinario
                }),
                check("strings.noise.hnr_db", V2, window(15.0, 45.0), |r| {
                    r.harmonics.hnr_db
                }),
                check(
                    "strings.attack.envelope_correlation",
                    V2,
                    at_most(0.995),
                    |r| r.repeatability.mean_envelope_correlation,
                ),
                check("strings.spectrum.odd_even_db", V2, window(-8.0, 8.0), |r| {
                    r.harmonics.odd_even_db
                }),
            ],
        }
    }

    /// Judges every check. A measurement that is not finite fails.
    pub fn evaluate(&self, target: &str, report: &StringTruthReport) -> StringGateReport {
        StringGateReport {
            outcomes: self
                .checks
                .iter()
                .map(|check| GateOutcome {
                    layer: check.layer,
                    metric: bound_metric(
                        check.gate_id,
                        target,
                        None,
                        (check.measure)(report),
                        &check.bound,
                    ),
                })
                .collect(),
        }
    }
}

/// The judged checks of one instrument.
#[derive(Clone, Debug, PartialEq)]
pub struct StringGateReport {
    pub outcomes: Vec<GateOutcome>,
}

impl StringGateReport {
    pub fn metrics(&self) -> Vec<GateMetric> {
        self.outcomes.iter().map(|o| o.metric.clone()).collect()
    }

    pub fn metric(&self, gate_id: &str) -> Option<&GateMetric> {
        self.outcomes
            .iter()
            .map(|o| &o.metric)
            .find(|m| m.gate_id == gate_id)
    }

    /// Whether the named check was judged and failed.
    pub fn fails(&self, gate_id: &str) -> bool {
        self.metric(gate_id)
            .is_some_and(|m| m.severity == GateSeverity::Fail)
    }

    pub fn failed(&self) -> Vec<&GateMetric> {
        self.outcomes
            .iter()
            .map(|o| &o.metric)
            .filter(|m| m.severity == GateSeverity::Fail)
            .collect()
    }

    pub fn layer_passed(&self, layer: VerificationLayer) -> bool {
        self.outcomes
            .iter()
            .filter(|o| o.layer == layer)
            .all(|o| o.metric.severity != GateSeverity::Fail)
    }

    /// Whether no check of any layer failed.
    pub fn all_solo_targets_passed(&self) -> bool {
        self.failed().is_empty()
    }
}

// ---------------------------------------------------------------------------
// Negative controls
// ---------------------------------------------------------------------------

/// A signal that is not a bowed string and must not pass for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NegativeControl {
    /// A sawtooth through a few broad equalizer bands, with pitch vibrato and
    /// one gain LFO for all partials.
    EqualizedSawtooth,
    /// The same with white hiss added after the filter.
    SawtoothWithHiss,
    /// A waveguide loop cleared and restarted identically on every note.
    ColdRestartOscillator,
    /// Band-limited noise under a note-shaped envelope.
    PitchlessNoise,
}

impl NegativeControl {
    pub const ALL: [Self; 4] = [
        Self::EqualizedSawtooth,
        Self::SawtoothWithHiss,
        Self::ColdRestartOscillator,
        Self::PitchlessNoise,
    ];

    /// The check that exists to catch this control.
    pub fn signature_gate(self) -> &'static str {
        match self {
            Self::EqualizedSawtooth => "strings.vibrato.am_depth_sd_db",
            Self::SawtoothWithHiss => "strings.noise.synchrony",
            Self::ColdRestartOscillator => "strings.attack.waveform_null_db",
            Self::PitchlessNoise => "strings.pitch.clarity",
        }
    }
}

/// Deterministic generators of the negative controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NegativeControls {
    pub seed: u64,
}

/// One negative control as an instrument for the battery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Impostor {
    pub control: NegativeControl,
    pub seed: u64,
}

impl StringUnderTest for Impostor {
    fn render(&self, gesture: &ProbeGesture, sample_rate: u32) -> StereoSignal {
        NegativeControls { seed: self.seed }.render(self.control, gesture, sample_rate)
    }
}

struct Xorshift(u64);

impl Xorshift {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    /// Uniform in -1..1.
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    }
}

#[derive(Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 3]) -> Self {
        Self {
            b: [b[0] / a[0], b[1] / a[0], b[2] / a[0]],
            a: [a[1] / a[0], a[2] / a[0]],
            z: [0.0; 2],
        }
    }

    fn peaking(sample_rate: u32, hz: f64, gain_db: f64, q: f64) -> Self {
        let w = TAU * hz / f64::from(sample_rate);
        let (alpha, amp) = (w.sin() / (2.0 * q), 10f64.powf(gain_db / 40.0));
        Self::new(
            [1.0 + alpha * amp, -2.0 * w.cos(), 1.0 - alpha * amp],
            [1.0 + alpha / amp, -2.0 * w.cos(), 1.0 - alpha / amp],
        )
    }

    fn low_pass(sample_rate: u32, hz: f64, q: f64) -> Self {
        let w = TAU * hz / f64::from(sample_rate);
        let alpha = w.sin() / (2.0 * q);
        let c = w.cos();
        Self::new(
            [0.5 * (1.0 - c), 1.0 - c, 0.5 * (1.0 - c)],
            [1.0 + alpha, -2.0 * c, 1.0 - alpha],
        )
    }

    fn band_pass(sample_rate: u32, hz: f64, q: f64) -> Self {
        let w = TAU * hz / f64::from(sample_rate);
        let alpha = w.sin() / (2.0 * q);
        Self::new(
            [alpha, 0.0, -alpha],
            [1.0 + alpha, -2.0 * w.cos(), 1.0 - alpha],
        )
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

struct ScheduledNote {
    start: usize,
    end: usize,
    hz: f64,
    /// A new stroke rather than the continuation of the previous note.
    restart: bool,
}

struct Schedule {
    frames: usize,
    notes: Vec<ScheduledNote>,
    vibrato: bool,
    pluck: bool,
    bright: bool,
    quiet: bool,
    gain: f64,
}

impl Schedule {
    fn of(gesture: &ProbeGesture, sample_rate: u32) -> Self {
        let at = |seconds: f64| frames(sample_rate, seconds);
        let note = |from: f64, to: f64, midi: f64, restart: bool| ScheduledNote {
            start: at(from),
            end: at(to),
            hz: midi_hz(midi),
            restart,
        };
        let mut out = Self {
            frames: 0,
            notes: Vec::new(),
            vibrato: false,
            pluck: false,
            bright: false,
            quiet: false,
            gain: 1.0,
        };
        let total = match *gesture {
            ProbeGesture::Sustain { midi, seconds } | ProbeGesture::Accent { midi, seconds } => {
                out.notes.push(note(0.0, seconds, midi, true));
                seconds
            }
            ProbeGesture::NoiseFree { midi, seconds } => {
                out.quiet = true;
                out.notes.push(note(0.0, seconds, midi, true));
                seconds
            }
            ProbeGesture::Vibrato { midi, seconds } => {
                out.vibrato = true;
                out.notes.push(note(0.0, seconds, midi, true));
                seconds
            }
            ProbeGesture::RepeatedStrikes {
                midi,
                count,
                period_s,
                note_s,
            } => {
                for i in 0..count {
                    let from = i as f64 * period_s;
                    out.notes.push(note(from, from + note_s, midi, true));
                }
                count as f64 * period_s
            }
            ProbeGesture::Pluck { midi, seconds } => {
                out.pluck = true;
                out.notes.push(note(0.0, seconds, midi, true));
                seconds
            }
            ProbeGesture::Slur {
                from_midi,
                to_midi,
                at_s,
                seconds,
            } => {
                out.notes.push(note(0.0, at_s, from_midi, true));
                out.notes.push(note(at_s, seconds, to_midi, false));
                seconds
            }
            ProbeGesture::Rebow {
                midi,
                at_s,
                seconds,
            } => {
                out.notes.push(note(0.0, at_s, midi, true));
                out.notes.push(note(at_s, seconds, midi, true));
                seconds
            }
            ProbeGesture::Release {
                midi,
                off_at_s,
                seconds,
            } => {
                out.notes.push(note(0.0, off_at_s, midi, true));
                seconds
            }
            ProbeGesture::BowForce {
                midi,
                load,
                seconds,
            } => {
                out.gain = if load == BowLoad::Heavy { 1.06 } else { 1.0 };
                out.notes.push(note(0.0, seconds, midi, true));
                seconds
            }
            ProbeGesture::Ponticello { midi, seconds } => {
                out.bright = true;
                out.notes.push(note(0.0, seconds, midi, true));
                seconds
            }
        };
        out.frames = at(total);
        out
    }

    /// The note sounding at `frame` or, between notes, the one before.
    fn note_at(&self, frame: usize) -> Option<&ScheduledNote> {
        self.notes.iter().rev().find(|n| n.start <= frame)
    }
}

/// Gate envelope: fast attack, slower release, reset to zero on a restart.
struct Envelope {
    level: f64,
    attack: f64,
    release: f64,
}

impl Envelope {
    fn new(sample_rate: u32) -> Self {
        let pole = |seconds: f64| (-1.0 / (seconds * f64::from(sample_rate))).exp();
        Self {
            level: 0.0,
            attack: pole(0.006),
            release: pole(0.025),
        }
    }

    fn next(&mut self, open: bool) -> f64 {
        let (target, pole) = if open {
            (1.0, self.attack)
        } else {
            (0.0, self.release)
        };
        self.level = target + (self.level - target) * pole;
        self.level
    }
}

const VIBRATO_HZ: f64 = 5.6;
const PLUCK_T60_S: f64 = 1.2;

impl NegativeControls {
    /// The control as an instrument for [`StringBattery::capture`].
    pub fn instrument(&self, control: NegativeControl) -> Impostor {
        Impostor {
            control,
            seed: self.seed,
        }
    }

    /// Renders one gesture of one control. The same arguments always give the
    /// same samples.
    pub fn render(
        &self,
        control: NegativeControl,
        gesture: &ProbeGesture,
        sample_rate: u32,
    ) -> StereoSignal {
        let schedule = Schedule::of(gesture, sample_rate);
        let mono = match control {
            NegativeControl::EqualizedSawtooth => self.sawtooth(&schedule, sample_rate, false),
            NegativeControl::SawtoothWithHiss => self.sawtooth(&schedule, sample_rate, true),
            NegativeControl::ColdRestartOscillator => self.restarted_loop(&schedule, sample_rate),
            NegativeControl::PitchlessNoise => self.noise(&schedule, sample_rate),
        };
        (mono.clone(), mono)
    }

    fn sawtooth(&self, schedule: &Schedule, sample_rate: u32, hiss: bool) -> Vec<f32> {
        let sr = f64::from(sample_rate);
        let mut rng = Xorshift::new(self.seed ^ 0xA5A5);
        let mut body = [
            Biquad::peaking(sample_rate, 290.0, 5.0, 3.0),
            Biquad::peaking(sample_rate, 480.0, 6.0, 3.0),
            Biquad::peaking(sample_rate, 1100.0, -4.0, 1.4),
            Biquad::peaking(sample_rate, 2600.0, 7.0, 2.0),
        ];
        let mut top = Biquad::low_pass(
            sample_rate,
            if schedule.bright { 12_000.0 } else { 6_000.0 },
            0.7,
        );
        let mut envelope = Envelope::new(sample_rate);
        let (mut phase, mut since_start) = (0.0f64, 0usize);
        (0..schedule.frames)
            .map(|frame| {
                let Some(note) = schedule.note_at(frame) else {
                    return 0.0;
                };
                if note.start == frame {
                    since_start = 0;
                    if note.restart {
                        envelope.level = 0.0;
                    }
                }
                let t = frame as f64 / sr;
                let bend = if schedule.vibrato {
                    2f64.powf(17.0 / 1200.0 * (TAU * VIBRATO_HZ * t).sin())
                } else {
                    1.0
                };
                let step = note.hz * bend / sr;
                phase = (phase + step).fract();
                // Sawtooth with a two-sample polynomial correction at the step.
                let correction = if phase < step {
                    let x = phase / step;
                    2.0 * x - x * x - 1.0
                } else if phase > 1.0 - step {
                    let x = (phase - 1.0) / step;
                    x * x + 2.0 * x + 1.0
                } else {
                    0.0
                };
                let mut y = 2.0 * phase - 1.0 - correction;
                for band in &mut body {
                    y = band.process(y);
                }
                y = top.process(y);
                if schedule.vibrato {
                    y *= 1.0 + 0.055 * (TAU * VIBRATO_HZ * t + 0.6).sin();
                }
                let gate = if schedule.pluck {
                    envelope.next(true) * 10f64.powf(-3.0 * since_start as f64 / (PLUCK_T60_S * sr))
                } else {
                    envelope.next(frame < note.end)
                };
                since_start += 1;
                let noise = if hiss && !schedule.quiet {
                    0.004 * rng.next()
                } else {
                    0.0
                };
                (gate * schedule.gain * (0.2 * y + noise)) as f32
            })
            .collect()
    }

    fn restarted_loop(&self, schedule: &Schedule, sample_rate: u32) -> Vec<f32> {
        let sr = f64::from(sample_rate);
        const SMOOTH: f64 = 0.35;
        let mut line: Vec<f64> = Vec::new();
        let (mut write, mut delay, mut held, mut since_start) = (0usize, 0.0f64, 0.0f64, 0usize);
        let mut burst = Xorshift::new(self.seed);
        let mut envelope = Envelope::new(sample_rate);
        (0..schedule.frames)
            .map(|frame| {
                let Some(note) = schedule.note_at(frame) else {
                    return 0.0;
                };
                if note.start == frame {
                    // Every note, slurred or not, starts from the same cold state.
                    delay = sr / note.hz - SMOOTH / (1.0 - SMOOTH);
                    line = vec![0.0; delay.ceil() as usize + 2];
                    (write, held, since_start) = (0, 0.0, 0);
                    burst = Xorshift::new(self.seed);
                    envelope.level = 0.0;
                }
                let len = line.len();
                let whole = delay.floor() as usize;
                let frac = delay - whole as f64;
                let a = line[(write + len - whole) % len];
                let b = line[(write + len - whole - 1) % len];
                held = (1.0 - SMOOTH) * (a + (b - a) * frac) + SMOOTH * held;
                let mut y = if schedule.pluck {
                    0.997 * held
                } else {
                    (1.08 * held).tanh()
                };
                if (since_start as f64) < delay {
                    y += 0.5 * burst.next();
                }
                line[write] = y;
                write = (write + 1) % len;
                since_start += 1;
                let gate = envelope.next(schedule.pluck || frame < note.end);
                (0.4 * gate * schedule.gain * y) as f32
            })
            .collect()
    }

    fn noise(&self, schedule: &Schedule, sample_rate: u32) -> Vec<f32> {
        let mut rng = Xorshift::new(self.seed ^ 0x5EED);
        let mut band = Biquad::band_pass(
            sample_rate,
            if schedule.bright { 4_500.0 } else { 2_500.0 },
            0.8,
        );
        let mut envelope = Envelope::new(sample_rate);
        let sr = f64::from(sample_rate);
        let mut since_start = 0usize;
        (0..schedule.frames)
            .map(|frame| {
                let y = band.process(rng.next());
                let Some(note) = schedule.note_at(frame) else {
                    return 0.0;
                };
                if note.start == frame {
                    since_start = 0;
                    if note.restart {
                        envelope.level = 0.0;
                    }
                }
                let gate = if schedule.pluck {
                    envelope.next(true) * 10f64.powf(-3.0 * since_start as f64 / (PLUCK_T60_S * sr))
                } else {
                    envelope.next(frame < note.end)
                };
                since_start += 1;
                (0.3 * gate * schedule.gain * y) as f32
            })
            .collect()
    }
}

/// What the gates made of one negative control.
#[derive(Clone, Debug, PartialEq)]
pub struct NegativeControlVerdict {
    pub control: NegativeControl,
    /// At least one solo-grade check failed.
    pub rejected: bool,
    /// The check that exists for this control ([`NegativeControl::signature_gate`]) failed.
    pub signature_rejected: bool,
    pub failed_gates: Vec<&'static str>,
    pub measurements: StringTruthReport,
}

/// Puts every negative control through the violin battery and the solo-grade
/// suite. The gates are doing their job when every verdict is `rejected` and
/// `signature_rejected`.
pub fn verify_negative_controls(sample_rate: u32) -> Vec<NegativeControlVerdict> {
    let battery = StringBattery::violin(sample_rate);
    let suite = StringGateSuite::solo_grade();
    let controls = NegativeControls { seed: 1 };
    NegativeControl::ALL
        .into_iter()
        .map(|control| {
            let measurements = battery.capture(&controls.instrument(control)).measure();
            let report = suite.evaluate("negative_control", &measurements);
            NegativeControlVerdict {
                control,
                rejected: !report.all_solo_targets_passed(),
                signature_rejected: report.fails(control.signature_gate()),
                failed_gates: suite
                    .checks
                    .iter()
                    .filter(|c| report.fails(c.gate_id))
                    .map(|c| c.gate_id)
                    .collect(),
                measurements,
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "strings_tests.rs"]
mod tests;
