//! Online analysis. All per-sample sums and FFT windows retain their
//! original ordering across executor blocks, section cuts and short tails.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Default)]
pub(crate) struct Needs {
    pub loudness: bool,
    pub peak: bool,
    pub spectrum: bool,
    pub cutoffs: Vec<f32>,
}

pub(crate) struct Meter {
    rate: u32,
    frames: usize,
    valid: bool,
    loudness: Option<EbuR128>,
    peak: Option<Peak>,
    spectrum: Option<Welch>,
    correlations: BTreeMap<u32, Correlation>,
    sample_peak: f64,
    mid: f64,
    side: f64,
}

impl Meter {
    pub fn new(rate: u32, needs: &Needs) -> Self {
        Self {
            rate,
            frames: 0,
            valid: rate > 0,
            loudness: if needs.loudness && rate > 0 {
                EbuR128::new(2, rate, Mode::I | Mode::LRA).ok()
            } else {
                None
            },
            peak: needs.peak.then(Peak::default),
            spectrum: needs.spectrum.then(Welch::default),
            correlations: needs
                .cutoffs
                .iter()
                .map(|&hz| (hz.to_bits(), Correlation::new(rate, hz)))
                .collect(),
            sample_peak: 0.,
            mid: 0.,
            side: 0.,
        }
    }
    pub fn append(&mut self, l: &[f32], r: &[f32]) {
        self.frames += l.len();
        self.valid &= l.len() == r.len() && l.iter().chain(r).all(|x| x.is_finite());
        if !self.valid || l.is_empty() {
            return;
        }
        if let Some(m) = self.loudness.as_mut()
            && m.add_frames_planar_f32(&[l, r]).is_err()
        {
            self.loudness = None;
        }
        for (&left, &right) in l.iter().zip(r) {
            let (left, right) = (f64::from(left), f64::from(right));
            self.sample_peak = self.sample_peak.max(left.abs()).max(right.abs());
            self.mid += (0.5 * (left + right)).powi(2);
            self.side += (0.5 * (left - right)).powi(2);
        }
        if let Some(peak) = &mut self.peak {
            peak.append(l, r);
        }
        if let Some(spectrum) = &mut self.spectrum {
            spectrum.append(l, r);
        }
        for corr in self.correlations.values_mut() {
            corr.append(l, r);
        }
    }

    pub fn finish(self) -> AudioMeasurements<'static> {
        let mut result = AudioMeasurements {
            left: &[],
            right: &[],
            frames: self.frames,
            sample_rate: self.rate,
            valid: self.valid && self.frames != 0,
            spectrum: OnceCell::new(),
            integrated_lufs: f64::NAN,
            lra_lu: f64::NAN,
            true_peak_dbtp: f64::NAN,
            crest_db: f64::NAN,
            mid_side_db: f64::NAN,
            correlations: Default::default(),
        };
        if !result.valid {
            return result;
        }
        if let Some(meter) = self.loudness {
            result.integrated_lufs = meter.loudness_global().unwrap_or(f64::NAN);
            if result.integrated_lufs.is_finite() {
                result.lra_lu = meter.loudness_range().unwrap_or(f64::NAN);
            }
        }
        let power = self.mid + self.side;
        if power > 0. {
            let rms = (power / self.frames as f64).sqrt();
            result.crest_db = 20. * (self.sample_peak / rms).log10();
            result.mid_side_db = (10. * (self.mid / self.side).log10()).clamp(DB_FLOOR, -DB_FLOOR);
        }
        if let Some(peak) = self.peak {
            result.true_peak_dbtp = (20. * peak.finish(self.sample_peak).log10()).max(DB_FLOOR);
        }
        if let Some(spectrum) = self.spectrum {
            result.spectrum = OnceCell::from(spectrum.finish(self.rate));
        }
        result.correlations = self
            .correlations
            .into_iter()
            .map(|(key, c)| (key, c.value()))
            .collect::<BTreeMap<_, _>>()
            .into();
        result
    }
}

pub(super) struct Correlation {
    l: Option<Butterworth>,
    r: Option<Butterworth>,
    cross: f64,
    left: f64,
    right: f64,
}
impl Correlation {
    pub(super) fn new(rate: u32, hz: f32) -> Self {
        let cutoff = f64::from(hz) / f64::from(rate);
        let filter = (cutoff < 0.5).then(|| Butterworth::new(cutoff));
        Self {
            l: filter,
            r: filter,
            cross: 0.,
            left: 0.,
            right: 0.,
        }
    }
    pub(super) fn append(&mut self, l: &[f32], r: &[f32]) {
        for (&left, &right) in l.iter().zip(r) {
            let (left, right) = (f64::from(left), f64::from(right));
            let left = self.l.as_mut().map_or(left, |f| f.process(left));
            let right = self.r.as_mut().map_or(right, |f| f.process(right));
            self.cross += left * right;
            self.left += left * left;
            self.right += right * right;
        }
    }
    pub(super) fn value(&self) -> f64 {
        if self.left == 0. || self.right == 0. {
            f64::NAN
        } else {
            (self.cross / (self.left * self.right).sqrt()).clamp(-1., 1.)
        }
    }
}

const TAPS: usize = 32;

// Only the first and last window touch zero padding. Save the overlap
// between calls so a peak straddling a chunk boundary is inspected once.
#[derive(Default)]
struct Peak {
    l: Vec<f32>,
    r: Vec<f32>,
    started: bool,
    max: f64,
}
impl Peak {
    fn append(&mut self, l: &[f32], r: &[f32]) {
        for (l, r) in l.chunks(8192).zip(r.chunks(8192)) {
            self.l.extend_from_slice(l);
            self.r.extend_from_slice(r);
            if self.l.len() >= TAPS {
                self.max = self
                    .max
                    .max(interpolated_peak(&self.l, &self.r, !self.started, false));
                self.started = true;
                let consumed = self.l.len() - (TAPS - 1);
                self.l.drain(..consumed);
                self.r.drain(..consumed);
            }
        }
    }
    fn finish(self, sample_peak: f64) -> f64 {
        sample_peak
            .max(self.max)
            .max(interpolated_peak(&self.l, &self.r, !self.started, true))
    }
}

const WINDOW: usize = 8192;
#[derive(Default)]
pub(super) struct Welch {
    l: Vec<f32>,
    r: Vec<f32>,
    fft: Option<Window>,
}
impl Welch {
    pub(super) fn append(&mut self, l: &[f32], r: &[f32]) {
        for (l, r) in l.chunks(WINDOW).zip(r.chunks(WINDOW)) {
            self.l.extend_from_slice(l);
            self.r.extend_from_slice(r);
            // Keep the most recent full window and any remaining samples.
            // At EOF Welch also needs the window ending on the final frame.
            let mut from = 0;
            while self.l.len() - from >= WINDOW + WINDOW / 2 {
                let fft = self.fft.get_or_insert_with(|| Window::new(WINDOW));
                fft.add(&self.l[from..from + WINDOW], &self.r[from..from + WINDOW]);
                from += WINDOW / 2;
            }
            self.l.drain(..from);
            self.r.drain(..from);
        }
    }
    pub(super) fn finish(self, rate: u32) -> Spectrum {
        let n = self.l.len().min(WINDOW);
        let mut fft = self.fft.unwrap_or_else(|| Window::new(n));
        fft.add(&self.l[..n], &self.r[..n]);
        let last = self.l.len() - n;
        if last != 0 {
            fft.add(&self.l[last..], &self.r[last..]);
        }
        let len = fft.input.len();
        for bin in &mut fft.power[1..len / 2] {
            *bin *= 2.;
        }
        Spectrum {
            total: fft.power.iter().sum(),
            power: fft.power,
            bin_hz: f64::from(rate) / len as f64,
            nyquist: f64::from(rate) / 2.,
        }
    }
}

struct Window {
    fft: std::sync::Arc<dyn realfft::RealToComplex<f64>>,
    window: Vec<f64>,
    power: Vec<f64>,
    input: Vec<f64>,
    output: Vec<realfft::num_complex::Complex64>,
    scratch: Vec<realfft::num_complex::Complex64>,
}
impl Window {
    fn new(n: usize) -> Self {
        let len = n.next_power_of_two().max(2);
        let fft = RealFftPlanner::new().plan_fft_forward(len);
        let window = (0..n)
            .map(|i| {
                if n > 2 {
                    let angle = TAU * i as f64 / n as f64;
                    0.5 - 0.5 * angle.cos()
                } else {
                    1.
                }
            })
            .collect();
        Self {
            input: fft.make_input_vec(),
            output: fft.make_output_vec(),
            scratch: fft.make_scratch_vec(),
            power: vec![0.; len / 2 + 1],
            window,
            fft,
        }
    }
    fn add(&mut self, l: &[f32], r: &[f32]) {
        for samples in [l, r] {
            for ((value, &sample), &weight) in self.input.iter_mut().zip(samples).zip(&self.window)
            {
                *value = f64::from(sample) * weight;
            }
            self.input[self.window.len()..].fill(0.);
            self.fft
                .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
                .expect("FFT buffers are sized by the plan");
            for (sum, bin) in self.power.iter_mut().zip(&self.output) {
                *sum += bin.norm_sqr();
            }
        }
    }
}

#[test]
fn streaming_uses_the_same_peak_windows_spectrum_and_loudness_as_one_buffer() {
    for n in [1, 31, 32, 33, 8191, 8192, 8193, 12288, 200_017] {
        let l: Vec<f32> = (0..n)
            .map(|i| ((i as f64 * 0.357).sin() * 0.44) as f32)
            .collect();
        let r: Vec<f32> = (0..n)
            .map(|i| {
                if i == 4095 || i == 8192 {
                    0.95
                } else {
                    ((i as f64 * 2.72).cos() * 0.72) as f32
                }
            })
            .collect();
        let expected = AudioMeasurements::new(&l, &r, 48000);
        for chunk in [17, 4096, 65536] {
            let mut stream = Meter::new(
                48000,
                &Needs {
                    peak: true,
                    loudness: true,
                    spectrum: true,
                    cutoffs: vec![150., 231.],
                },
            );
            for (l, r) in l.chunks(chunk).zip(r.chunks(chunk)) {
                stream.append(l, r);
            }
            let actual = stream.finish();
            let values = |m: &AudioMeasurements<'_>| {
                [
                    m.integrated_lufs,
                    m.lra_lu,
                    m.true_peak_dbtp,
                    m.crest_db,
                    m.mid_side_db,
                    m.sub_mono_correlation(150.),
                    m.sub_mono_correlation(231.),
                    m.ltas_band_db(2000., 4000.),
                    m.ltas_band_db(8000., 16000.),
                ]
                .map(f64::to_bits)
            };
            assert_eq!(
                values(&actual),
                values(&expected),
                "{n} frames, {chunk} per block"
            );
        }
    }
}
