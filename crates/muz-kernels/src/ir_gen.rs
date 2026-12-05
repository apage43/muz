use muz_types::ProceduralIrSpec;
use rustfft::{FftPlanner, num_complex::Complex64};
use std::f64::consts::TAU;

/// Modal rows hold frequency in Hz, linear gain, T60 in seconds, and stereo pan.
/// Plate loss and direct-ratio curves use Hz on their first axis.
pub fn generate_procedural_ir(spec: &ProceduralIrSpec, sample_rate: f64) -> (Vec<f32>, Vec<f32>) {
    let rate = if sample_rate.is_finite() {
        sample_rate.max(1.)
    } else {
        48000.
    };
    match spec {
        ProceduralIrSpec::ModalBank {
            modes,
            taps,
            direct,
        } => {
            let mut ir = [vec![0.; *taps], vec![0.; *taps]];
            for &mode in modes {
                add_mode(&mut ir, mode, rate, 0., 1.);
            }
            let [mut left, mut right] = ir;
            let (f_min, f_max) = modes
                .iter()
                .map(|m| f64::from(m[0]))
                .filter(|f| f.is_finite() && *f > 0. && *f < 0.5 * rate)
                .fold((f64::INFINITY, 0.0_f64), |(lo, hi), f| {
                    (lo.min(f), hi.max(f))
                });
            if f_min.is_finite() && f_max > 0. {
                normalize_modal_ir(&mut left, &mut right, f_min, f_max, rate);
            }
            if *taps > 0 && direct.is_finite() {
                left[0] += direct;
                right[0] += direct;
            }
            (left, right)
        }
        ProceduralIrSpec::PlateBody {
            low_modes,
            f_lo,
            f_hi,
            density,
            eta_curve,
            direct_ratio,
            taps,
            seed,
        } => {
            let mut ir = [vec![0.; *taps], vec![0.; *taps]];
            for &mode in low_modes {
                add_mode(&mut ir, mode, rate, 0., 1.);
            }
            let eta = Curve::new(eta_curve);
            let direct = Curve::new(direct_ratio);
            let lo = f_lo.max(10.);
            let hi = f_hi.min(rate as f32 * 0.49);
            let count = (((hi - lo).max(0.) * density.max(0.)).round() as usize).min(2048);
            let scale = 1. / (count.max(1) as f32).sqrt();
            let mut rng = *seed;
            for i in 0..count {
                let f = lo + (hi - lo) * (i as f32 + random(&mut rng)) / count as f32;
                let t60 = 6.907755 / (std::f32::consts::PI * f * eta.at(f, 0.008).clamp(1e-5, 1.));
                let blend = direct.at(f, 0.25).clamp(0., 1.);
                let amplitude = scale * (lo / f).sqrt() * (0.6 + 0.8 * random(&mut rng));
                let phase = TAU * f64::from(random(&mut rng));
                let pan = (2. * random(&mut rng) - 1.) * (1. - blend);
                add_mode(&mut ir, [f, amplitude, t60, pan], rate, phase, blend);
            }
            let [mut left, mut right] = ir;
            let low_min = low_modes
                .iter()
                .map(|m| f64::from(m[0]))
                .filter(|f| f.is_finite() && *f > 0.)
                .fold(f64::INFINITY, f64::min);
            let f_min = f64::from(lo).min(low_min);
            normalize_plate_ir(&mut left, &mut right, f_min, f64::from(hi), rate);
            (left, right)
        }
        ProceduralIrSpec::MinPhase { points_hz_db, taps } => {
            let ir = minimum_phase(&Curve::new(points_hz_db), *taps, rate);
            (ir.clone(), ir)
        }
    }
}

fn normalize_plate_ir(left: &mut [f32], right: &mut [f32], f_min: f64, f_max: f64, rate: f64) {
    normalize_ir_spectrum(left, right, f_min, f_max, rate, 3.0, false);
}

fn normalize_modal_ir(left: &mut [f32], right: &mut [f32], f_min: f64, f_max: f64, rate: f64) {
    // Cap narrowband resonant mode peaks to +3.5 dB per channel while targeting unity
    // passband RMS so multi-string sympathetic banks never explode above 0 dBFS.
    normalize_ir_spectrum(left, right, f_min, f_max, rate, 1.5, true);
}

fn normalize_ir_spectrum(
    left: &mut [f32],
    right: &mut [f32],
    f_min: f64,
    f_max: f64,
    rate: f64,
    peak_headroom: f64,
    fullband_channel_peak: bool,
) {
    let taps = left.len().min(right.len());
    if taps == 0 {
        return;
    }
    let n = (2 * taps).next_power_of_two().max(64);
    let mut planner = FftPlanner::new();
    let fft = planner.plan_fft_forward(n);
    let mut spec_l = vec![Complex64::default(); n];
    let mut spec_r = vec![Complex64::default(); n];
    for i in 0..taps {
        spec_l[i].re = f64::from(left[i]);
        spec_r[i].re = f64::from(right[i]);
    }
    fft.process(&mut spec_l);
    fft.process(&mut spec_r);

    let lo = f_min.clamp(20., 0.45 * rate);
    let hi = f_max.clamp(lo, 0.49 * rate);
    let k_lo = ((lo * n as f64 / rate).floor() as usize).max(1);
    let k_hi = ((hi * n as f64 / rate).ceil() as usize).min(n / 2);

    let mut weighted_power = 0.0f64;
    let mut weight_sum = 0.0f64;
    let mut peak_power = 0.0f64;
    if k_hi >= k_lo {
        for k in k_lo..=k_hi {
            let f = k as f64 * rate / n as f64;
            let w = 1. / f.max(20.);
            let pl = spec_l[k].norm_sqr();
            let pr = spec_r[k].norm_sqr();
            let p = 0.5 * (pl + pr);
            weighted_power += w * p;
            weight_sum += w;
            peak_power = peak_power.max(if fullband_channel_peak { pl.max(pr) } else { p });
        }
    }
    if fullband_channel_peak {
        for k in 1..=(n / 2) {
            peak_power = peak_power.max(spec_l[k].norm_sqr().max(spec_r[k].norm_sqr()));
        }
    }

    let rms = if weight_sum > 0. && weighted_power > 0. {
        let passband_rms = (weighted_power / weight_sum).sqrt();
        let peak_cap = peak_power.sqrt() / peak_headroom;
        passband_rms.max(peak_cap)
    } else if fullband_channel_peak && peak_power > 0. {
        peak_power.sqrt() / peak_headroom
    } else {
        let energy: f64 = left
            .iter()
            .zip(right.iter())
            .map(|(&l, &r)| f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r))
            .sum();
        (0.5 * energy).sqrt()
    };

    if rms.is_finite() && rms > 1e-12 {
        let inv = (1. / rms) as f32;
        for s in left.iter_mut() {
            *s *= inv;
        }
        for s in right.iter_mut() {
            *s *= inv;
        }
    }
}

fn random(state: &mut u64) -> f32 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    let z = (*state ^ (*state >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((z ^ (z >> 31)) >> 40) as f32 / 16_777_216.
}

fn add_mode(
    ir: &mut [Vec<f32>; 2],
    [freq, gain, decay, pan]: [f32; 4],
    rate: f64,
    phase: f64,
    direct: f32,
) {
    if ![freq, gain, decay, pan].iter().all(|x| x.is_finite())
        || freq <= 0.
        || f64::from(freq) >= 0.5 * rate
        || decay <= 0.
    {
        return;
    }
    let angle = TAU * f64::from(freq) / rate;
    let radius = (-6.907755278982137 / (f64::from(decay) * rate)).exp();
    let pole = Complex64::from_polar(radius, angle);
    let mut mode = Complex64::from_polar(f64::from(gain), phase);
    let pan = pan.clamp(-1., 1.);
    let left_gain = (1. - pan).sqrt();
    let right_gain = (1. + pan).sqrt();
    let [left, right] = ir;
    for (l, r) in left.iter_mut().zip(right) {
        let y = (mode.im + f64::from(1. - direct) * mode.re) as f32;
        *l += left_gain * y;
        *r += right_gain * y;
        mode *= pole;
    }
}

struct Curve(Vec<[f32; 2]>);
impl Curve {
    fn new(points: &[[f32; 2]]) -> Self {
        let mut points: Vec<_> = points
            .iter()
            .copied()
            .filter(|point| point[0] >= 0. && point.iter().all(|v| v.is_finite()))
            .collect();
        points.sort_by(|a, b| a[0].total_cmp(&b[0]));
        points.dedup_by(|a, b| a[0] == b[0]);
        Self(points)
    }
    fn at(&self, freq: f32, default: f32) -> f32 {
        let next = self.0.partition_point(|point| point[0] <= freq);
        match (
            next.checked_sub(1).and_then(|i| self.0.get(i)),
            self.0.get(next),
        ) {
            (Some(a), Some(b)) => {
                let t = if a[0] > 0. {
                    (freq / a[0]).ln() / (b[0] / a[0]).ln()
                } else {
                    freq / b[0]
                };
                a[1] + t * (b[1] - a[1])
            }
            (Some(point), None) | (None, Some(point)) => point[1],
            (None, None) => default,
        }
    }
}

fn minimum_phase(curve: &Curve, taps: usize, rate: f64) -> Vec<f32> {
    if taps == 0 {
        return Vec::new();
    }
    let n = (4 * taps).next_power_of_two().max(64);
    let mut bins: Vec<_> = (0..n)
        .map(|i| {
            let f = i.min(n - i) as f64 * rate / n as f64;
            Complex64::new(
                f64::from(curve.at(f as f32, 0.).clamp(-160., 60.)) * std::f64::consts::LN_10 / 20.,
                0.,
            )
        })
        .collect();
    let mut planner = FftPlanner::new();
    let inv = planner.plan_fft_inverse(n);
    inv.process(&mut bins);
    bins[0] = Complex64::new(bins[0].re / n as f64, 0.);
    bins[n / 2] = Complex64::new(bins[n / 2].re / n as f64, 0.);
    for bin in &mut bins[1..n / 2] {
        *bin = Complex64::new(2. * bin.re / n as f64, 0.);
    }
    bins[n / 2 + 1..].fill(Complex64::default());
    planner.plan_fft_forward(n).process(&mut bins);
    for bin in &mut bins {
        *bin = bin.exp();
    }
    inv.process(&mut bins);
    bins[..taps]
        .iter()
        .map(|v| (v.re / n as f64) as f32)
        .collect()
}
