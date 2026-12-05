use crate::samples;
use rustfft::{FftPlanner, num_complex::Complex};
use std::{f64::consts::TAU, io, path::Path};
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioInfo {
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: usize,
    pub peak_db: f64,
    pub rms_db: f64,
}
pub fn audio_info(path: &Path) -> io::Result<AudioInfo> {
    let s = samples::decode(path)?;
    let (rate, l, r) = s.stereo;
    let mut peak = 0f64;
    let mut power = 0.;
    for (&a, &b) in l.iter().zip(&r) {
        let a = a as f64;
        let b = b as f64;
        peak = peak.max(a.abs()).max(b.abs());
        power += (a * a + b * b) * 0.5;
    }
    Ok(AudioInfo {
        duration_s: l.len() as f64 / rate as f64,
        sample_rate: rate,
        channels: s.channels,
        frames: l.len(),
        peak_db: 20. * peak.log10(),
        rms_db: 10. * (power / l.len().max(1) as f64).log10(),
    })
}
pub fn audio_onsets(path: &Path, threshold: f64, min_gap_s: f64) -> io::Result<Vec<f64>> {
    let (rate, l, r) = samples::load(path)?;
    let frames = l
        .into_iter()
        .zip(r)
        .map(|(a, b)| [a, b])
        .collect::<Vec<_>>();
    Ok(detect_onsets(
        &frames,
        rate.into(),
        threshold,
        min_gap_s,
        usize::MAX,
    ))
}
/// Half-wave-rectified log-compressed spectral-flux onset detector.
///
/// Returns ascending onset times in seconds (capped at `max_slices`).
pub fn detect_onsets(
    audio: &[[f32; 2]],
    sample_rate: f64,
    threshold: f64,
    min_gap_s: f64,
    max_slices: usize,
) -> Vec<f64> {
    if audio.is_empty() || sample_rate <= 0.0 || max_slices == 0 {
        return Vec::new();
    }
    let fft_size = 512usize;
    let hop = 128usize;
    if audio.len() < fft_size {
        return vec![0.0];
    }

    let hann: Vec<f64> = (0..fft_size)
        .map(|i| 0.5 * (1.0 - (TAU * i as f64 / fft_size as f64).cos()))
        .collect();
    let bins = fft_size / 2 + 1;
    let num_frames = (audio.len() - fft_size) / hop + 1;

    let fft = FftPlanner::<f64>::new().plan_fft_forward(fft_size);
    let mut scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
    let mut spectrum = vec![Complex::default(); fft_size];
    let mut prev_mag = vec![0.0_f64; bins];
    let mut flux = vec![0.0_f64; num_frames];

    // The index walks several parallel arrays at once.
    #[allow(clippy::needless_range_loop)]
    for f in 0..num_frames {
        let start = f * hop;
        for i in 0..fft_size {
            let s = 0.5 * (f64::from(audio[start + i][0]) + f64::from(audio[start + i][1]));
            spectrum[i] = Complex::new(s * hann[i], 0.);
        }
        fft.process_with_scratch(&mut spectrum, &mut scratch);
        let mut sum = 0.0_f64;
        for k in 1..bins {
            let mag = (1.0 + 12.0 * spectrum[k].norm()).ln();
            let diff = mag - prev_mag[k];
            if diff > 0.0 {
                sum += diff;
            }
            prev_mag[k] = mag;
        }
        flux[f] = if f == 0 { 0.0 } else { sum };
    }

    let max_flux = flux.iter().copied().fold(0.0_f64, f64::max);
    if max_flux <= 1e-9 {
        return vec![0.0];
    }

    let threshold = threshold.clamp(0.01, 0.99);
    let min_gap_frames = ((min_gap_s.max(0.01) * sample_rate) / hop as f64).round() as usize;
    let win_radius = 6usize;

    let mut peaks: Vec<f64> = Vec::new();
    let mut last_frame: Option<usize> = None;

    // Check if the recording starts immediately with energy near frame 0.
    let start_rms: f64 = audio
        .iter()
        .take(hop * 2)
        .map(|frame| {
            let m = 0.5 * (f64::from(frame[0]) + f64::from(frame[1]));
            m * m
        })
        .sum::<f64>()
        .sqrt();
    if start_rms > 1e-3 {
        peaks.push(0.0);
        last_frame = Some(0);
    }

    for f in 1..num_frames.saturating_sub(1) {
        if peaks.len() >= max_slices {
            break;
        }
        let v = flux[f];
        if v < flux[f - 1] || v < flux[f + 1] {
            continue;
        }
        let lo = f.saturating_sub(win_radius);
        let hi = (f + win_radius).min(num_frames - 1);
        let local_mean: f64 = flux[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64;
        let floor = local_mean * (1.0 + 1.8 * threshold) + max_flux * (threshold * 0.35);
        if v <= floor {
            continue;
        }
        if let Some(prev) = last_frame
            && f.saturating_sub(prev) < min_gap_frames
        {
            continue;
        }
        let t = (f * hop) as f64 / sample_rate;
        if peaks.is_empty() && t < 0.025 {
            peaks.push(0.0);
        } else {
            peaks.push(t);
        }
        last_frame = Some(f);
    }

    if peaks.is_empty() {
        peaks.push(0.0);
    }
    peaks
}
