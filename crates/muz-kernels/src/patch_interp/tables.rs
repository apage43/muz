//! Wavetable and shaper tables, flattened so that both backends index them
//! from one base pointer. Native code reads the same arrays at run time and
//! takes each table's placement from the layout fixed when it was built.

use super::finite;
use rustfft::{FftPlanner, num_complex::Complex32};

/// Harmonic limits for the half-octave bands.
pub(crate) const MIP_MAX_HARMONIC: [usize; 19] = [
    1023, 724, 512, 362, 256, 181, 128, 90, 64, 45, 32, 22, 16, 11, 8, 5, 4, 2, 1,
];
pub(crate) const BANDS: usize = MIP_MAX_HARMONIC.len();
/// `level = 2 * log2(step * BAND_SCALE) + 1` picks the band for a phase step.
pub(crate) const BAND_SCALE: f32 = 1024. / 0.48;

/// The band read for a phase step, kept per voice and wavetable instruction.
/// It is a pure function of `step`; the default value is the one for zero.
#[derive(Default, Clone, Copy)]
#[repr(C)]
pub(crate) struct BandSelection {
    pub(crate) step: f32,
    pub(crate) blend: f32,
    pub(crate) index: usize,
}

/// One band-limited cycle: `len` cubic segments starting at `offset`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct Level {
    pub(crate) offset: usize,
    pub(crate) len: usize,
}

pub(crate) struct Waves {
    /// Cubic coefficients `[b, c1, c2, c3]` of every cycle of every table.
    pub(crate) data: Vec<[f32; 4]>,
    /// One row per frame: the cycle each band reads.
    pub(crate) rows: Vec<[Level; BANDS]>,
    /// The first row and frame count of each table.
    pub(crate) tables: Vec<(usize, usize)>,
}

impl Waves {
    pub(crate) fn new(tables: &[Vec<Vec<f32>>]) -> Self {
        let mut planner = FftPlanner::new();
        let mut waves = Self {
            data: Vec::new(),
            rows: Vec::new(),
            tables: Vec::with_capacity(tables.len()),
        };
        for table in tables {
            waves.tables.push((waves.rows.len(), table.len()));
            for frame in table {
                let row = waves.frame(frame, &mut planner);
                waves.rows.push(row);
            }
        }
        waves
    }

    fn frame(&mut self, samples: &[f32], planner: &mut FftPlanner<f32>) -> [Level; BANDS] {
        let n = samples.len().max(2);
        let mut spectrum = vec![Complex32::default(); n];
        for (bin, &sample) in spectrum.iter_mut().zip(samples) {
            bin.re = finite(sample);
        }
        planner.plan_fft_forward(n).process(&mut spectrum);
        let mut row = [Level::default(); BANDS];
        let mut previous = 0;
        let mut last = Level::default();
        for (level, max_harmonic) in row.iter_mut().zip(MIP_MAX_HARMONIC) {
            let keep = (n / 2).min(max_harmonic);
            if keep == previous {
                *level = last;
                continue;
            }
            previous = keep;
            let length = n.min((keep * 4).next_power_of_two().max(64));
            let mut band = vec![Complex32::default(); length];
            band[0] = spectrum[0];
            for k in 1..=keep {
                band[k] = spectrum[k];
                band[length - k] = spectrum[n - k];
            }
            planner.plan_fft_inverse(length).process(&mut band);
            let cycle: Vec<_> = band.iter().map(|z| z.re / n as f32).collect();
            let mut padded = Vec::with_capacity(length + 3);
            padded.push(cycle[length - 1]);
            padded.extend_from_slice(&cycle);
            padded.extend_from_slice(&cycle[..2]);
            last = Level {
                offset: self.data.len(),
                len: length,
            };
            *level = last;
            self.data.extend(padded.windows(4).map(|w| {
                let [a, b, c, d]: [f32; 4] = w.try_into().unwrap();
                [b, c - a, 2. * a - 5. * b + 4. * c - d, 3. * (b - c) + d - a]
            }));
        }
        row
    }

    pub(crate) fn select_band(step: f32, band: &mut BandSelection) {
        if band.step != step {
            // Finish fading each band before its highest partial reaches Nyquist.
            let level = (2. * (step * BAND_SCALE).log2() + 1.).clamp(0., (BANDS - 1) as f32);
            let index = level as usize;
            *band = BandSelection {
                step,
                index,
                blend: level - index as f32,
            };
        }
    }

    fn read(&self, level: Level, phase: f32) -> f32 {
        let n = level.len;
        let position = f64::from(phase) * n as f64;
        let whole = position as usize;
        let i = if whole < n { whole } else { 0 };
        let t = (position - whole as f64) as f32;
        let [b, c1, c2, c3] = self.data[level.offset + i];
        b + 0.5 * t * (c1 + t * (c2 + t * c3))
    }

    pub(crate) fn sample_frame(&self, row: usize, phase: f32, band: BandSelection) -> f32 {
        let row = &self.rows[row];
        let first = row[band.index];
        let a = self.read(first, phase);
        if band.blend == 0. {
            return a;
        }
        let second = row[band.index + 1];
        if first == second {
            return a;
        }
        let b = self.read(second, phase);
        a + (b - a) * band.blend
    }

    /// Reads table `table` at `position` (0 to 1 across its frames).
    pub(crate) fn sample(
        &self,
        table: usize,
        phase: f32,
        step: f32,
        position: f32,
        band: &mut BandSelection,
    ) -> f32 {
        let (first, frames) = self.tables[table];
        if frames == 0 {
            return 0.;
        }
        Self::select_band(step, band);
        let pos = finite(position).clamp(0., 1.) * (frames - 1) as f32;
        let j = pos as usize;
        let frac = pos - j as f32;
        let a = self.sample_frame(first + j, phase, *band);
        if frac == 0. {
            return a;
        }
        let b = self.sample_frame(first + (j + 1).min(frames - 1), phase, *band);
        a + (b - a) * frac
    }
}

pub(crate) struct Shapes {
    /// Each table's points as `x, y` pairs sorted by `x`, then the running
    /// area under them at each point.
    pub(crate) data: Vec<f64>,
    /// The offset and point count of each table.
    pub(crate) tables: Vec<(usize, usize)>,
}

impl Shapes {
    pub(crate) fn new(tables: &[Vec<[f32; 2]>]) -> Self {
        let mut shapes = Self {
            data: Vec::new(),
            tables: Vec::with_capacity(tables.len()),
        };
        for points in tables {
            let mut points: Vec<_> = points
                .iter()
                .filter(|p| p.iter().all(|x| x.is_finite()))
                .map(|p| p.map(f64::from))
                .collect();
            points.sort_by(|a, b| a[0].total_cmp(&b[0]));
            points.dedup_by(|a, b| a[0] == b[0]);
            if points.is_empty() {
                points.push([0., 0.]);
            }
            shapes.tables.push((shapes.data.len(), points.len()));
            shapes.data.extend(points.iter().flatten());
            let mut area = 0.;
            shapes.data.push(area);
            for i in 1..points.len() {
                area += (points[i][0] - points[i - 1][0]) * (points[i][1] + points[i - 1][1]) * 0.5;
                shapes.data.push(area);
            }
        }
        shapes
    }

    /// The shaper's value at `x` and the area under it from its first point.
    pub(crate) fn evaluate(&self, table: usize, x: f64) -> (f64, f64) {
        let (offset, n) = self.tables[table];
        let point = |k: usize| [self.data[offset + 2 * k], self.data[offset + 2 * k + 1]];
        // The number of points at or left of `x`.
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if point(mid)[0] <= x {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let i = lo.saturating_sub(1);
        let [start, a] = point(i);
        let dx = x - start;
        let y = if i + 1 < n && dx > 0. {
            let [end, b] = point(i + 1);
            a + (b - a) * dx / (end - start)
        } else {
            a
        };
        (y, self.data[offset + 2 * n + i] + 0.5 * (a + y) * dx)
    }
}
