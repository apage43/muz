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
            if *taps > 0 {
                for ch in &mut ir {
                    ch[0] += direct;
                }
            }
            let [left, right] = ir;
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
            let [left, right] = ir;
            (left, right)
        }
        ProceduralIrSpec::MinPhase { points_hz_db, taps } => {
            let ir = minimum_phase(&Curve::new(points_hz_db), *taps, rate);
            (ir.clone(), ir)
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
            .filter(|p| p[0] >= 0. && p.iter().all(|v| v.is_finite()))
            .collect();
        points.sort_by(|a, b| a[0].total_cmp(&b[0]));
        points.dedup_by(|a, b| a[0] == b[0]);
        Self(points)
    }
    fn at(&self, freq: f32, default: f32) -> f32 {
        let next = self.0.partition_point(|p| p[0] <= freq);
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
            (Some(p), None) | (None, Some(p)) => p[1],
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
