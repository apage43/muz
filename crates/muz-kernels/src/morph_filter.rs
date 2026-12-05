use muz_types::devices::param::fx_morph_filter;
use std::f64::consts::PI;

const STAGES: usize = 3;
const WAYPOINTS: usize = 4;
const GLIDE_SECONDS: f64 = 0.002;
const DENORMAL_FLOOR: f64 = 1e-24;

#[derive(Clone, Copy)]
enum StageMode {
    Bell,
    Notch,
    Lowpass,
    Bandpass,
    HighShelf,
}

#[derive(Clone, Copy)]
struct StagePoint {
    mode: StageMode,
    freq_hz: f64,
    q: f64,
    gain_db: f64,
}

impl StagePoint {
    const fn new(mode: StageMode, freq_hz: f64, q: f64, gain_db: f64) -> Self {
        Self {
            mode,
            freq_hz,
            q,
            gain_db,
        }
    }
}

type PresetBank = [[StagePoint; WAYPOINTS]; STAGES];

/// Six musical Z-Plane filter banks (`preset` 0..=5).
/// Nominal frequencies are authored around `cutoff_hz = 1000 Hz` and shift
/// multiplicatively as `freq * (cutoff_hz / 1000.0)`.
const PRESETS: [PresetBank; 6] = [
    // neuro_talk
    [
        [
            StagePoint::new(StageMode::Bell, 240.0, 2.2, 7.5),
            StagePoint::new(StageMode::Bell, 460.0, 2.8, 9.0),
            StagePoint::new(StageMode::Bell, 920.0, 3.4, 9.5),
            StagePoint::new(StageMode::Bell, 620.0, 2.6, 8.5),
        ],
        [
            StagePoint::new(StageMode::Notch, 680.0, 2.6, 0.0),
            StagePoint::new(StageMode::Notch, 1180.0, 3.2, 0.0),
            StagePoint::new(StageMode::Notch, 520.0, 3.0, 0.0),
            StagePoint::new(StageMode::Notch, 1650.0, 3.4, 0.0),
        ],
        [
            StagePoint::new(StageMode::Bell, 1450.0, 2.4, 6.0),
            StagePoint::new(StageMode::Bell, 2350.0, 3.4, 8.5),
            StagePoint::new(StageMode::Bell, 3100.0, 3.8, 9.0),
            StagePoint::new(StageMode::Bell, 1850.0, 3.0, 7.5),
        ],
    ],
    // dual_notch
    [
        [
            StagePoint::new(StageMode::Notch, 260.0, 2.8, 0.0),
            StagePoint::new(StageMode::Notch, 720.0, 3.4, 0.0),
            StagePoint::new(StageMode::Notch, 1500.0, 3.6, 0.0),
            StagePoint::new(StageMode::Notch, 2600.0, 3.2, 0.0),
        ],
        [
            StagePoint::new(StageMode::Notch, 2800.0, 2.8, 0.0),
            StagePoint::new(StageMode::Notch, 1550.0, 3.4, 0.0),
            StagePoint::new(StageMode::Notch, 680.0, 3.6, 0.0),
            StagePoint::new(StageMode::Notch, 320.0, 3.0, 0.0),
        ],
        [
            StagePoint::new(StageMode::Bell, 900.0, 2.2, 6.5),
            StagePoint::new(StageMode::Bell, 1120.0, 3.0, 8.0),
            StagePoint::new(StageMode::Bell, 2100.0, 3.2, 8.5),
            StagePoint::new(StageMode::Bell, 1350.0, 2.5, 7.0),
        ],
    ],
    // vowel_morph
    [
        [
            StagePoint::new(StageMode::Bell, 310.0, 3.2, 10.0),
            StagePoint::new(StageMode::Bell, 720.0, 3.4, 10.5),
            StagePoint::new(StageMode::Bell, 280.0, 3.6, 9.5),
            StagePoint::new(StageMode::Bell, 450.0, 3.2, 10.0),
        ],
        [
            StagePoint::new(StageMode::Bell, 860.0, 3.8, 8.5),
            StagePoint::new(StageMode::Bell, 1180.0, 3.8, 9.5),
            StagePoint::new(StageMode::Bell, 2250.0, 4.2, 10.0),
            StagePoint::new(StageMode::Bell, 960.0, 3.6, 9.0),
        ],
        [
            StagePoint::new(StageMode::Notch, 1650.0, 2.4, 0.0),
            StagePoint::new(StageMode::Bell, 2650.0, 4.0, 7.0),
            StagePoint::new(StageMode::Bell, 3050.0, 4.4, 7.5),
            StagePoint::new(StageMode::Notch, 1950.0, 2.6, 0.0),
        ],
    ],
    // liquid_sweep
    [
        [
            StagePoint::new(StageMode::Lowpass, 420.0, 0.9, 0.0),
            StagePoint::new(StageMode::Lowpass, 1200.0, 1.4, 0.0),
            StagePoint::new(StageMode::Lowpass, 3600.0, 1.2, 0.0),
            StagePoint::new(StageMode::Lowpass, 9500.0, 0.85, 0.0),
        ],
        [
            StagePoint::new(StageMode::Bell, 260.0, 1.4, 3.5),
            StagePoint::new(StageMode::Bell, 680.0, 1.8, 4.5),
            StagePoint::new(StageMode::Bell, 1650.0, 1.6, 4.0),
            StagePoint::new(StageMode::Bell, 3400.0, 1.4, 4.5),
        ],
        [
            StagePoint::new(StageMode::Notch, 920.0, 1.8, 0.0),
            StagePoint::new(StageMode::Notch, 1450.0, 1.6, 0.0),
            StagePoint::new(StageMode::HighShelf, 4200.0, 0.75, 2.5),
            StagePoint::new(StageMode::HighShelf, 5200.0, 0.75, 4.0),
        ],
    ],
    // acid_comb
    [
        [
            StagePoint::new(StageMode::Bell, 330.0, 3.6, 9.0),
            StagePoint::new(StageMode::Bell, 520.0, 4.2, 10.0),
            StagePoint::new(StageMode::Bell, 740.0, 4.6, 10.5),
            StagePoint::new(StageMode::Bell, 440.0, 4.0, 9.5),
        ],
        [
            StagePoint::new(StageMode::Bell, 495.0, 4.0, 8.5),
            StagePoint::new(StageMode::Bell, 1040.0, 4.6, 9.5),
            StagePoint::new(StageMode::Bell, 1046.0, 4.8, 10.0),
            StagePoint::new(StageMode::Bell, 880.0, 4.2, 9.0),
        ],
        [
            StagePoint::new(StageMode::Notch, 780.0, 3.2, 0.0),
            StagePoint::new(StageMode::Notch, 1580.0, 3.8, 0.0),
            StagePoint::new(StageMode::Bandpass, 1480.0, 1.3, 0.0),
            StagePoint::new(StageMode::Bell, 1760.0, 4.4, 8.5),
        ],
    ],
    // band_sculpt
    [
        [
            StagePoint::new(StageMode::Bell, 210.0, 1.5, 6.0),
            StagePoint::new(StageMode::Bell, 340.0, 2.0, 4.0),
            StagePoint::new(StageMode::Bell, 580.0, 2.2, -6.0),
            StagePoint::new(StageMode::Bell, 420.0, 1.8, -8.0),
        ],
        [
            StagePoint::new(StageMode::Bell, 820.0, 2.0, -4.5),
            StagePoint::new(StageMode::Bell, 1200.0, 2.6, 5.5),
            StagePoint::new(StageMode::Bell, 2400.0, 2.8, 7.5),
            StagePoint::new(StageMode::Bell, 3800.0, 2.4, 8.0),
        ],
        [
            StagePoint::new(StageMode::HighShelf, 3200.0, 0.75, -4.0),
            StagePoint::new(StageMode::HighShelf, 3800.0, 0.75, 1.5),
            StagePoint::new(StageMode::HighShelf, 4800.0, 0.75, 5.0),
            StagePoint::new(StageMode::HighShelf, 6000.0, 0.75, 7.0),
        ],
    ],
];

state!(
    pub(crate) struct SvfState {
        ic1: f64,
        ic2: f64,
    }
);

#[derive(Default, Clone, Copy)]
struct Coefficients([f64; 6]);
impl Coefficients {
    fn new(mode: StageMode, freq_hz: f64, q: f64, gain_db: f64, sample_rate: f64) -> Self {
        let fc = freq_hz.clamp(22.0_f64.min(sample_rate * 0.45), sample_rate * 0.45);
        let q = q.clamp(0.35, 16.0);
        let g0 = (PI * fc / sample_rate).tan();

        let (g, k, m0, m1, m2) = match mode {
            StageMode::Lowpass => (g0, 1.0 / q, 0.0, 0.0, 1.0),
            StageMode::Bandpass => (g0, 1.0 / q, 0.0, 1.0 / q, 0.0),
            StageMode::Notch => (g0, 1.0 / q, 1.0, -1.0 / q, 0.0),
            StageMode::Bell => {
                let a = 10.0_f64.powf(gain_db.clamp(-24.0, 24.0) / 40.0);
                let k_val = 1.0 / (q * a);
                (g0, k_val, 1.0, k_val * (a * a - 1.0), 0.0)
            }
            StageMode::HighShelf => {
                let a = 10.0_f64.powf(gain_db.clamp(-24.0, 24.0) / 40.0);
                let g_hs = (g0 * a.sqrt()).min(15.0);
                let k_val = 1.0 / q;
                (g_hs, k_val, a * a, k_val * (1.0 - a) * a, 1.0 - a * a)
            }
        };

        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;

        Self([a1, a2, a3, m0, m1, m2])
    }
}
impl SvfState {
    fn process(&mut self, x: f64, Coefficients([a1, a2, a3, m0, m1, m2]): Coefficients) -> f64 {
        let v3 = x - self.ic2;
        let v1 = a1 * self.ic1 + a2 * v3;
        let v2 = self.ic2 + a2 * self.ic1 + a3 * v3;
        self.ic1 = flush_denormal(2.0 * v1 - self.ic1);
        self.ic2 = flush_denormal(2.0 * v2 - self.ic2);

        m0 * x + m1 * v1 + m2 * v2
    }
}

#[inline]
fn flush_denormal(x: f64) -> f64 {
    if x.is_finite() && x.abs() >= DENORMAL_FLOOR {
        x
    } else {
        0.0
    }
}

#[inline]
fn glide_step(current: &mut f64, target: f64, coeff: f64) {
    if *current != target {
        *current += (target - *current) * coeff;
        if (target - *current).abs() <= 1e-9 {
            *current = target;
        }
    }
}

#[inline]
fn soft_limit(x: f64) -> f64 {
    const KNEE: f64 = 1.6;
    const HEADROOM: f64 = 0.6;
    if !x.is_finite() {
        return 0.0;
    }
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        x.signum() * (KNEE + HEADROOM * ((ax - KNEE) / HEADROOM).tanh())
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct FilterCache {
    key: Option<([f64; 6], u32, f64)>,
    coefficients: [[Coefficients; STAGES]; 2],
    drive: f64,
    dc_pole: f64,
    bias: f64,
    offset: f64,
    norm: f64,
}

state!(
    pub(crate) struct ZPlane {
        cache: crate::state::Derived<FilterCache>,
        preset: u32,
        initialized: bool,
        current: [f64; 6],
        stages: [[SvfState; STAGES]; 2],
        dc_x1: [f64; 2],
        dc_y1: [f64; 2],
    }
);

impl ZPlane {
    pub(crate) fn tick(&mut self, p: &[f32], rate: f32, input: [f32; 2]) -> [f32; 2] {
        self.preset = (p[fx_morph_filter::PRESET].round() as u32).min((PRESETS.len() - 1) as u32);
        let rate = f64::from(rate);
        let target = [
            p[fx_morph_filter::CUTOFF_HZ].clamp(40., 16_000.),
            p[fx_morph_filter::Q].clamp(0., 1.),
            p[fx_morph_filter::MORPH].clamp(0., 1.),
            p[fx_morph_filter::DRIVE].clamp(0., 24.),
            p[fx_morph_filter::MIX].clamp(0., 1.),
            p[fx_morph_filter::STEREO_OFFSET].clamp(-0.5, 0.5),
        ]
        .map(f64::from);
        if !self.initialized {
            self.current = target;
            self.initialized = true;
        } else if self.current != target {
            let glide = 1.0 - (-1.0 / (GLIDE_SECONDS * rate)).exp();
            for (current, target) in self.current.iter_mut().zip(target) {
                glide_step(current, target, glide);
            }
        }
        let [_, _, morph, drive_db, mix, stereo] = self.current;
        let key = Some((self.current, self.preset, rate));
        if self.cache.0.key != key {
            self.cache.0.coefficients =
                [morph + stereo, morph - stereo].map(|m| self.coefficients(m, rate));
            self.cache.0.drive = 10.0_f64.powf(drive_db / 20.);
            let drive = self.cache.0.drive;
            let bias = 0.08 * ((drive - 1.) / 15.).clamp(0., 1.);
            self.cache.0.bias = bias;
            self.cache.0.offset = bias.tanh();
            self.cache.0.norm = drive.powf(0.55);
            self.cache.0.dc_pole = (-2.0 * PI * 12.0 / rate).exp();
            self.cache.0.key = key;
        }
        std::array::from_fn(|ch| {
            let dry = f64::from(input[ch]);
            let c = &self.cache.0;
            let mut sig = if c.drive <= 1.001 || dry == 0. {
                dry
            } else {
                ((dry * c.drive + c.bias).tanh() - c.offset) / c.norm
            };
            for (state, coeff) in self.stages[ch]
                .iter_mut()
                .zip(self.cache.0.coefficients[ch])
            {
                sig = soft_limit(state.process(sig, coeff));
            }
            let wet = flush_denormal(sig - self.dc_x1[ch] + self.cache.0.dc_pole * self.dc_y1[ch]);
            self.dc_x1[ch] = sig;
            self.dc_y1[ch] = wet;
            if mix >= 1. {
                wet as f32
            } else {
                (dry + (wet - dry) * mix) as f32
            }
        })
    }

    fn coefficients(&self, ch_morph: f64, rate: f64) -> [Coefficients; STAGES] {
        let bank = &PRESETS[self.preset as usize];
        let scaled = ch_morph.clamp(0.0, 1.0) * (WAYPOINTS - 1) as f64;
        let idx0 = (scaled.floor() as usize).min(WAYPOINTS - 2);
        let idx1 = idx0 + 1;
        let frac = scaled - idx0 as f64;

        let cutoff_ratio = (self.current[0] / 1_000.0).clamp(0.04, 16.0);
        // Resonance 0..1 scales Q smoothly from 0.45x to 2.0x and gain depth 0.45x to 1.45x.
        let q_scale = 0.45 + self.current[1] * 1.55;
        let gain_scale = 0.45 + self.current[1] * 1.0;

        bank.map(|points| {
            let p0 = points[idx0];
            let p1 = points[idx1];
            let freq = (p0.freq_hz.powf(1.0 - frac) * p1.freq_hz.powf(frac)) * cutoff_ratio;
            let q = (p0.q.powf(1.0 - frac) * p1.q.powf(frac)) * q_scale;
            let gain = (p0.gain_db + (p1.gain_db - p0.gain_db) * frac) * gain_scale;

            let mode = if frac < 0.5 { p0.mode } else { p1.mode };
            Coefficients::new(mode, freq, q, gain, rate)
        })
    }
}
