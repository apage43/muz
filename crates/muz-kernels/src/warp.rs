use rustfft::{FftPlanner, num_complex::Complex};
use std::f64::consts::{PI, TAU};
const MAX_WARPED_FRAMES: usize = 64 * 1024 * 1024;
/// Principal-value phase wrap to `(-PI, PI]`.
#[inline]
fn wrap_phase(mut x: f64) -> f64 {
    x = (x + PI).rem_euclid(TAU) - PI;
    if x <= -PI { x + TAU } else { x }
}

/// WSOLA (Waveform Similarity Overlap-Add) stereo time-stretch.
///
/// `stretch > 1.0` slows down / lengthens audio; `stretch < 1.0` speeds up / shortens.
/// Joint stereo waveform matching keeps L/R 100% phase-locked and preserves drum punch.
pub fn wsola_stretch(audio: &[[f32; 2]], sample_rate: f64, stretch: f64) -> Vec<[f32; 2]> {
    let n = audio.len();
    if n < 8 || !stretch.is_finite() || (stretch - 1.0).abs() <= 1e-6 {
        return audio.to_vec();
    }
    let stretch = stretch.clamp(0.125, 8.0);
    let out_len = ((n as f64 * stretch).round() as usize).clamp(1, MAX_WARPED_FRAMES);

    // ~24 ms Hann window (even length, clamped for very short slices).
    let target_win = ((sample_rate * 0.024).round() as usize).clamp(64, 2048);
    let mut win = target_win.min(n).max(16);
    if win % 2 == 1 {
        win -= 1;
    }
    let hop_syn = (win / 2).max(8);
    let search_rad = (hop_syn / 2).max(4);
    let corr_len = (hop_syn / 2).clamp(16, 192);
    let corr_stride = if corr_len > 64 { 2 } else { 1 };

    let hann: Vec<f64> = (0..win)
        .map(|i| 0.5 * (1.0 - (TAU * i as f64 / win as f64).cos()))
        .collect();

    let mut out_l = vec![0.0_f64; out_len + win];
    let mut out_r = vec![0.0_f64; out_len + win];
    let mut weight = vec![0.0_f64; out_len + win];

    let mut syn_pos = 0usize;
    let mut prev_ana_next = 0usize;

    while syn_pos < out_len {
        let nom_ana = ((syn_pos as f64) / stretch).round() as usize;
        let max_start = n.saturating_sub(win);
        let ana_pos = if syn_pos == 0 || max_start == 0 {
            // Preserve the initial slice attack sample-accurately.
            0
        } else {
            let ref_start = prev_ana_next.min(n.saturating_sub(corr_len));
            let lo = nom_ana.saturating_sub(search_rad).min(max_start);
            let hi = (nom_ana + search_rad).min(max_start);

            let mut best_pos = nom_ana.min(max_start);
            let mut best_err = f64::INFINITY;

            // Coarse search (step 2) then fine refinement around best candidate.
            let score = |cand: usize| -> f64 {
                let (mut dot, mut lhs, mut rhs) = (0., 0., 0.);
                for k in (0..corr_len.min(n - ref_start).min(n - cand)).step_by(corr_stride) {
                    for (&a, &b) in audio[ref_start + k].iter().zip(&audio[cand + k]) {
                        let (a, b) = (a as f64, b as f64);
                        dot += a * b;
                        lhs += a * a;
                        rhs += b * b;
                    }
                }
                let dist = cand as f64 - nom_ana as f64;
                -dot / (lhs * rhs).sqrt().max(1e-18) + 1e-10 * dist * dist
            };

            let mut c = lo;
            while c <= hi {
                let e = score(c);
                if e < best_err {
                    best_err = e;
                    best_pos = c;
                }
                c += 2;
            }
            let fine_lo = best_pos.saturating_sub(2).max(lo);
            let fine_hi = (best_pos + 2).min(hi);
            for cand in fine_lo..=fine_hi {
                let e = score(cand);
                if e < best_err {
                    best_err = e;
                    best_pos = cand;
                }
            }
            best_pos
        };

        // The index walks several parallel arrays at once.
        #[allow(clippy::needless_range_loop)]
        for i in 0..win {
            let src = ana_pos + i;
            if src >= n {
                break;
            }
            let w = hann[i];
            let dst = syn_pos + i;
            out_l[dst] += f64::from(audio[src][0]) * w;
            out_r[dst] += f64::from(audio[src][1]) * w;
            weight[dst] += w;
        }

        prev_ana_next = (ana_pos + hop_syn).min(n.saturating_sub(1));
        syn_pos += hop_syn;
    }

    let mut result = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let w = weight[i];
        if w > 1e-9 {
            result.push([(out_l[i] / w) as f32, (out_r[i] / w) as f32]);
        } else {
            result.push(if i == 0 { audio[0] } else { [0.; 2] });
        }
    }
    result
}

/// STFT Phase-Vocoder stereo time-stretch (`warp: "spectral"`).
///
/// Uses Hann windows with 75% overlap and propagates instantaneous frequency per bin.
pub fn spectral_stretch(audio: &[[f32; 2]], _sample_rate: f64, stretch: f64) -> Vec<[f32; 2]> {
    let n = audio.len();
    if n < 32 || !stretch.is_finite() || (stretch - 1.0).abs() <= 1e-6 {
        return audio.to_vec();
    }
    let stretch = stretch.clamp(0.125, 8.0);
    let out_len = ((n as f64 * stretch).round() as usize).clamp(1, MAX_WARPED_FRAMES);

    // Choose power-of-two FFT size <= 1024 that fits short slices cleanly.
    let fft_size = if n >= 1024 {
        1024
    } else if n >= 512 {
        512
    } else if n >= 256 {
        256
    } else {
        128
    };
    let bins = fft_size / 2 + 1;
    let hop_syn = fft_size / 4;
    let hop_ana = hop_syn as f64 / stretch;

    let hann: Vec<f64> = (0..fft_size)
        .map(|i| 0.5 * (1.0 - (TAU * i as f64 / fft_size as f64).cos()))
        .collect();
    let omega: Vec<f64> = (0..bins)
        .map(|k| TAU * k as f64 / fft_size as f64)
        .collect();

    let mut out = vec![[0.0_f64; 2]; out_len + fft_size];
    let mut norm = vec![0.0_f64; out_len + fft_size];

    let mut planner = FftPlanner::new();
    let forward = planner.plan_fft_forward(fft_size);
    let inverse = planner.plan_fft_inverse(fft_size);
    let mut scratch = vec![
        Complex::default();
        forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len())
    ];
    let mut bins_data = vec![Complex::default(); fft_size];
    let mut prev_phase = vec![0.0_f64; bins];
    let mut sum_phase = vec![0.0_f64; bins];

    for ch in 0..2 {
        prev_phase.fill(0.0);
        sum_phase.fill(0.0);

        let mut frame_idx = 0usize;
        let mut syn_pos = 0usize;
        while syn_pos < out_len {
            let ana_center = frame_idx as f64 * hop_ana;
            let ana_start = ana_center.floor() as isize - (fft_size as isize / 4);

            for i in 0..fft_size {
                let idx = ana_start + i as isize;
                let s = if idx >= 0 && (idx as usize) < n {
                    f64::from(audio[idx as usize][ch])
                } else {
                    0.0
                };
                bins_data[i] = Complex::new(s * hann[i], 0.);
            }

            forward.process_with_scratch(&mut bins_data, &mut scratch);

            for k in 0..bins {
                let mag = bins_data[k].norm();
                let phase = bins_data[k].arg();
                if frame_idx == 0 {
                    sum_phase[k] = phase;
                } else {
                    let expected = omega[k] * hop_ana;
                    let delta = wrap_phase(phase - prev_phase[k] - expected);
                    let inst_freq = omega[k] + delta / hop_ana.max(1e-6);
                    sum_phase[k] = wrap_phase(sum_phase[k] + inst_freq * hop_syn as f64);
                }
                prev_phase[k] = phase;
                let (s, c) = sum_phase[k].sin_cos();
                bins_data[k] = Complex::new(mag * c, mag * s);
                if k > 0 && k < bins - 1 {
                    let mirror = fft_size - k;
                    bins_data[mirror] = bins_data[k].conj();
                }
            }

            inverse.process_with_scratch(&mut bins_data, &mut scratch);

            for i in 0..fft_size {
                let w = hann[i];
                let dst = syn_pos + i;
                out[dst][ch] += bins_data[i].re * w / fft_size as f64;
                if ch == 0 {
                    norm[dst] += w * w;
                }
            }

            frame_idx += 1;
            syn_pos += hop_syn;
        }
    }

    // Shift back by `fft_size / 4` to align attack onset with index 0.
    let offset = fft_size / 4;
    let mut result = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = i + offset;
        let w = if src < norm.len() { norm[src] } else { 0.0 };
        if w > 1e-9 {
            result.push([(out[src][0] / w) as f32, (out[src][1] / w) as f32]);
        } else {
            result.push([0.0, 0.0]);
        }
    }
    result
}
