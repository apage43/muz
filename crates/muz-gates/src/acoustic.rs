use ebur128::{EbuR128, Mode};
use realfft::RealFftPlanner;
use std::cell::OnceCell;
use std::f64::consts::{PI, SQRT_2, TAU};

/// Lowest level any decibel measurement reports. The true peak of digital
/// silence and an empty spectral band of a sounding render read as this floor,
/// and a ratio is held within plus or minus it.
pub const DB_FLOOR: f64 = -240.0;

/// Stereo render measurements. The Welch spectrum is computed on the first band query.
///
/// An empty render, or one with a non-finite sample, with channels of
/// different lengths or with a zero sample rate, is not measurable: [`Self::is_valid`] is false and
/// every measurement is NaN. Measurements that silence leaves undefined
/// (integrated loudness, loudness range, crest, mid/side ratio, band share,
/// and the correlation of a silent channel) are NaN as well, so a rule on
/// them fails instead of judging a stand-in number.
pub struct AudioMeasurements<'a> {
    pub integrated_lufs: f64,
    pub lra_lu: f64,
    pub true_peak_dbtp: f64,
    pub crest_db: f64,
    pub mid_side_db: f64,
    pub(super) left: &'a [f32],
    pub(super) right: &'a [f32],
    pub(super) sample_rate: u32,
    sub_150: OnceCell<f64>,
    valid: bool,
    spectrum: OnceCell<Spectrum>,
}

impl<'a> AudioMeasurements<'a> {
    pub fn new(left: &'a [f32], right: &'a [f32], sample_rate: u32) -> Self {
        let valid = sample_rate > 0
            && !left.is_empty()
            && left.len() == right.len()
            && left.iter().chain(right).all(|sample| sample.is_finite());
        let mut measurements = Self {
            integrated_lufs: f64::NAN,
            lra_lu: f64::NAN,
            true_peak_dbtp: f64::NAN,
            crest_db: f64::NAN,
            mid_side_db: f64::NAN,
            left,
            right,
            sample_rate,
            valid,
            spectrum: OnceCell::new(),
            sub_150: OnceCell::new(),
        };
        if !valid {
            return measurements;
        }
        // True peak comes from `peak_4x` below, so the meter's own true-peak
        // resampler is left off.
        if let Ok(mut meter) = EbuR128::new(2, sample_rate, Mode::I | Mode::LRA)
            && meter.add_frames_planar_f32(&[left, right]).is_ok()
        {
            measurements.integrated_lufs = meter.loudness_global().unwrap_or(f64::NAN);
            measurements.lra_lu = meter.loudness_range().unwrap_or(f64::NAN);
        }

        let mut sample_peak: f64 = 0.0;
        let mut mid_power = 0.0;
        let mut side_power = 0.0;
        for (&left, &right) in left.iter().zip(right) {
            let (left, right) = (f64::from(left), f64::from(right));
            sample_peak = sample_peak.max(left.abs()).max(right.abs());
            mid_power += (0.5 * (left + right)).powi(2);
            side_power += (0.5 * (left - right)).powi(2);
        }
        // Silence has no loudness range, crest or mid/side balance: those stay
        // NaN so a rule on them fails rather than passing on a made-up value.
        if !measurements.integrated_lufs.is_finite() {
            measurements.lra_lu = f64::NAN;
        }
        let combined_power = mid_power + side_power;
        measurements.crest_db = if combined_power == 0.0 {
            f64::NAN
        } else {
            let rms = (combined_power / left.len() as f64).sqrt();
            20.0 * (sample_peak / rms).log10()
        };
        measurements.mid_side_db = if combined_power == 0.0 {
            f64::NAN
        } else {
            // A mono render has no side energy and an anti-phase one no mid energy.
            (10.0 * (mid_power / side_power).log10()).clamp(DB_FLOOR, -DB_FLOOR)
        };
        measurements.true_peak_dbtp =
            (20.0 * peak_4x(left, right, sample_peak).log10()).max(DB_FLOOR);
        measurements
    }

    /// False when the render cannot be measured; every measurement is then NaN.
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Band energy in dB relative to total unweighted stereo spectral energy.
    pub fn ltas_band_db(&self, low_hz: f32, high_hz: f32) -> f64 {
        if !self.valid || !low_hz.is_finite() || !high_hz.is_finite() || high_hz <= low_hz {
            return f64::NAN;
        }
        let band = self
            .spectrum
            .get_or_init(|| Spectrum::welch(self.left, self.right, self.sample_rate))
            .band_db(f64::from(low_hz), f64::from(high_hz));
        // `f64::max` would turn the NaN of silence into the floor.
        if band.is_nan() {
            band
        } else {
            band.max(DB_FLOOR)
        }
    }

    pub fn ltas_third_octave_db(&self, center_hz: f32) -> f64 {
        let half_band = 2.0_f32.powf(1.0 / 6.0);
        self.ltas_band_db(center_hz / half_band, center_hz * half_band)
    }

    /// Normalized inner product after independent second-order Butterworth low passes.
    pub fn sub_mono_correlation(&self, cutoff_hz: f32) -> f64 {
        if cutoff_hz == 150. {
            return *self.sub_150.get_or_init(|| self.correlation(cutoff_hz));
        }
        self.correlation(cutoff_hz)
    }

    fn correlation(&self, cutoff_hz: f32) -> f64 {
        if !self.valid || !cutoff_hz.is_finite() || cutoff_hz <= 0.0 {
            return f64::NAN;
        }

        let (mut cross, mut left_power, mut right_power) = (0.0, 0.0, 0.0);
        let cutoff = f64::from(cutoff_hz) / f64::from(self.sample_rate);
        let low_pass = (cutoff < 0.5).then(|| Butterworth::new(cutoff));
        let (mut left_filter, mut right_filter) = (low_pass, low_pass);
        for (&left, &right) in self.left.iter().zip(self.right) {
            let (left, right) = (f64::from(left), f64::from(right));
            let left = left_filter
                .as_mut()
                .map_or(left, |filter| filter.process(left));
            let right = right_filter
                .as_mut()
                .map_or(right, |filter| filter.process(right));
            cross += left * right;
            left_power += left * left;
            right_power += right * right;
        }
        // A silent channel has no correlation with anything.
        if left_power == 0.0 || right_power == 0.0 {
            f64::NAN
        } else {
            (cross / (left_power * right_power).sqrt()).clamp(-1.0, 1.0)
        }
    }
}

#[derive(Clone, Copy)]
struct Butterworth {
    b0: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Butterworth {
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

    fn process(&mut self, sample: f64) -> f64 {
        let out = self.b0 * sample + self.z1;
        self.z1 = 2.0 * self.b0 * sample - self.a1 * out + self.z2;
        self.z2 = self.b0 * sample - self.a2 * out;
        out
    }
}

fn peak_4x(left: &[f32], right: &[f32], sample_peak: f64) -> f64 {
    if sample_peak == 0.0 {
        return 0.0;
    }
    const RADIUS: usize = 16;
    const TAPS: usize = 2 * RADIUS;
    // Phase zero is the input itself. Each other phase is a normalized
    // Blackman-windowed sinc centered 1/4, 1/2 or 3/4 sample later.
    let phases = std::array::from_fn::<_, 3, _>(|phase| {
        let fraction = (phase + 1) as f64 / 4.0;
        let mut taps = std::array::from_fn::<_, TAPS, _>(|tap| {
            let x = tap as f64 - (RADIUS - 1) as f64 - fraction;
            let angle = PI * x / RADIUS as f64;
            let window = 0.42 + 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos();
            let sinc = (PI * x).sin() / (PI * x);
            window * sinc
        });
        let gain: f64 = taps.iter().sum();
        for tap in &mut taps {
            *tap /= gain;
        }
        taps
    });

    let mut peak = sample_peak;
    let mut inspect = |left: &[f32], right: &[f32]| {
        for phase in &phases {
            let (mut l, mut r) = (0.0, 0.0);
            for ((&left, &right), &weight) in left.iter().zip(right).zip(phase) {
                l += f64::from(left) * weight;
                r += f64::from(right) * weight;
            }
            peak = peak.max(l.abs()).max(r.abs());
        }
    };
    // The rest of each edge window is zero. Skip those taps without copying the render.
    for padding in 1..TAPS {
        let count = (TAPS - padding).min(left.len());
        let mut l = [0.0; TAPS];
        let mut r = [0.0; TAPS];
        l[padding..padding + count].copy_from_slice(&left[..count]);
        r[padding..padding + count].copy_from_slice(&right[..count]);
        inspect(&l, &r);
    }
    for (left, right) in left.windows(TAPS).zip(right.windows(TAPS)) {
        inspect(left, right);
    }
    for start in left.len().saturating_sub(TAPS - 1)..left.len() {
        inspect(&left[start..], &right[start..]);
    }
    peak
}

struct Spectrum {
    power: Vec<f64>,
    total: f64,
    bin_hz: f64,
    nyquist: f64,
}

impl Spectrum {
    fn welch(left: &[f32], right: &[f32], sample_rate: u32) -> Self {
        const MAX_WINDOW: usize = 8192;
        let window_len = left.len().min(MAX_WINDOW);
        let fft_len = window_len.next_power_of_two().max(2);
        let bin_hz = f64::from(sample_rate) / fft_len as f64;
        let nyquist = f64::from(sample_rate) / 2.0;
        let mut power = vec![0.0; fft_len / 2 + 1];
        if window_len == 0 {
            return Self {
                power,
                total: 0.0,
                bin_hz,
                nyquist,
            };
        }

        let window: Vec<_> = (0..window_len)
            .map(|i| {
                if window_len > 2 {
                    let angle = TAU * i as f64 / window_len as f64;
                    0.5 - 0.5 * angle.cos()
                } else {
                    1.0
                }
            })
            .collect();
        let fft = RealFftPlanner::new().plan_fft_forward(fft_len);
        let mut input = fft.make_input_vec();
        let mut output = fft.make_output_vec();
        let mut scratch = fft.make_scratch_vec();
        let hop = (window_len / 2).max(1);
        let last = left.len() - window_len;
        let mut start = 0;
        loop {
            for samples in [left, right] {
                for ((value, &sample), &weight) in input
                    .iter_mut()
                    .zip(&samples[start..start + window_len])
                    .zip(&window)
                {
                    *value = f64::from(sample) * weight;
                }
                input[window_len..].fill(0.0);
                fft.process_with_scratch(&mut input, &mut output, &mut scratch)
                    .expect("FFT buffers are sized by the plan");
                for (sum, bin) in power.iter_mut().zip(&output) {
                    *sum += bin.norm_sqr();
                }
            }
            if start == last {
                break;
            }
            start = (start + hop).min(last);
        }
        // The common normalization for window power and frame count cancels in band/total.
        for bin in &mut power[1..fft_len / 2] {
            *bin *= 2.0;
        }
        let total = power.iter().sum();
        Self {
            power,
            total,
            bin_hz,
            nyquist,
        }
    }

    fn band_db(&self, low_hz: f64, high_hz: f64) -> f64 {
        // Silence has no spectrum to take a share of.
        if self.total == 0.0 {
            return f64::NAN;
        }
        let half = self.bin_hz / 2.0;
        let band: f64 = self
            .power
            .iter()
            .enumerate()
            .map(|(index, power)| {
                let center = index as f64 * self.bin_hz;
                let start = (center - half).max(0.0);
                let end = (center + half).min(self.nyquist);
                let overlap = (end.min(high_hz) - start.max(low_hz)).max(0.0);
                power * (overlap / (end - start))
            })
            .sum();
        10.0 * (band / self.total).min(1.0).log10()
    }
}

/// A render and the reference it is nulled against have different lengths,
/// so they cannot be compared sample by sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameCountMismatch {
    pub rendered_frames: u64,
    pub reference_frames: u64,
}

/// Stereo residual RMS in dBFS of the render `a` against the reference `b`
/// (`+inf` when a sample is not finite). Different frame counts are a
/// [`FrameCountMismatch`], not a measurement.
pub fn stem_null_diff_db(
    a_l: &[f32],
    a_r: &[f32],
    b_l: &[f32],
    b_r: &[f32],
) -> Result<f64, FrameCountMismatch> {
    let frames = a_l.len();
    if [a_r, b_l, b_r]
        .iter()
        .any(|channel| channel.len() != frames)
    {
        return Err(FrameCountMismatch {
            rendered_frames: a_l.len().max(a_r.len()) as u64,
            reference_frames: b_l.len().max(b_r.len()) as u64,
        });
    }
    let power: f64 = a_l
        .iter()
        .zip(b_l)
        .chain(a_r.iter().zip(b_r))
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    if !power.is_finite() {
        return Ok(f64::INFINITY);
    }
    let rms = (power / (2.0 * frames.max(1) as f64)).sqrt();
    Ok(20.0 * rms.max(1e-12).log10())
}

#[cfg(test)]
#[allow(non_snake_case)]
mod X_render_stem_null_tests {
    use super::*;

    /// A reference of another length is a mismatch naming both frame counts
    /// (render first), whichever channel is short; a non-finite residual
    /// stays a measurement of `+inf`.
    #[test]
    fn X_render_a_length_mismatch_is_not_a_measurement() {
        let a = [0.1_f32; 8];
        assert_eq!(
            stem_null_diff_db(&a, &a, &a[..5], &a[..5]),
            Err(FrameCountMismatch {
                rendered_frames: 8,
                reference_frames: 5
            })
        );
        assert_eq!(
            stem_null_diff_db(&a[..3], &a[..3], &a, &a[..6]),
            Err(FrameCountMismatch {
                rendered_frames: 3,
                reference_frames: 8
            })
        );
        let mut b = a;
        b[2] = f32::NAN;
        assert_eq!(stem_null_diff_db(&a, &a, &b, &a), Ok(f64::INFINITY));
    }
}
