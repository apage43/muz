//! Instrument-agnostic physical-modeling lint suite.
//!
//! Pure-Rust acoustic and numerical sanity checks shared across bowed strings,
//! winds, brass, percussion, and plucked physical models:
//!
//! - [`analyze_continuity`]: catches DC/subsonic step pops (`< 25 Hz`),
//!   1-sample waveform tears / pointer jumps (2nd finite-difference click
//!   outliers), unexpected 5 ms RMS discontinuities inside continuous sustained
//!   segments, and sustained (`>= 120 ms`) raucous scrape (low pitch clarity +
//!   high spectral flatness).
//! - [`analyze_resonance`]: catches metallic high-Q (`Q = 40..60`) ringing and
//!   comb-filter spikes via 95th-percentile peak-to-median prominence in
//!   `500–4000 Hz`, plus dry stereo Mid/Side balance and band-limited L/R
//!   correlation.
//! - [`check_sample_rate_parity`]: compares `48 kHz` vs `96 kHz` renders for
//!   fundamental pitch drift (cents), spectral centroid shift (`%`), and
//!   dominant resonance peak shift (`%`).
//! - [`analyze_sweep_zipper`]: detects non-harmonic control-rate staircase
//!   sidebands above `1.5 kHz` (`dBc`) during slowly modulated sustains.
//!
//! All verdicts serialize into structured [`GateMetric`] records via
//! [`PhysLintVerdict::to_gate_metrics`].

use crate::acoustic::DB_FLOOR;
use crate::bound_metric;
use crate::strings::{F0Search, estimate_f0};
use muz_types::{GateBound, GateMetric, GateSeverity};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex;
use std::f64::consts::{PI, SQRT_2, TAU};

/// Converts planar `(left, right)` buffers into interleaved stereo frames.
pub fn to_interleaved(left: &[f32], right: &[f32]) -> Vec<[f32; 2]> {
    left.iter()
        .zip(right)
        .map(|(&l, &r)| [l, r])
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Continuity analysis
// ---------------------------------------------------------------------------

/// Configuration for [`analyze_continuity`].
#[derive(Clone, Debug, PartialEq)]
pub struct ContinuityConfig {
    /// Absolute RMS floor in dBFS below which a frame is considered silent.
    pub active_floor_dbfs: f64,
    /// Relative dB below the signal's peak 10 ms RMS that still counts as active
    /// (wide enough to include `pp` passages inside a `pp -> ff` phrase).
    pub active_rel_db: f64,
    /// Cutoff frequency (Hz) for subsonic / DC-step pop detection (default `25.0`).
    pub subsonic_cutoff_hz: f64,
    /// Stabilizing floor added to local 10 ms RMS in the click outlier ratio.
    pub click_rms_floor: f64,
    /// Grace period (ms) after transitioning from silence into sound during
    /// which natural note-attack ramps are exempt from `max_5ms_step_db`.
    pub onset_grace_ms: f64,
    /// Optional `[start_s, end_s]` spans excluded from `max_5ms_step_db`
    /// (for deliberate mid-phrase pluck, strike, or accented re-articulations).
    pub exclude_windows_s: Vec<(f64, f64)>,
    /// Pitch search range used for clarity estimation in `raucous_share`.
    pub f0_search: F0Search,
    /// Clarity upper bound for a frame to be classified as raucous (`< 0.65`).
    pub raucous_clarity_max: f64,
    /// Spectral flatness lower bound for a frame to be classified as raucous (`> 0.45`).
    pub raucous_flatness_min: f64,
    /// Minimum contiguous duration (ms) of raucous frames to count as sustained scrape (`>= 120 ms`).
    pub raucous_min_duration_ms: f64,
}

impl Default for ContinuityConfig {
    fn default() -> Self {
        Self {
            active_floor_dbfs: -62.0,
            active_rel_db: -40.0,
            subsonic_cutoff_hz: 25.0,
            click_rms_floor: 1e-4,
            onset_grace_ms: 45.0,
            exclude_windows_s: Vec::new(),
            f0_search: F0Search {
                min_hz: 28.0,
                max_hz: 4500.0,
            },
            raucous_clarity_max: 0.65,
            raucous_flatness_min: 0.45,
            raucous_min_duration_ms: 120.0,
        }
    }
}

/// Output of [`analyze_continuity`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContinuityReport {
    /// Peak `< 25 Hz` low-passed energy ratio relative to active signal RMS (dB).
    pub subsonic_pop_db: f64,
    /// Timestamp (s) of the worst subsonic pop window.
    pub subsonic_pop_at_s: f64,
    /// Max `|x[n] - 2x[n-1] + x[n-2]| / (rms_10ms[n] + floor)` across active frames.
    pub click_outlier_ratio: f64,
    /// Timestamp (s) of the worst 2nd-difference click outlier.
    pub click_outlier_at_s: f64,
    /// Largest 5 ms RMS upward/downward step inside continuous sustained segments (dB).
    pub max_5ms_step_db: f64,
    /// Timestamp (s) of the largest 5 ms RMS step.
    pub max_5ms_step_at_s: f64,
    /// Fraction of active pitched frames sitting in sustained (`>= 120 ms` contiguous)
    /// low-clarity (`< 0.65`) + high-flatness (`> 0.45`) scraping.
    pub raucous_share: f64,
    /// Number of active pitch/flatness analysis frames evaluated.
    pub active_frames: usize,
    /// Number of active frames belonging to a sustained raucous run.
    pub raucous_frames: usize,
}

impl ContinuityReport {
    const INVALID: Self = Self {
        subsonic_pop_db: f64::NAN,
        subsonic_pop_at_s: f64::NAN,
        click_outlier_ratio: f64::NAN,
        click_outlier_at_s: f64::NAN,
        max_5ms_step_db: f64::NAN,
        max_5ms_step_at_s: f64::NAN,
        raucous_share: f64::NAN,
        active_frames: 0,
        raucous_frames: 0,
    };
}

/// Analyzes waveform continuity, subsonic pops, sample clicks, 5 ms level steps,
/// and sustained raucous scrape across an interleaved stereo render.
pub fn analyze_continuity(
    stereo: &[[f32; 2]],
    sample_rate: u32,
    cfg: &ContinuityConfig,
) -> ContinuityReport {
    if !is_valid_stereo(stereo, sample_rate) {
        return ContinuityReport::INVALID;
    }
    let sr = f64::from(sample_rate);

    // Active threshold from peak 10 ms stereo RMS.
    let win_10ms = ((0.010 * sr).round() as usize).max(1);
    let mut peak_10ms_rms = 0.0f64;
    for chunk in stereo.chunks(win_10ms) {
        let r = stereo_chunk_rms(chunk);
        if r > peak_10ms_rms {
            peak_10ms_rms = r;
        }
    }
    let abs_floor = 10.0f64.powf(cfg.active_floor_dbfs / 20.0);
    let rel_floor = peak_10ms_rms * 10.0f64.powf(cfg.active_rel_db / 20.0);
    let active_thresh = abs_floor.max(rel_floor);

    let mut active_energy = 0.0f64;
    let mut active_samples = 0usize;
    for chunk in stereo.chunks(win_10ms) {
        let r = stereo_chunk_rms(chunk);
        if r >= active_thresh {
            for &[l, r_ch] in chunk {
                active_energy += 0.5 * (f64::from(l).powi(2) + f64::from(r_ch).powi(2));
            }
            active_samples += chunk.len();
        }
    }
    if active_samples == 0 || peak_10ms_rms < abs_floor {
        return ContinuityReport::INVALID;
    }
    let active_rms = (active_energy / active_samples as f64).sqrt();

    // 1. Subsonic pop: 3-stage cascaded 2nd-order Butterworth LP at `subsonic_cutoff_hz`
    //    (flat below ~18 Hz for DC steps/thumps, ~18 dB rejection at Contrabass C1 32.7 Hz).
    let (subsonic_pop_db, subsonic_pop_at_s) = measure_subsonic_pop(
        stereo,
        sample_rate,
        cfg.subsonic_cutoff_hz,
        active_rms,
        &cfg.exclude_windows_s,
    );

    // 2. Click outlier ratio across active samples on each channel.
    let (click_outlier_ratio, click_outlier_at_s) =
        measure_click_outlier(stereo, sample_rate, active_thresh, cfg.click_rms_floor);

    // 3. Max 5 ms RMS upward/downward step inside continuous sustained segments.
    let (max_5ms_step_db, max_5ms_step_at_s) =
        measure_max_5ms_step(stereo, sample_rate, active_thresh, cfg);

    // 4. Sustained (>= 120 ms contiguous) low-clarity + high-flatness raucous share.
    let (raucous_share, active_frames, raucous_frames) =
        measure_raucous_share(stereo, sample_rate, active_thresh, cfg);

    ContinuityReport {
        subsonic_pop_db,
        subsonic_pop_at_s,
        click_outlier_ratio,
        click_outlier_at_s,
        max_5ms_step_db,
        max_5ms_step_at_s,
        raucous_share,
        active_frames,
        raucous_frames,
    }
}

fn measure_subsonic_pop(
    stereo: &[[f32; 2]],
    sample_rate: u32,
    cutoff_hz: f64,
    active_rms: f64,
    exclude_windows_s: &[(f64, f64)],
) -> (f64, f64) {
    let sr = f64::from(sample_rate);
    let norm_cut = (cutoff_hz / sr).clamp(1e-6, 0.45);
    let win_20ms = ((0.020 * sr).round() as usize).max(1).min(stereo.len());
    let mut peak_lp_rms = 0.0f64;
    let mut peak_at = 0usize;

    for ch in 0..2 {
        let mut s1 = ButterworthLp::new(norm_cut);
        let mut s2 = ButterworthLp::new(norm_cut);
        let mut s3 = ButterworthLp::new(norm_cut);
        let mut prefix_sq = Vec::with_capacity(stereo.len() + 1);
        prefix_sq.push(0.0f64);
        let mut acc = 0.0f64;
        for frame in stereo {
            let y = s3.process(s2.process(s1.process(f64::from(frame[ch]))));
            acc += y * y;
            prefix_sq.push(acc);
        }
        for end in win_20ms..=stereo.len() {
            let start = end - win_20ms;
            let t0 = start as f64 / sr;
            let t1 = end as f64 / sr;
            if exclude_windows_s
                .iter()
                .any(|&(ex0, ex1)| t1 > ex0 && t0 < ex1)
            {
                continue;
            }
            let e = (prefix_sq[end] - prefix_sq[start]).max(0.0);
            let r = (e / win_20ms as f64).sqrt();
            if r > peak_lp_rms {
                peak_lp_rms = r;
                peak_at = start + win_20ms / 2;
            }
        }
    }

    let db = if peak_lp_rms > 0.0 && active_rms > 0.0 {
        (20.0 * (peak_lp_rms / active_rms).log10()).max(DB_FLOOR)
    } else {
        DB_FLOOR
    };
    (db, peak_at as f64 / sr)
}

fn measure_click_outlier(
    stereo: &[[f32; 2]],
    sample_rate: u32,
    active_thresh: f64,
    rms_floor: f64,
) -> (f64, f64) {
    let sr = f64::from(sample_rate);
    let n = stereo.len();
    if n < 3 {
        return (0.0, 0.0);
    }
    let win_10ms = ((0.010 * sr).round() as usize).max(4);
    let half = win_10ms / 2;
    let mut max_ratio = 0.0f64;
    let mut max_at = 0usize;

    let mut prefix_sq = vec![0.0f64; n + 1];
    for ch in 0..2 {
        prefix_sq[0] = 0.0;
        for (i, frame) in stereo.iter().enumerate() {
            let x = f64::from(frame[ch]);
            prefix_sq[i + 1] = prefix_sq[i] + x * x;
        }
        for i in 2..n {
            let lo = i.saturating_sub(half);
            let hi = (i + half).min(n);
            let count = (hi - lo).max(1) as f64;
            let rms_10ms = ((prefix_sq[hi] - prefix_sq[lo]).max(0.0) / count).sqrt();
            if rms_10ms < active_thresh {
                continue;
            }
            let x0 = f64::from(stereo[i][ch]);
            let x1 = f64::from(stereo[i - 1][ch]);
            let x2 = f64::from(stereo[i - 2][ch]);
            let d2 = (x0 - 2.0 * x1 + x2).abs();
            let ratio = d2 / (rms_10ms + rms_floor);
            if ratio > max_ratio {
                max_ratio = ratio;
                max_at = i;
            }
        }
    }

    (max_ratio, max_at as f64 / sr)
}

fn measure_max_5ms_step(
    stereo: &[[f32; 2]],
    sample_rate: u32,
    active_thresh: f64,
    cfg: &ContinuityConfig,
) -> (f64, f64) {
    let sr = f64::from(sample_rate);
    let win_5ms = ((0.005 * sr).round() as usize).max(1);
    let grace_windows = (cfg.onset_grace_ms / 5.0).ceil().max(0.0) as usize;
    let mut max_step_db = 0.0f64;
    let mut max_at_s = 0.0f64;

    let mut prev_rms: Option<f64> = None;
    let mut active_run = 0usize;

    for (idx, chunk) in stereo.chunks(win_5ms).enumerate() {
        if chunk.len() < win_5ms / 2 {
            break;
        }
        let t0 = (idx * win_5ms) as f64 / sr;
        let t1 = (idx * win_5ms + chunk.len()) as f64 / sr;
        let rms = stereo_chunk_rms(chunk);

        if rms < active_thresh {
            prev_rms = None;
            active_run = 0;
            continue;
        }

        active_run += 1;
        if let Some(prev) = prev_rms {
            let prev_t0 = ((idx - 1) * win_5ms) as f64 / sr;
            let excluded = cfg
                .exclude_windows_s
                .iter()
                .any(|&(ex0, ex1)| t1 > ex0 && prev_t0 < ex1);
            if active_run > grace_windows + 1 && !excluded {
                let step = (20.0 * (rms / prev).log10()).abs();
                if step > max_step_db {
                    max_step_db = step;
                    max_at_s = t0;
                }
            }
        }
        prev_rms = Some(rms);
    }

    (max_step_db, max_at_s)
}

fn measure_raucous_share(
    stereo: &[[f32; 2]],
    sample_rate: u32,
    active_thresh: f64,
    cfg: &ContinuityConfig,
) -> (f64, usize, usize) {
    let sr = f64::from(sample_rate);
    let mono: Vec<f32> = stereo.iter().map(|&[l, r]| 0.5 * (l + r)).collect();
    // Size the window to hold >= 3 periods of the lowest tracked pitch (e.g. C1 = 32.7 Hz).
    let min_hz = cfg.f0_search.min_hz.max(20.0);
    let frame_len = ((3.1 / min_hz) * sr)
        .round()
        .max(0.064 * sr) as usize;
    let frame_len = frame_len.min(mono.len());
    if frame_len < 64 {
        return (f64::NAN, 0, 0);
    }
    let hop = ((0.020 * sr).round() as usize).max(1);
    let hop_ms = hop as f64 * 1000.0 / sr;
    let min_run_frames = (cfg.raucous_min_duration_ms / hop_ms).ceil().max(1.0) as usize;

    let fft_len = frame_len.next_power_of_two();
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(fft_len);
    let window = hann_window(frame_len);
    let mut input = fft.make_input_vec();
    let mut output = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();
    let bin_hz = sr / fft_len as f64;
    let lo_bin = ((150.0 / bin_hz).ceil() as usize).clamp(1, output.len().saturating_sub(1));
    let hi_bin = ((8000.0f64.min(0.45 * sr) / bin_hz).floor() as usize)
        .clamp(lo_bin, output.len().saturating_sub(1));

    let mut active_frames = 0usize;
    let mut raucous_frames = 0usize;
    let mut run = 0usize;

    let mut start = 0usize;
    while start + frame_len <= mono.len() {
        let frame = &mono[start..start + frame_len];
        let r = mono_rms(frame);
        if r >= active_thresh {
            active_frames += 1;
            let f0 = estimate_f0(frame, sample_rate, cfg.f0_search);
            let clarity = if f0.clarity.is_finite() {
                f0.clarity
            } else {
                0.0
            };

            for ((dst, &x), &w) in input.iter_mut().zip(frame).zip(&window) {
                *dst = f64::from(x) * w;
            }
            input[frame_len..].fill(0.0);
            fft.process_with_scratch(&mut input, &mut output, &mut scratch)
                .expect("FFT buffer sizes match plan");
            let flatness = magnitude_flatness(&output[lo_bin..=hi_bin]);

            if clarity < cfg.raucous_clarity_max && flatness > cfg.raucous_flatness_min {
                run += 1;
            } else {
                if run >= min_run_frames {
                    raucous_frames += run;
                }
                run = 0;
            }
        } else {
            if run >= min_run_frames {
                raucous_frames += run;
            }
            run = 0;
        }
        start += hop;
    }
    if run >= min_run_frames {
        raucous_frames += run;
    }

    let share = if active_frames > 0 {
        raucous_frames as f64 / active_frames as f64
    } else {
        f64::NAN
    };
    (share, active_frames, raucous_frames)
}

// ---------------------------------------------------------------------------
// 2. Spectral resonance & stereo imaging analysis
// ---------------------------------------------------------------------------

/// Output of [`analyze_resonance`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpectralResonanceReport {
    /// 95th-percentile peak-to-median prominence in `500–4000 Hz` (dB).
    /// High values reveal narrow metallic (`Q = 40..60`) ringing or comb spikes.
    pub peak_to_median_db: f64,
    /// Dry stereo Mid/Side energy ratio (dB); `> 0 dB` for mid-dominant solo imaging.
    pub mid_side_db: f64,
    /// Sub-`300 Hz` zero-lag L/R correlation (`-1..=1`, `NaN` when band is silent).
    pub low_coherence: f64,
    /// `1.5–6 kHz` zero-lag L/R correlation (`-1..=1`, `NaN` when band is silent).
    pub high_correlation: f64,
}

impl SpectralResonanceReport {
    const INVALID: Self = Self {
        peak_to_median_db: f64::NAN,
        mid_side_db: f64::NAN,
        low_coherence: f64::NAN,
        high_correlation: f64::NAN,
    };
}

/// Measures `500–4000 Hz` peak-to-median resonance prominence, dry Mid/Side
/// balance, and sub-300 Hz / 1.5–6 kHz stereo correlation.
pub fn analyze_resonance(stereo: &[[f32; 2]], sample_rate: u32) -> SpectralResonanceReport {
    if !is_valid_stereo(stereo, sample_rate) {
        return SpectralResonanceReport::INVALID;
    }
    let sr = f64::from(sample_rate);
    let n = stereo.len();

    // Dry Mid/Side energy ratio across the render.
    let (mut mid_power, mut side_power) = (0.0f64, 0.0f64);
    for &[l, r] in stereo {
        let (l, r) = (f64::from(l), f64::from(r));
        mid_power += (0.5 * (l + r)).powi(2);
        side_power += (0.5 * (l - r)).powi(2);
    }
    let combined_power = mid_power + side_power;
    if combined_power == 0.0 {
        return SpectralResonanceReport::INVALID;
    }
    let mid_side_db = (10.0 * (mid_power / side_power).log10()).clamp(DB_FLOOR, -DB_FLOOR);

    // STFT sized to ~42.7 ms at every sample rate (2048 @ 48 kHz, 4096 @ 96 kHz -> ~23.4 Hz/bin).
    let fft_len = ((0.0427 * sr).round() as usize)
        .next_power_of_two()
        .clamp(512, 8192);
    let window_len = fft_len.min(n);
    if window_len < 64 {
        return SpectralResonanceReport {
            peak_to_median_db: f64::NAN,
            mid_side_db,
            low_coherence: f64::NAN,
            high_correlation: f64::NAN,
        };
    }
    let hop = (window_len / 2).max(1);
    let window = hann_window(window_len);
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(fft_len);
    let bins = fft_len / 2 + 1;
    let bin_hz = sr / fft_len as f64;

    let mut in_l = fft.make_input_vec();
    let mut in_r = fft.make_input_vec();
    let mut out_l = fft.make_output_vec();
    let mut out_r = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();

    // Find peak frame RMS so silent gaps/tails are skipped from prominence stats.
    let mut frame_starts = Vec::new();
    let mut peak_frame_rms = 0.0f64;
    let mut start = 0usize;
    while start + window_len <= n {
        let r = stereo_chunk_rms(&stereo[start..start + window_len]);
        if r > peak_frame_rms {
            peak_frame_rms = r;
        }
        frame_starts.push((start, r));
        start += hop;
    }
    let active_thresh = (peak_frame_rms * 10.0f64.powf(-35.0 / 20.0)).max(1e-4);

    // Build 19 overlapped 1/3-octave bands spanning 500–4000 Hz (centers every
    // 1/6 octave, bandwidth +/- 1/6 octave). Using 1/3-octave bands ensures
    // normal harmonic spacing of pitched notes (up to high violin E5 = 659 Hz)
    // does not leave >50% of bands empty, while sharp metallic Q=40..60 modes
    // and comb spikes still stand out dramatically above the median band.
    const BANDS: usize = 19;
    let log_lo = 500.0f64.ln();
    let log_hi = 4000.0f64.min(0.45 * sr).ln();
    let half_bw = 2.0f64.powf(1.0 / 6.0);
    let band_ranges: Vec<(usize, usize)> = (0..BANDS)
        .map(|i| {
            let center = (log_lo + (i as f64 / (BANDS - 1) as f64) * (log_hi - log_lo)).exp();
            let lo = ((center / half_bw / bin_hz).floor() as usize).clamp(1, bins - 1);
            let hi = ((center * half_bw / bin_hz).ceil() as usize).clamp(lo, bins - 1);
            (lo, hi)
        })
        .collect();

    let mut frame_prominences = Vec::new();
    let mut band_db = Vec::with_capacity(BANDS);

    let mut ll = vec![0.0f64; bins];
    let mut rr = vec![0.0f64; bins];
    let mut lr = vec![Complex::new(0.0, 0.0); bins];

    for (pos, r) in frame_starts {
        let slice = &stereo[pos..pos + window_len];
        for (i, (&[l_s, r_s], &w)) in slice.iter().zip(&window).enumerate() {
            in_l[i] = f64::from(l_s) * w;
            in_r[i] = f64::from(r_s) * w;
        }
        in_l[window_len..].fill(0.0);
        in_r[window_len..].fill(0.0);
        fft.process_with_scratch(&mut in_l, &mut out_l, &mut scratch)
            .expect("FFT buffer sizes match plan");
        fft.process_with_scratch(&mut in_r, &mut out_r, &mut scratch)
            .expect("FFT buffer sizes match plan");

        for b in 0..bins {
            ll[b] += out_l[b].norm_sqr();
            rr[b] += out_r[b].norm_sqr();
            lr[b] += out_l[b] * out_r[b].conj();
        }

        if r < active_thresh {
            continue;
        }

        // Compute stereo-averaged band power density across 500–4000 Hz.
        band_db.clear();
        let mut peak_p = 0.0f64;
        for &(lo, hi) in &band_ranges {
            let mut sum = 0.0f64;
            for b in lo..=hi {
                sum += 0.5 * (out_l[b].norm_sqr() + out_r[b].norm_sqr());
            }
            let mean_p = sum / (hi - lo + 1) as f64;
            if mean_p > peak_p {
                peak_p = mean_p;
            }
            band_db.push(mean_p);
        }
        if peak_p <= 0.0 {
            continue;
        }
        // Floor empty bands at -60 dB re frame peak so deterministic signals
        // don't produce -inf medians from floating-point epsilon.
        let floor_p = peak_p * 1e-6;
        for p in &mut band_db {
            *p = 10.0 * p.max(floor_p).log10();
        }
        let peak_db = 10.0 * peak_p.log10();
        band_db.sort_by(f64::total_cmp);
        let med_db = percentile_sorted(&band_db, 0.5);
        frame_prominences.push(peak_db - med_db);
    }

    frame_prominences.sort_by(f64::total_cmp);
    let peak_to_median_db = percentile_sorted(&frame_prominences, 0.95);

    let band_corr = |low_hz: f64, high_hz: f64| -> f64 {
        let lo = ((low_hz / bin_hz).ceil() as usize).clamp(1, bins - 1);
        let hi = ((high_hz.min(0.48 * sr) / bin_hz).floor() as usize).clamp(lo, bins - 1);
        let (mut cross_re, mut pl, mut pr) = (0.0, 0.0, 0.0);
        for b in lo..=hi {
            cross_re += lr[b].re;
            pl += ll[b];
            pr += rr[b];
        }
        if pl > 0.0 && pr > 0.0 {
            (cross_re / (pl * pr).sqrt()).clamp(-1.0, 1.0)
        } else {
            f64::NAN
        }
    };

    let low_coherence = band_corr(25.0, 300.0);
    let high_correlation = band_corr(1500.0, 6000.0);

    SpectralResonanceReport {
        peak_to_median_db,
        mid_side_db,
        low_coherence,
        high_correlation,
    }
}

// ---------------------------------------------------------------------------
// 3. Sample-rate parity (48 kHz vs 96 kHz)
// ---------------------------------------------------------------------------

/// Output of [`check_sample_rate_parity`] / [`check_sample_rate_parity_at`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampleRateParityReport {
    /// Median tracked fundamental frequency in the 48 kHz render (Hz).
    pub f0_48k_hz: f64,
    /// Median tracked fundamental frequency in the 96 kHz render (Hz).
    pub f0_96k_hz: f64,
    /// Signed fundamental pitch difference `1200 * log2(f0_96k / f0_48k)` (cents).
    pub pitch_diff_cents: f64,
    /// Shared-band (`20 Hz–20 kHz`) spectral centroid of the 48 kHz render (Hz).
    pub centroid_48k_hz: f64,
    /// Shared-band (`20 Hz–20 kHz`) spectral centroid of the 96 kHz render (Hz).
    pub centroid_96k_hz: f64,
    /// Spectral centroid ratio `100 * (centroid_96k / centroid_48k)` (`%`; `100.0` = identical).
    pub centroid_ratio_pct: f64,
    /// Absolute spectral centroid shift `|centroid_96k - centroid_48k| / centroid_48k * 100` (`%`).
    pub centroid_diff_pct: f64,
    /// Dominant 1/3-octave smoothed resonance peak in `150–6000 Hz` at 48 kHz (Hz).
    pub dominant_peak_48k_hz: f64,
    /// Dominant 1/3-octave smoothed resonance peak in `150–6000 Hz` at 96 kHz (Hz).
    pub dominant_peak_96k_hz: f64,
    /// Dominant resonance peak frequency shift `|peak_96k - peak_48k| / peak_48k * 100` (`%`).
    pub resonance_peak_shift_pct: f64,
}

impl SampleRateParityReport {
    const INVALID: Self = Self {
        f0_48k_hz: f64::NAN,
        f0_96k_hz: f64::NAN,
        pitch_diff_cents: f64::NAN,
        centroid_48k_hz: f64::NAN,
        centroid_96k_hz: f64::NAN,
        centroid_ratio_pct: f64::NAN,
        centroid_diff_pct: f64::NAN,
        dominant_peak_48k_hz: f64::NAN,
        dominant_peak_96k_hz: f64::NAN,
        resonance_peak_shift_pct: f64::NAN,
    };
}

/// Compares `48 kHz` and `96 kHz` renders of the same gesture for pitch,
/// spectral centroid, and dominant resonance peak parity.
pub fn check_sample_rate_parity(
    render_48k: &[[f32; 2]],
    render_96k: &[[f32; 2]],
) -> SampleRateParityReport {
    check_sample_rate_parity_at(render_48k, 48_000, render_96k, 96_000)
}

/// Compares renders at two arbitrary sample rates (`sr_a` and `sr_b`).
pub fn check_sample_rate_parity_at(
    render_a: &[[f32; 2]],
    sr_a: u32,
    render_b: &[[f32; 2]],
    sr_b: u32,
) -> SampleRateParityReport {
    if !is_valid_stereo(render_a, sr_a) || !is_valid_stereo(render_b, sr_b) {
        return SampleRateParityReport::INVALID;
    }

    let shared_max_hz = 20_000.0f64
        .min(0.45 * f64::from(sr_a))
        .min(0.45 * f64::from(sr_b));

    let f0_a = median_active_f0(render_a, sr_a);
    let f0_b = median_active_f0(render_b, sr_b);
    let pitch_diff_cents = if f0_a > 0.0 && f0_b > 0.0 && f0_a.is_finite() && f0_b.is_finite() {
        1200.0 * (f0_b / f0_a).log2()
    } else {
        f64::NAN
    };

    let spec_a = active_welch_power(render_a, sr_a);
    let spec_b = active_welch_power(render_b, sr_b);

    let centroid_a = spectral_centroid(&spec_a.power, spec_a.bin_hz, 20.0, shared_max_hz);
    let centroid_b = spectral_centroid(&spec_b.power, spec_b.bin_hz, 20.0, shared_max_hz);
    let (centroid_ratio_pct, centroid_diff_pct) =
        if centroid_a > 0.0 && centroid_b > 0.0 && centroid_a.is_finite() && centroid_b.is_finite()
        {
            (
                100.0 * (centroid_b / centroid_a),
                100.0 * ((centroid_b - centroid_a) / centroid_a).abs(),
            )
        } else {
            (f64::NAN, f64::NAN)
        };

    let peak_a = dominant_envelope_peak_hz(&spec_a.power, spec_a.bin_hz, 150.0, 6000.0);
    let peak_b = dominant_envelope_peak_hz(&spec_b.power, spec_b.bin_hz, 150.0, 6000.0);
    let resonance_peak_shift_pct =
        if peak_a > 0.0 && peak_b > 0.0 && peak_a.is_finite() && peak_b.is_finite() {
            100.0 * ((peak_b - peak_a) / peak_a).abs()
        } else {
            f64::NAN
        };

    SampleRateParityReport {
        f0_48k_hz: f0_a,
        f0_96k_hz: f0_b,
        pitch_diff_cents,
        centroid_48k_hz: centroid_a,
        centroid_96k_hz: centroid_b,
        centroid_ratio_pct,
        centroid_diff_pct,
        dominant_peak_48k_hz: peak_a,
        dominant_peak_96k_hz: peak_b,
        resonance_peak_shift_pct,
    }
}

fn median_active_f0(stereo: &[[f32; 2]], sample_rate: u32) -> f64 {
    let sr = f64::from(sample_rate);
    let mono: Vec<f32> = stereo.iter().map(|&[l, r]| 0.5 * (l + r)).collect();
    let search = F0Search {
        min_hz: 28.0,
        max_hz: 4500.0,
    };
    let frame_len = ((0.110 * sr).round() as usize).clamp(64, mono.len());
    let hop = ((0.025 * sr).round() as usize).max(1);

    let mut peak_rms = 0.0f64;
    let mut start = 0usize;
    while start + frame_len <= mono.len() {
        peak_rms = peak_rms.max(mono_rms(&mono[start..start + frame_len]));
        start += hop;
    }
    let thresh = (peak_rms * 10.0f64.powf(-30.0 / 20.0)).max(1e-4);

    let mut pitches = Vec::new();
    start = 0;
    while start + frame_len <= mono.len() {
        let frame = &mono[start..start + frame_len];
        if mono_rms(frame) >= thresh {
            let est = estimate_f0(frame, sample_rate, search);
            if est.hz.is_finite() && est.clarity >= 0.70 {
                pitches.push(est.hz);
            }
        }
        start += hop;
    }
    pitches.sort_by(f64::total_cmp);
    percentile_sorted(&pitches, 0.5)
}

struct WelchPower {
    power: Vec<f64>,
    bin_hz: f64,
}

fn active_welch_power(stereo: &[[f32; 2]], sample_rate: u32) -> WelchPower {
    let sr = f64::from(sample_rate);
    // ~85.3 ms window across all sample rates -> matched ~11.72 Hz bin spacing.
    let fft_len = ((0.08533 * sr).round() as usize)
        .next_power_of_two()
        .clamp(1024, 16_384);
    let window_len = fft_len.min(stereo.len());
    let bin_hz = sr / fft_len as f64;
    let bins = fft_len / 2 + 1;
    let mut power = vec![0.0f64; bins];
    if window_len < 32 {
        return WelchPower { power, bin_hz };
    }

    let hop = (window_len / 2).max(1);
    let mut peak_rms = 0.0f64;
    let mut pos = 0usize;
    while pos + window_len <= stereo.len() {
        peak_rms = peak_rms.max(stereo_chunk_rms(&stereo[pos..pos + window_len]));
        pos += hop;
    }
    let thresh = (peak_rms * 10.0f64.powf(-35.0 / 20.0)).max(1e-5);

    let window = hann_window(window_len);
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(fft_len);
    let mut input = fft.make_input_vec();
    let mut output = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();

    let mut frames = 0usize;
    pos = 0;
    while pos + window_len <= stereo.len() {
        let slice = &stereo[pos..pos + window_len];
        if stereo_chunk_rms(slice) >= thresh {
            for ch in 0..2 {
                for (i, (frame, &w)) in slice.iter().zip(&window).enumerate() {
                    input[i] = f64::from(frame[ch]) * w;
                }
                input[window_len..].fill(0.0);
                fft.process_with_scratch(&mut input, &mut output, &mut scratch)
                    .expect("FFT buffer sizes match plan");
                for (dst, c) in power.iter_mut().zip(&output) {
                    *dst += c.norm_sqr();
                }
            }
            frames += 1;
        }
        pos += hop;
    }
    if frames > 0 {
        let scale = 1.0 / (2.0 * frames as f64);
        for p in &mut power {
            *p *= scale;
        }
    }
    WelchPower { power, bin_hz }
}

fn spectral_centroid(power: &[f64], bin_hz: f64, lo_hz: f64, hi_hz: f64) -> f64 {
    if power.is_empty() || bin_hz <= 0.0 {
        return f64::NAN;
    }
    let lo = ((lo_hz / bin_hz).ceil() as usize).clamp(1, power.len() - 1);
    let hi = ((hi_hz / bin_hz).floor() as usize).clamp(lo, power.len() - 1);
    let (mut num, mut den) = (0.0f64, 0.0f64);
    for (b, &p) in power.iter().enumerate().take(hi + 1).skip(lo) {
        let w = p.max(0.0);
        num += (b as f64 * bin_hz) * w;
        den += w;
    }
    if den > 0.0 { num / den } else { f64::NAN }
}

/// Dominant resonance peak found on a 1/3-octave log-frequency smoothed power
/// envelope over `[lo_hz, hi_hz]` (immune to narrow harmonic-tie flips while
/// faithfully tracking formant / filter cutoff shifts).
fn dominant_envelope_peak_hz(power: &[f64], bin_hz: f64, lo_hz: f64, hi_hz: f64) -> f64 {
    if power.len() < 4 || bin_hz <= 0.0 || hi_hz <= lo_hz {
        return f64::NAN;
    }
    const STEPS: usize = 96;
    let log_lo = lo_hz.ln();
    let log_hi = hi_hz.ln();
    let half_band = 2.0f64.powf(1.0 / 6.0); // +/- 1/6 octave = 1/3-octave smoothing

    let mut freqs = [0.0f64; STEPS];
    let mut env = [0.0f64; STEPS];
    let mut best_idx = 0usize;
    let mut best_val = 0.0f64;

    for i in 0..STEPS {
        let frac = i as f64 / (STEPS - 1) as f64;
        let center = (log_lo + frac * (log_hi - log_lo)).exp();
        freqs[i] = center;
        let b_lo = ((center / half_band / bin_hz).floor() as usize).clamp(1, power.len() - 1);
        let b_hi = ((center * half_band / bin_hz).ceil() as usize).clamp(b_lo, power.len() - 1);
        let sum: f64 = power[b_lo..=b_hi].iter().sum();
        let mean_p = sum / (b_hi - b_lo + 1) as f64;
        env[i] = mean_p;
        if mean_p > best_val {
            best_val = mean_p;
            best_idx = i;
        }
    }
    if best_val <= 0.0 {
        return f64::NAN;
    }
    // Parabolic refinement in log-frequency space when interior peak.
    if best_idx > 0 && best_idx + 1 < STEPS {
        let y0 = env[best_idx - 1].max(1e-30).ln();
        let y1 = env[best_idx].max(1e-30).ln();
        let y2 = env[best_idx + 1].max(1e-30).ln();
        let den = y0 - 2.0 * y1 + y2;
        if den < 0.0 {
            let delta = (0.5 * (y0 - y2) / den).clamp(-0.5, 0.5);
            let frac = (best_idx as f64 + delta) / (STEPS - 1) as f64;
            return (log_lo + frac * (log_hi - log_lo)).exp();
        }
    }
    freqs[best_idx]
}

// ---------------------------------------------------------------------------
// 4. Control-rate sweep zipper analysis
// ---------------------------------------------------------------------------

/// Output of [`analyze_sweep_zipper`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SweepZipperReport {
    /// Worst non-harmonic sideband amplitude above `1.5 kHz` relative to the
    /// strongest harmonic carrier (`dBc`; healthy `<= -55 dBc`).
    pub worst_sideband_dbc: f64,
    /// Frequency (Hz) of the worst non-harmonic sideband above `1.5 kHz`.
    pub worst_sideband_hz: f64,
    /// Total non-harmonic RMS power above `1.5 kHz` relative to carrier power (`dBc`).
    pub inharmonic_floor_dbc: f64,
    /// Fraction of bins above `1.5 kHz` that lay outside harmonic guard masks.
    pub analyzed_fraction: f64,
}

impl SweepZipperReport {
    const INVALID: Self = Self {
        worst_sideband_dbc: f64::NAN,
        worst_sideband_hz: f64::NAN,
        inharmonic_floor_dbc: f64::NAN,
        analyzed_fraction: 0.0,
    };
}

/// Checks a slowly modulated mono sustain (e.g., slow vibrato or contact/gain
/// sweep) for non-harmonic control-rate staircase sidebands above `1.5 kHz`.
pub fn analyze_sweep_zipper(
    mono: &[f32],
    sample_rate: u32,
    f0_hz: f64,
) -> SweepZipperReport {
    if sample_rate == 0
        || mono.len() < 256
        || !f0_hz.is_finite()
        || f0_hz <= 0.0
        || !mono.iter().all(|s| s.is_finite())
    {
        return SweepZipperReport::INVALID;
    }
    let sr = f64::from(sample_rate);
    // ~170 ms Blackman-Harris frames (8192 @ 48 kHz, 16384 @ 96 kHz -> ~5.86 Hz/bin,
    // sidelobes < -92 dB so low harmonics never leak into high-frequency sidebands).
    let fft_len = ((0.1707 * sr).round() as usize)
        .next_power_of_two()
        .clamp(1024, 16_384);
    let window_len = fft_len.min(mono.len());
    let hop = (window_len / 2).max(1);
    let window = blackman_harris_window(window_len);
    let win_sum: f64 = window.iter().sum();

    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(fft_len);
    let bins = fft_len / 2 + 1;
    let bin_hz = sr / fft_len as f64;
    let mut input = fft.make_input_vec();
    let mut output = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();

    // Welch-average power across frames (coherent staircase tones persist,
    // random broadband noise variance shrinks cleanly).
    let mut avg_power = vec![0.0f64; bins];
    let mut frames = 0usize;
    let mut pos = 0usize;
    loop {
        let slice = &mono[pos..pos + window_len];
        for (i, (&x, &w)) in slice.iter().zip(&window).enumerate() {
            input[i] = f64::from(x) * w;
        }
        input[window_len..].fill(0.0);
        fft.process_with_scratch(&mut input, &mut output, &mut scratch)
            .expect("FFT buffer sizes match plan");
        let norm = 2.0 / win_sum.max(1e-12);
        for (dst, c) in avg_power.iter_mut().zip(&output) {
            let amp = c.norm() * norm;
            *dst += amp * amp;
        }
        frames += 1;
        if pos + window_len >= mono.len() {
            break;
        }
        pos = (pos + hop).min(mono.len() - window_len);
    }
    if frames == 0 {
        return SweepZipperReport::INVALID;
    }
    for p in &mut avg_power {
        *p /= frames as f64;
    }

    // Build harmonic guard mask allowing for slow vibrato (+/- 30 cents ~ 1.8%)
    // and Blackman-Harris main lobe (~4 bins), while leaving >= 36% of each
    // inter-harmonic span open to catch staircase sidebands.
    let mut harmonic_mask = vec![false; bins];
    let max_k = ((0.48 * sr) / f0_hz).floor() as usize;
    let mut carrier_power = 0.0f64;
    for k in 1..=max_k {
        let fk = k as f64 * f0_hz;
        let half_w = (4.5 * bin_hz).max(0.020 * fk).min(0.32 * f0_hz);
        let lo = (((fk - half_w) / bin_hz).floor().max(1.0) as usize).min(bins - 1);
        let hi = (((fk + half_w) / bin_hz).ceil().max(1.0) as usize).min(bins - 1);
        let mut partial_peak = 0.0f64;
        for b in lo..=hi {
            harmonic_mask[b] = true;
            if avg_power[b] > partial_peak {
                partial_peak = avg_power[b];
            }
        }
        if partial_peak > carrier_power {
            carrier_power = partial_peak;
        }
    }
    if carrier_power <= 0.0 {
        return SweepZipperReport::INVALID;
    }

    let first_bin = ((1500.0 / bin_hz).ceil() as usize).clamp(1, bins - 1);
    let last_bin = ((0.48 * sr / bin_hz).floor() as usize).clamp(first_bin, bins - 1);
    let mut total_bins = 0usize;
    let mut unmasked_bins = 0usize;
    let mut worst_power = 0.0f64;
    let mut worst_bin = first_bin;
    let mut residual_power = 0.0f64;

    for b in first_bin..=last_bin {
        total_bins += 1;
        if !harmonic_mask[b] {
            unmasked_bins += 1;
            let p = avg_power[b];
            residual_power += p;
            if p > worst_power {
                worst_power = p;
                worst_bin = b;
            }
        }
    }

    let worst_sideband_dbc = if worst_power > 0.0 {
        (10.0 * (worst_power / carrier_power).log10()).max(DB_FLOOR)
    } else {
        DB_FLOOR
    };
    let inharmonic_floor_dbc = if residual_power > 0.0 {
        (10.0 * (residual_power / carrier_power).log10()).max(DB_FLOOR)
    } else {
        DB_FLOOR
    };

    SweepZipperReport {
        worst_sideband_dbc,
        worst_sideband_hz: worst_bin as f64 * bin_hz,
        inharmonic_floor_dbc,
        analyzed_fraction: if total_bins > 0 {
            unmasked_bins as f64 / total_bins as f64
        } else {
            0.0
        },
    }
}

// ---------------------------------------------------------------------------
// 5. Thresholds, Verdict, and GateMetric export
// ---------------------------------------------------------------------------

/// Composable pass/fail bounds for physical-modeling lint reports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysLintThresholds {
    /// Ceiling on peak `< 25 Hz` subsonic pop energy ratio (dB re active RMS).
    pub max_subsonic_pop_db: f64,
    /// Ceiling on active-frame 2nd-difference click outlier ratio.
    pub max_click_outlier_ratio: f64,
    /// Ceiling on 5 ms RMS step inside continuous sustained segments (dB).
    pub max_5ms_step_db: f64,
    /// Ceiling on fraction of active frames in sustained (`>= 120 ms`) raucous scrape.
    pub max_raucous_share: f64,
    /// Ceiling on 95th-percentile `500–4000 Hz` peak-to-median prominence (dB).
    pub max_peak_to_median_db: f64,
    /// Floor on dry stereo Mid/Side ratio (dB); `> 0 dB` for solo imaging.
    pub min_mid_side_db: f64,
    /// Optional floor on sub-`300 Hz` L/R correlation (`-1..=1`).
    pub min_low_coherence: Option<f64>,
    /// Optional ceiling on `1.5–6 kHz` L/R correlation (`-1..=1`).
    pub max_high_correlation: Option<f64>,
    /// Ceiling on `|pitch_diff_cents|` between `48 kHz` and `96 kHz` renders (cents).
    pub max_sr_pitch_diff_cents: f64,
    /// Ceiling on spectral centroid shift between `48 kHz` and `96 kHz` (`%`).
    pub max_sr_centroid_diff_pct: f64,
    /// Ceiling on dominant resonance peak shift between `48 kHz` and `96 kHz` (`%`).
    pub max_sr_resonance_shift_pct: f64,
    /// Ceiling on control-rate zipper sidebands above `1.5 kHz` (`dBc`).
    pub max_zipper_sideband_dbc: f64,
}

impl Default for PhysLintThresholds {
    fn default() -> Self {
        Self {
            max_subsonic_pop_db: -8.0,
            max_click_outlier_ratio: 4.0,
            max_5ms_step_db: 12.0,
            max_raucous_share: 0.05,
            max_peak_to_median_db: 36.0,
            min_mid_side_db: 0.0,
            min_low_coherence: Some(0.50),
            max_high_correlation: None,
            max_sr_pitch_diff_cents: 8.0,
            max_sr_centroid_diff_pct: 12.0,
            max_sr_resonance_shift_pct: 12.0,
            max_zipper_sideband_dbc: -55.0,
        }
    }
}

/// Combined verdict over any subset of physical-modeling lint reports.
#[derive(Clone, Debug, PartialEq)]
pub struct PhysLintVerdict {
    pub continuity: Option<ContinuityReport>,
    pub resonance: Option<SpectralResonanceReport>,
    pub sample_rate_parity: Option<SampleRateParityReport>,
    pub sweep_zipper: Option<SweepZipperReport>,
    pub thresholds: PhysLintThresholds,
}

impl PhysLintVerdict {
    pub fn new(thresholds: PhysLintThresholds) -> Self {
        Self {
            continuity: None,
            resonance: None,
            sample_rate_parity: None,
            sweep_zipper: None,
            thresholds,
        }
    }

    pub fn with_continuity(mut self, report: ContinuityReport) -> Self {
        self.continuity = Some(report);
        self
    }

    pub fn with_resonance(mut self, report: SpectralResonanceReport) -> Self {
        self.resonance = Some(report);
        self
    }

    pub fn with_sample_rate_parity(mut self, report: SampleRateParityReport) -> Self {
        self.sample_rate_parity = Some(report);
        self
    }

    pub fn with_sweep_zipper(mut self, report: SweepZipperReport) -> Self {
        self.sweep_zipper = Some(report);
        self
    }

    /// Evaluates every populated lint report against [`Self::thresholds`] and
    /// emits typed [`GateMetric`] records.
    pub fn to_gate_metrics(&self, target: &str) -> Vec<GateMetric> {
        let mut metrics = Vec::new();
        let t = self.thresholds;

        if let Some(c) = self.continuity {
            metrics.push(bound_metric(
                "phys_lint.continuity.subsonic_pop_db",
                target,
                None,
                c.subsonic_pop_db,
                &GateBound::Ceiling {
                    max: t.max_subsonic_pop_db,
                    inclusive: true,
                },
            ));
            metrics.push(bound_metric(
                "phys_lint.continuity.click_outlier_ratio",
                target,
                None,
                c.click_outlier_ratio,
                &GateBound::Ceiling {
                    max: t.max_click_outlier_ratio,
                    inclusive: true,
                },
            ));
            metrics.push(bound_metric(
                "phys_lint.continuity.max_5ms_step_db",
                target,
                None,
                c.max_5ms_step_db,
                &GateBound::Ceiling {
                    max: t.max_5ms_step_db,
                    inclusive: true,
                },
            ));
            metrics.push(bound_metric(
                "phys_lint.continuity.raucous_share",
                target,
                None,
                c.raucous_share,
                &GateBound::Ceiling {
                    max: t.max_raucous_share,
                    inclusive: true,
                },
            ));
        }

        if let Some(r) = self.resonance {
            metrics.push(bound_metric(
                "phys_lint.resonance.peak_to_median_db",
                target,
                None,
                r.peak_to_median_db,
                &GateBound::Ceiling {
                    max: t.max_peak_to_median_db,
                    inclusive: true,
                },
            ));
            metrics.push(bound_metric(
                "phys_lint.resonance.mid_side_db",
                target,
                None,
                r.mid_side_db,
                &GateBound::Floor {
                    min: t.min_mid_side_db,
                    inclusive: false,
                },
            ));
            if let Some(min_low) = t.min_low_coherence {
                metrics.push(bound_metric(
                    "phys_lint.resonance.low_coherence",
                    target,
                    None,
                    r.low_coherence,
                    &GateBound::Floor {
                        min: min_low,
                        inclusive: true,
                    },
                ));
            }
            if let Some(max_hi) = t.max_high_correlation {
                metrics.push(bound_metric(
                    "phys_lint.resonance.high_correlation",
                    target,
                    None,
                    r.high_correlation,
                    &GateBound::Ceiling {
                        max: max_hi,
                        inclusive: true,
                    },
                ));
            }
        }

        if let Some(p) = self.sample_rate_parity {
            metrics.push(bound_metric(
                "phys_lint.sr_parity.pitch_diff_cents",
                target,
                None,
                p.pitch_diff_cents.abs(),
                &GateBound::Ceiling {
                    max: t.max_sr_pitch_diff_cents,
                    inclusive: true,
                },
            ));
            metrics.push(bound_metric(
                "phys_lint.sr_parity.centroid_diff_pct",
                target,
                None,
                p.centroid_diff_pct,
                &GateBound::Ceiling {
                    max: t.max_sr_centroid_diff_pct,
                    inclusive: true,
                },
            ));
            metrics.push(bound_metric(
                "phys_lint.sr_parity.resonance_peak_shift_pct",
                target,
                None,
                p.resonance_peak_shift_pct,
                &GateBound::Ceiling {
                    max: t.max_sr_resonance_shift_pct,
                    inclusive: true,
                },
            ));
        }

        if let Some(z) = self.sweep_zipper {
            metrics.push(bound_metric(
                "phys_lint.sweep_zipper.worst_sideband_dbc",
                target,
                None,
                z.worst_sideband_dbc,
                &GateBound::Ceiling {
                    max: t.max_zipper_sideband_dbc,
                    inclusive: true,
                },
            ));
        }

        metrics
    }

    /// Returns all failing metrics for `target`.
    pub fn failed_metrics(&self, target: &str) -> Vec<GateMetric> {
        self.to_gate_metrics(target)
            .into_iter()
            .filter(|m| m.severity == GateSeverity::Fail)
            .collect()
    }

    /// True when every evaluated metric passes.
    pub fn passed(&self) -> bool {
        self.to_gate_metrics("lint")
            .iter()
            .all(|m| m.severity != GateSeverity::Fail)
    }
}

// ---------------------------------------------------------------------------
// Internal DSP utilities
// ---------------------------------------------------------------------------

fn is_valid_stereo(stereo: &[[f32; 2]], sample_rate: u32) -> bool {
    sample_rate > 0
        && !stereo.is_empty()
        && stereo
            .iter()
            .all(|&[l, r]| l.is_finite() && r.is_finite())
}

fn stereo_chunk_rms(chunk: &[[f32; 2]]) -> f64 {
    if chunk.is_empty() {
        return 0.0;
    }
    let power: f64 = chunk
        .iter()
        .map(|&[l, r]| 0.5 * (f64::from(l).powi(2) + f64::from(r).powi(2)))
        .sum();
    (power / chunk.len() as f64).sqrt()
}

fn mono_rms(signal: &[f32]) -> f64 {
    if signal.is_empty() {
        return 0.0;
    }
    let power: f64 = signal.iter().map(|&x| f64::from(x).powi(2)).sum();
    (power / signal.len() as f64).sqrt()
}

fn hann_window(len: usize) -> Vec<f64> {
    if len <= 1 {
        return vec![1.0; len];
    }
    (0..len)
        .map(|i| 0.5 - 0.5 * (TAU * i as f64 / len as f64).cos())
        .collect()
}

fn blackman_harris_window(len: usize) -> Vec<f64> {
    if len <= 1 {
        return vec![1.0; len];
    }
    (0..len)
        .map(|i| {
            let t = TAU * i as f64 / len as f64;
            0.35875 - 0.48829 * t.cos() + 0.14128 * (2.0 * t).cos() - 0.01168 * (3.0 * t).cos()
        })
        .collect()
}

fn magnitude_flatness(bins: &[Complex<f64>]) -> f64 {
    if bins.is_empty() {
        return 0.0;
    }
    let mut log_sum = 0.0f64;
    let mut lin_sum = 0.0f64;
    for c in bins {
        let mag = c.norm().max(1e-18);
        log_sum += mag.ln();
        lin_sum += mag;
    }
    let n = bins.len() as f64;
    let arith = lin_sum / n;
    if arith <= 0.0 {
        0.0
    } else {
        ((log_sum / n).exp() / arith).clamp(0.0, 1.0)
    }
}

fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let at = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = at.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (at - lo as f64)
}

#[derive(Clone, Copy)]
struct ButterworthLp {
    b0: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl ButterworthLp {
    fn new(normalized_cutoff: f64) -> Self {
        let k = (PI * normalized_cutoff).tan();
        let k2 = k * k;
        let norm = (1.0 + SQRT_2 * k + k2).recip();
        Self {
            b0: k2 * norm,
            a1: 2.0 * (k2 - 1.0) * norm,
            a2: (1.0 - SQRT_2 * k + k2) * norm,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = 2.0 * self.b0 * x - self.a1 * y + self.z2;
        self.z2 = self.b0 * x - self.a2 * y;
        y
    }
}

// ---------------------------------------------------------------------------
// Synthetic unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;

    /// Deterministic xorshift64 noise in [-1, 1].
    struct Rng(u64);
    impl Rng {
        fn next_f64(&mut self) -> f64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            ((x >> 11) as f64 / ((1u64 << 53) as f64)) * 2.0 - 1.0
        }
    }

    /// Clean bandlimited acoustic-like bowed/wind waveform: harmonic series
    /// with gentle 1/k^1.2 rolloff, smooth 60 ms attack/release, subtle natural
    /// breath/rosin bed (-30 dB), and mid-dominant stereo spread.
    fn clean_acoustic_stereo(seconds: f64, sample_rate: u32, f0_hz: f64) -> Vec<[f32; 2]> {
        let sr = f64::from(sample_rate);
        let n = (seconds * sr).round() as usize;
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut out = Vec::with_capacity(n);
        let max_k = ((0.40 * sr) / f0_hz).floor().min(20.0) as usize;
        let attack = 0.060 * sr;
        let release_start = (n as f64 - 0.140 * sr).max(attack);
        let release_tau = 0.045 * sr;
        // Keep broadband noise spectral density invariant across sample rates.
        let noise_gain = 0.006 * (sr / 48_000.0).sqrt();

        for i in 0..n {
            let t = i as f64 / sr;
            let env_in = (i as f64 / attack).min(1.0);
            let env_out = if (i as f64) > release_start {
                (-(i as f64 - release_start) / release_tau).exp()
            } else {
                1.0
            };
            let env = (env_in * env_out).clamp(0.0, 1.0);
            let mut mid = 0.0f64;
            let mut side = 0.0f64;
            for k in 1..=max_k {
                let fk = k as f64 * f0_hz;
                // Gentle broad wood-like body tilt peaking softly around 750 Hz.
                let body = 1.0 / (1.0 + ((fk - 750.0) / 900.0).powi(2)).sqrt();
                let amp = 0.25 * body / (k as f64).powf(1.15);
                let s = amp * (TAU * fk * t).sin();
                mid += s;
                if fk > 600.0 {
                    side += 0.12 * amp * (TAU * fk * t + 0.35 * k as f64).sin();
                }
            }
            // Subtle natural rosin/air noise bed (~-32 dB).
            let noise_l = noise_gain * rng.next_f64();
            let noise_r = noise_gain * rng.next_f64();
            let l = ((mid + side + noise_l) * env) as f32;
            let r = ((mid - side + noise_r) * env) as f32;
            out.push([l, r]);
        }
        out
    }

    #[test]
    fn clean_bandlimited_acoustic_waveform_passes_all_lints() {
        let render_48k = clean_acoustic_stereo(1.5, 48_000, 293.66);
        let render_96k = clean_acoustic_stereo(1.5, 96_000, 293.66);

        let continuity = analyze_continuity(&render_48k, 48_000, &ContinuityConfig::default());
        let resonance = analyze_resonance(&render_48k, 48_000);
        let parity = check_sample_rate_parity(&render_48k, &render_96k);

        // Smooth slowly-modulated mono sustain (no staircase).
        let mono_sweep: Vec<f32> = (0..SR as usize * 2)
            .map(|i| {
                let t = i as f64 / f64::from(SR);
                let amp = 0.35 + 0.15 * (TAU * 0.7 * t).sin();
                (amp * (TAU * 440.0 * t).sin() + 0.15 * amp * (TAU * 880.0 * t).sin()) as f32
            })
            .collect();
        let zipper = analyze_sweep_zipper(&mono_sweep, SR, 440.0);

        let verdict = PhysLintVerdict::new(PhysLintThresholds::default())
            .with_continuity(continuity)
            .with_resonance(resonance)
            .with_sample_rate_parity(parity)
            .with_sweep_zipper(zipper);

        let failed = verdict.failed_metrics("synthetic.clean");
        assert!(
            failed.is_empty(),
            "clean acoustic waveform should pass all lints, failed: {failed:#?}\n\
             continuity={continuity:#?}\nresonance={resonance:#?}\nparity={parity:#?}\nzipper={zipper:#?}"
        );
        assert!(verdict.passed());
    }

    #[test]
    fn catches_dc_step_subsonic_pop() {
        let mut stereo = clean_acoustic_stereo(1.2, SR, 440.0);
        // Inject a 35 ms DC / subsonic thump at t = 0.6s (simulating a pp->ff rebow DC pop).
        let start = (0.60 * SR as f64) as usize;
        let len = (0.035 * SR as f64) as usize;
        for i in 0..len {
            let bump = 0.22 * (PI * i as f64 / len as f64).sin() as f32;
            stereo[start + i][0] += bump;
            stereo[start + i][1] += bump;
        }
        let report = analyze_continuity(&stereo, SR, &ContinuityConfig::default());
        assert!(
            report.subsonic_pop_db > -6.0,
            "DC step pop must be caught: got {:.2} dB",
            report.subsonic_pop_db
        );
        let verdict = PhysLintVerdict::new(PhysLintThresholds::default()).with_continuity(report);
        assert!(
            verdict
                .failed_metrics("dc_pop")
                .iter()
                .any(|m| m.gate_id == "phys_lint.continuity.subsonic_pop_db"),
            "subsonic_pop_db gate should fail"
        );
    }

    #[test]
    fn catches_single_sample_click_and_waveform_tear() {
        let mut stereo = clean_acoustic_stereo(1.0, SR, 330.0);
        // Inject a 1-sample spike at t = 0.5s.
        let at = (0.50 * SR as f64) as usize;
        stereo[at][0] += 0.65;
        let report = analyze_continuity(&stereo, SR, &ContinuityConfig::default());
        assert!(
            report.click_outlier_ratio > 6.0,
            "1-sample click must be caught: got {:.2}",
            report.click_outlier_ratio
        );
        let verdict = PhysLintVerdict::new(PhysLintThresholds::default()).with_continuity(report);
        assert!(
            verdict
                .failed_metrics("click")
                .iter()
                .any(|m| m.gate_id == "phys_lint.continuity.click_outlier_ratio"),
            "click_outlier_ratio gate should fail"
        );
    }

    #[test]
    fn catches_abrupt_5ms_step_and_respects_exclude_windows() {
        let mut stereo = clean_acoustic_stereo(1.0, SR, 330.0);
        // Inject a sudden +18 dB gain step at t = 0.50s.
        let at = (0.50 * SR as f64) as usize;
        for frame in &mut stereo[at..] {
            frame[0] *= 8.0;
            frame[1] *= 8.0;
        }
        let report = analyze_continuity(&stereo, SR, &ContinuityConfig::default());
        assert!(
            report.max_5ms_step_db > 15.0,
            "sudden 5 ms step must be caught: got {:.2} dB",
            report.max_5ms_step_db
        );

        let cfg = ContinuityConfig {
            exclude_windows_s: vec![(0.49, 0.52)],
            ..ContinuityConfig::default()
        };
        let excluded = analyze_continuity(&stereo, SR, &cfg);
        assert!(
            excluded.max_5ms_step_db < 4.0,
            "excluded window should mask deliberate onset step: got {:.2} dB",
            excluded.max_5ms_step_db
        );
    }

    #[test]
    fn catches_metallic_q60_bell_ringing() {
        // Synthesize an aluminum-plate Q=60 metallic bell (three razor-sharp
        // inharmonic high-Q modes in 500–4000 Hz, minimal broadband energy).
        let n = SR as usize;
        let sr = f64::from(SR);
        let modes = [(1180.0, 60.0, 0.35), (2140.0, 65.0, 0.40), (3290.0, 58.0, 0.25)];
        let mut stereo = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f64 / sr;
            let mut s = 0.0f64;
            for &(f, q, amp) in &modes {
                let tau = q / (PI * f);
                s += amp * (-t / tau).exp() * (TAU * f * t).sin();
            }
            let v = s as f32;
            stereo.push([v, v]);
        }
        let report = analyze_resonance(&stereo, SR);
        assert!(
            report.peak_to_median_db > 50.0,
            "metallic Q=60 bell must produce high peak_to_median_db, got {:.2} dB",
            report.peak_to_median_db
        );
        let verdict = PhysLintVerdict::new(PhysLintThresholds::default()).with_resonance(report);
        assert!(
            verdict
                .failed_metrics("metallic_bell")
                .iter()
                .any(|m| m.gate_id == "phys_lint.resonance.peak_to_median_db"),
            "peak_to_median_db gate should fail on Q=60 metallic bell"
        );
    }

    #[test]
    fn catches_sustained_raucous_scrape() {
        let mut stereo = clean_acoustic_stereo(1.2, SR, 330.0);
        let mut rng = Rng(0xDEAD_BEEF_CAFE_BABEu64);
        // Replace 0.40..0.90 s (500 ms >= 120 ms) with broadband chaotic scrape.
        let a = (0.40 * SR as f64) as usize;
        let b = (0.90 * SR as f64) as usize;
        for frame in &mut stereo[a..b] {
            let n_s = 0.22 * rng.next_f64();
            let v = n_s as f32;
            *frame = [v, v];
        }
        let report = analyze_continuity(&stereo, SR, &ContinuityConfig::default());
        assert!(
            report.raucous_share > 0.25,
            "sustained raucous scrape must be caught: got {:.3}",
            report.raucous_share
        );
        let verdict = PhysLintVerdict::new(PhysLintThresholds::default()).with_continuity(report);
        assert!(
            verdict
                .failed_metrics("raucous")
                .iter()
                .any(|m| m.gate_id == "phys_lint.continuity.raucous_share"),
            "raucous_share gate should fail"
        );
    }

    #[test]
    fn catches_control_rate_16_sample_zipper_noise() {
        // 16-sample staircase modulation at 48 kHz produces 3 kHz +/- f0 sidebands.
        let n = SR as usize * 2;
        let sr = f64::from(SR);
        let f0 = 440.0;
        let mut mono = Vec::with_capacity(n);
        let mut held_gain = 0.5f64;
        for i in 0..n {
            if i % 16 == 0 {
                let t = i as f64 / sr;
                // Piecewise-stepped sweep/tremolo creating audible 16-sample / 3 kHz zipper.
                held_gain = 0.55 + 0.45 * (TAU * 18.0 * t).sin();
            }
            let t = i as f64 / sr;
            mono.push((held_gain * (TAU * f0 * t).sin()) as f32);
        }
        let report = analyze_sweep_zipper(&mono, SR, f0);
        assert!(
            report.worst_sideband_dbc > -55.0,
            "16-sample / 3 kHz zipper sidebands must be caught (> -55 dBc), got {:.2} dBc at {:.1} Hz",
            report.worst_sideband_dbc,
            report.worst_sideband_hz
        );
        let verdict = PhysLintVerdict::new(PhysLintThresholds::default()).with_sweep_zipper(report);
        assert!(
            verdict
                .failed_metrics("zipper")
                .iter()
                .any(|m| m.gate_id == "phys_lint.sweep_zipper.worst_sideband_dbc"),
            "zipper gate should fail"
        );
    }

    #[test]
    fn catches_sample_rate_hf_shift_bug() {
        // Simulate a 48 kHz-only filter bug: 96 kHz render shifts resonance & centroid up.
        let r48 = clean_acoustic_stereo(1.0, 48_000, 220.0);
        let r96_buggy: Vec<[f32; 2]> = clean_acoustic_stereo(1.0, 96_000, 220.0)
            .into_iter()
            .enumerate()
            .map(|(i, [l, r])| {
                // Inject strong unscaled HF resonance at 3200 Hz only in the 96 kHz render.
                let t = i as f64 / 96_000.0;
                let extra = (0.35 * (TAU * 3200.0 * t).sin()) as f32;
                [l + extra, r + extra]
            })
            .collect();
        let parity = check_sample_rate_parity(&r48, &r96_buggy);
        assert!(
            parity.centroid_diff_pct > 15.0 || parity.resonance_peak_shift_pct > 15.0,
            "sample-rate spectral bug must be caught: {parity:#?}"
        );
    }
}
