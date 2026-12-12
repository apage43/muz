//! Physical tables of the four bowed string families, each tagged with where
//! its numbers come from, and the deterministic builder that turns a family,
//! a quality tier and an instrument seed into one concrete instrument.
//!
//! Every pole of the body is counted once. A fitted bridge mode is either in
//! the string loop (it loads the strings and radiates from its own state), in
//! the recursive radiation bank (below [`RADIATION_SPLIT_HZ`], driven by the
//! bridge-foot force), or a decaying component of the high-frequency residual
//! FIR; [`InstrumentCalibration::build`] makes that partition and
//! [`InstrumentCalibration::pole_overlap`] measures it.

use std::f64::consts::{PI, TAU};

use rustfft::{FftPlanner, num_complex::Complex64};

/// The instrument families of the bowed string section.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StringFamily {
    Violin,
    Viola,
    Cello,
    Contrabass,
}

impl StringFamily {
    pub const ALL: [Self; 4] = [Self::Violin, Self::Viola, Self::Cello, Self::Contrabass];

    /// Provenance-honest name of the nominal body of the family.
    pub fn body_name(self) -> &'static str {
        match self {
            Self::Violin => "violin_standard_a",
            Self::Viola => "viola_standard_a",
            Self::Cello => "cello_standard_a",
            Self::Contrabass => "bass_standard_a",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Violin => 0,
            Self::Viola => 1,
            Self::Cello => 2,
            Self::Contrabass => 3,
        }
    }
}

/// Where a number comes from. Nothing graduates on `Prior`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Provenance {
    /// A literature-order or plausible value nobody measured for this table.
    Prior,
    /// Fitted to published measurements or to scans of this model.
    Fitted,
    /// Taken from an open measured dataset.
    Measured,
}

/// Explicit detail level of the model. Never inferred and never switched
/// while running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QualityTier {
    Monitor,
    Standard,
    Hq,
}

impl QualityTier {
    pub const ALL: [Self; 3] = [Self::Monitor, Self::Standard, Self::Hq];

    /// Internal rate of the string loop over the output rate.
    pub fn oversampling(self) -> usize {
        match self {
            Self::Monitor => 2,
            Self::Standard => 4,
            Self::Hq => 8,
        }
    }

    /// Fitted bridge modes kept inside the string loop.
    pub fn in_loop_modes(self) -> usize {
        match self {
            Self::Monitor => 6,
            Self::Standard => 8,
            Self::Hq => 10,
        }
    }

    /// Modes of the recursive radiation bank.
    pub fn radiation_modes(self) -> usize {
        match self {
            Self::Monitor => 32,
            Self::Standard => 64,
            Self::Hq => 80,
        }
    }

    /// Contact sites across the width of the bow hair.
    pub fn bow_sites(self) -> usize {
        match self {
            Self::Monitor => 1,
            Self::Standard => 2,
            Self::Hq => 3,
        }
    }

    /// First-order sections of the stiffness allpass of each polarization.
    pub fn dispersion_sections(self) -> usize {
        match self {
            Self::Monitor => 2,
            Self::Standard => 4,
            Self::Hq => 8,
        }
    }

    /// Points of the interpolation stencil of the nut and the stopping finger.
    pub fn stencil_points(self) -> usize {
        match self {
            Self::Monitor => 4,
            Self::Standard | Self::Hq => 6,
        }
    }

    /// Whether the string is a coarse one: its nut is one cell and an
    /// allpass instead of an interpolation stencil, its tension follows its
    /// motion at the control rate, and it does not twist under the bow.
    pub fn coarse_nut(self) -> bool {
        self == Self::Monitor
    }

    /// Output samples between two looks of the player at the bow arm and
    /// the left hand; in between, what they do to the strings glides.
    pub fn control_interval(self) -> usize {
        match self {
            Self::Monitor => 8,
            Self::Standard | Self::Hq => 1,
        }
    }

    /// Taps of the high-frequency residual of the body at 48 kHz.
    pub fn residual_taps(self) -> usize {
        match self {
            Self::Monitor => 256,
            Self::Standard | Self::Hq => HF_FIR_TAPS,
        }
    }

    /// Taps of the residual at an output rate of `rate` Hz: as long in
    /// seconds as at 48 kHz, in whole groups of eight.
    pub fn residual_taps_at(self, rate: f64) -> usize {
        let taps = (self.residual_taps() as f64 * rate / 48_000.0)
            .round()
            .max(8.0) as usize;
        taps.next_multiple_of(8)
    }

    pub(crate) fn index(self) -> u32 {
        match self {
            Self::Monitor => 0,
            Self::Standard => 1,
            Self::Hq => 2,
        }
    }
}

/// One string of an instrument.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringSpec {
    pub name: &'static str,
    pub open_midi: f64,
    /// First partial of the open string, Hz.
    pub f0_hz: f64,
    pub length_m: f64,
    pub tension_n: f64,
    pub linear_density_kg_m: f64,
    /// Transverse wave impedance `sqrt(T mu)`, kg/s.
    pub z0: f64,
    /// Inharmonicity coefficient of the open string; stopped at a fraction
    /// `alpha` of its length the string has `b0 / alpha^2`.
    pub stiffness_b0: f64,
    /// Torsional wave impedance (referred to the string surface) over `z0`.
    pub torsion_z_ratio: f64,
    /// Torsional wave speed over the transverse one.
    pub torsion_speed_ratio: f64,
    pub torsion_q: f64,
    /// Decay rate of a partial at `omega` is `loss_s0 + loss_s1 omega^2`, 1/s.
    pub loss_s0: f64,
    pub loss_s1: f64,
    /// Share of a wave's power the pad of a stopping finger absorbs from
    /// one reflection.
    pub flesh_loss: f64,
    /// Axial stiffness `E A`, N: how much the tension rises with amplitude.
    pub axial_stiffness_n: f64,
    /// Of tension, density, length and inharmonicity.
    pub provenance: Provenance,
    pub loss_provenance: Provenance,
    pub torsion_provenance: Provenance,
}

impl StringSpec {
    pub fn wave_speed_m_s(&self) -> f64 {
        (self.tension_n / self.linear_density_kg_m).sqrt()
    }
}

/// Frequency of a MIDI note number at A4 = 440 Hz.
pub fn midi_hz(midi: f64) -> f64 {
    440.0 * 2f64.powf((midi - 69.0) / 12.0)
}

struct StringRow {
    name: &'static str,
    midi: f64,
    tension_n: f64,
    mu: f64,
    b0: f64,
    z_torsion: f64,
    torsion_measured: bool,
}

const fn row(
    name: &'static str,
    midi: f64,
    tension_n: f64,
    mu: f64,
    b0: f64,
    z_torsion: f64,
) -> StringRow {
    StringRow {
        name,
        midi,
        tension_n,
        mu,
        b0,
        z_torsion,
        torsion_measured: false,
    }
}

// String constants: tension, linear density, inharmonicity (measured, from
// open manufacturer-typical and published string tables); torsional impedance
// (prior except where noted).
const VIOLIN_STRINGS: [StringRow; 4] = [
    row("G3", 55.0, 43.0, 0.0026, 2.5e-5, 0.85),
    row("D4", 62.0, 47.5, 0.00128, 2.8e-5, 0.65),
    row("A4", 69.0, 55.5, 0.00067, 3.2e-5, 0.55),
    row("E5", 76.0, 81.0, 0.00043, 5.0e-5, 0.6),
];
const VIOLA_STRINGS: [StringRow; 4] = [
    row("C3", 48.0, 54.1, 0.00563, 4.5e-5, 1.35),
    row("G3", 55.0, 54.1, 0.0025, 3.0e-5, 0.95),
    row("D4", 62.0, 54.1, 0.00112, 2.8e-5, 0.7),
    row("A4", 69.0, 80.4, 0.00074, 4.0e-5, 0.65),
];
const CELLO_STRINGS: [StringRow; 4] = [
    row("C2", 36.0, 131.5, 0.01614, 9.78e-5, 3.5),
    row("G2", 43.0, 135.5, 0.0074, 2.87e-5, 2.4),
    StringRow {
        name: "D3",
        midi: 50.0,
        tension_n: 135.9,
        mu: 0.00331,
        b0: 3.79e-5,
        z_torsion: 1.8,
        torsion_measured: true,
    },
    row("A3", 57.0, 171.0, 0.00185, 3.95e-5, 1.4),
];
const BASS_STRINGS: [StringRow; 5] = [
    row("C1", 24.0, 318.0, 0.06616, 1.7e-4, 10.0),
    row("E1", 28.0, 310.7, 0.04072, 1.4e-4, 8.0),
    row("A1", 33.0, 301.4, 0.02217, 1.0e-4, 5.8),
    row("D2", 38.0, 291.5, 0.01204, 7.5e-5, 4.2),
    row("G2", 43.0, 285.4, 0.00662, 6.0e-5, 3.1),
];

struct FamilyRow {
    length_m: f64,
    /// `loss_s1` of the reference string, fitted to published partial Q.
    loss_s1: f64,
    /// The loss every partial has alike, 1/s: a prior, set so that an open
    /// string plucked and left alone rings about as long as it does on the
    /// instrument.
    loss_s0: f64,
    loss_fitted: bool,
    flesh_loss: f64,
    axial_stiffness_n: f64,
    torsion_speed_ratio: f64,
    /// Centre of the bridge hill, Hz: where the radiation prior turns over.
    hill_hz: f64,
    /// Radiated level of the instrument at unit bridge force, linear.
    output_gain: f64,
    /// Share of the bridge's motion at the notch of the string being played
    /// that the notch of another string has ([`InstrumentCalibration::notch_coupling`]).
    notch_coupling: f64,
}

const FAMILY_ROWS: [FamilyRow; 4] = [
    FamilyRow {
        length_m: 0.328,
        loss_s1: 1.55e-8,
        loss_s0: 2.6,
        loss_fitted: true,
        flesh_loss: 0.16,
        axial_stiffness_n: 2000.0,
        torsion_speed_ratio: 5.6,
        hill_hz: 2600.0,
        output_gain: 0.5,
        notch_coupling: 0.72,
    },
    FamilyRow {
        length_m: 0.375,
        loss_s1: 2.45e-8,
        loss_s0: 2.1,
        loss_fitted: false,
        flesh_loss: 0.16,
        axial_stiffness_n: 2400.0,
        torsion_speed_ratio: 5.4,
        hill_hz: 2050.0,
        output_gain: 0.5,
        notch_coupling: 0.72,
    },
    FamilyRow {
        length_m: 0.69,
        loss_s1: 5.0e-8,
        loss_s0: 1.3,
        loss_fitted: true,
        flesh_loss: 0.165,
        axial_stiffness_n: 6000.0,
        torsion_speed_ratio: 5.16,
        hill_hz: 1200.0,
        output_gain: 0.25,
        notch_coupling: 0.72,
    },
    FamilyRow {
        length_m: 1.06,
        loss_s1: 2.55e-7,
        loss_s0: 0.9,
        loss_fitted: false,
        flesh_loss: 0.18,
        axial_stiffness_n: 10_000.0,
        torsion_speed_ratio: 5.0,
        hill_hz: 650.0,
        output_gain: 0.15,
        notch_coupling: 0.60,
    },
];

/// The open strings of a family, lowest first. A contrabass has four strings
/// unless `low_extension` adds the fifth below them.
pub fn family_strings(family: StringFamily, low_extension: bool) -> Vec<StringSpec> {
    let rows: &[StringRow] = match family {
        StringFamily::Violin => &VIOLIN_STRINGS,
        StringFamily::Viola => &VIOLA_STRINGS,
        StringFamily::Cello => &CELLO_STRINGS,
        StringFamily::Contrabass if low_extension => &BASS_STRINGS,
        StringFamily::Contrabass => &BASS_STRINGS[1..],
    };
    let fam = &FAMILY_ROWS[family.index()];
    let count = rows.len();
    rows.iter()
        .enumerate()
        .map(|(i, r)| {
            let z0 = (r.tension_n * r.mu).sqrt();
            // Thick low strings lose their upper partials sooner than the thin
            // top string; the reference string of each family sits between.
            let rank = if count > 1 {
                i as f64 / (count - 1) as f64
            } else {
                0.5
            };
            let loss_scale = 1.35 - 0.6 * rank;
            // Wound low strings damp torsion faster than thin/plain top strings.
            let torsion_q = match family {
                StringFamily::Violin => 17.0 + 5.0 * rank,
                StringFamily::Viola => 16.0 + 5.0 * rank,
                StringFamily::Cello => 18.3 + 3.0 * rank,
                StringFamily::Contrabass => 17.5 + 3.5 * rank,
            };
            StringSpec {
                name: r.name,
                open_midi: r.midi,
                f0_hz: midi_hz(r.midi),
                length_m: fam.length_m,
                tension_n: r.tension_n,
                linear_density_kg_m: r.mu,
                z0,
                stiffness_b0: r.b0,
                torsion_z_ratio: r.z_torsion / z0,
                torsion_speed_ratio: fam.torsion_speed_ratio,
                torsion_q,
                loss_s0: fam.loss_s0,
                loss_s1: fam.loss_s1 * loss_scale,
                flesh_loss: fam.flesh_loss,
                axial_stiffness_n: fam.axial_stiffness_n,
                provenance: Provenance::Measured,
                loss_provenance: if fam.loss_fitted {
                    Provenance::Fitted
                } else {
                    Provenance::Prior
                },
                torsion_provenance: if r.torsion_measured {
                    Provenance::Measured
                } else {
                    Provenance::Prior
                },
            }
        })
        .collect()
}

/// One mode of the bridge admittance seen by the strings,
///
/// ```text
/// Y(s) = [residue_h cross_hv; cross_hv residue_v] s / (s^2 + s w/q + w^2)
/// ```
///
/// with a rank-one positive semidefinite residue matrix, so that any sum of
/// such modes is positive real. A mode in the string loop radiates from its
/// own state with the given gains and phases.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BridgeModeSpec {
    pub freq_hz: f64,
    pub q: f64,
    /// 1/kg.
    pub residue_h: f64,
    pub residue_v: f64,
    pub cross_hv: f64,
    pub rad_gain_l: f64,
    pub rad_gain_r: f64,
    /// Radians between the mode's velocity and what the channel hears.
    pub rad_phase_l: f64,
    pub rad_phase_r: f64,
    pub provenance: Provenance,
}

impl BridgeModeSpec {
    /// `residue_h + residue_v`: one over the modal mass at the string notch.
    pub fn residue_total(&self) -> f64 {
        self.residue_h + self.residue_v
    }

    /// Direction of the mode's motion at the notch in the H/V plane, radians.
    pub fn angle(&self) -> f64 {
        self.residue_v.sqrt().atan2(self.residue_h.sqrt())
    }

    /// Determinant of the residue matrix: zero for a rank-one mode, never
    /// negative for a passive one.
    pub fn residue_det(&self) -> f64 {
        self.residue_h * self.residue_v - self.cross_hv * self.cross_hv
    }

    /// Largest admittance of the mode, s/kg.
    pub fn peak_admittance(&self) -> f64 {
        self.residue_total() * self.q / (TAU * self.freq_hz)
    }
}

/// How strongly a class of mode radiates, relative to the family prior.
#[derive(Clone, Copy, PartialEq)]
enum Radiator {
    /// The air mode: the monopole that carries the bottom of the range.
    Air,
    /// A plate mode that moves little air.
    Weak,
    /// A main corpus mode.
    Corpus,
    Hill,
}

struct ModeRow {
    freq_hz: f64,
    q: f64,
    theta_deg: f64,
    /// Total residue, 1/kg.
    residue: f64,
    fitted: bool,
    radiator: Radiator,
    /// Lower is kept in the string loop first.
    priority: u8,
}

const fn mode(
    freq_hz: f64,
    q: f64,
    theta_deg: f64,
    residue: f64,
    fitted: bool,
    radiator: Radiator,
    priority: u8,
) -> ModeRow {
    ModeRow {
        freq_hz,
        q,
        theta_deg,
        residue,
        fitted,
        radiator,
        priority,
    }
}

use Radiator::{Air, Corpus, Hill, Weak};

// Bridge driving-point admittance modes, fitted to published signature-mode
// frequencies, dampings and mobility levels (`fitted`) or filled in between
// them (`prior`). Verified positive real on a dense grid when extracted.
const VIOLIN_MODES: [ModeRow; 14] = [
    mode(271.0, 17.0, 28.0, 4.507261, true, Air, 0),
    mode(396.0, 26.0, 18.0, 1.72256, true, Weak, 7),
    mode(460.0, 22.0, 35.0, 2.890265, true, Weak, 6),
    mode(477.0, 32.0, 22.0, 7.960992, true, Corpus, 1),
    mode(522.0, 35.0, 26.0, 8.902376, true, Corpus, 2),
    mode(720.0, 28.0, 32.0, 5.170164, false, Corpus, 10),
    mode(960.0, 24.0, 25.0, 12.063715, true, Corpus, 8),
    mode(1280.0, 22.0, 38.0, 10.967015, false, Corpus, 11),
    mode(1680.0, 20.0, 30.0, 18.472565, false, Corpus, 9),
    mode(2250.0, 10.5, 15.0, 68.66624, true, Hill, 3),
    mode(2620.0, 9.5, 12.0, 102.887159, true, Hill, 4),
    mode(3080.0, 11.0, 20.0, 71.87964, true, Hill, 5),
    mode(4150.0, 16.0, 40.0, 29.334621, false, Hill, 12),
    mode(5400.0, 18.0, 45.0, 15.079644, false, Corpus, 13),
];
const VIOLA_MODES: [ModeRow; 12] = [
    mode(220.0, 16.0, 28.0, 3.110177, true, Air, 0),
    mode(308.0, 24.0, 20.0, 1.209513, true, Weak, 6),
    mode(368.0, 28.0, 22.0, 5.119899, true, Corpus, 1),
    mode(438.0, 30.0, 26.0, 6.421416, true, Corpus, 2),
    mode(610.0, 25.0, 32.0, 3.986053, false, Corpus, 8),
    mode(820.0, 22.0, 25.0, 8.430893, false, Corpus, 7),
    mode(1150.0, 20.0, 36.0, 8.670795, false, Corpus, 9),
    mode(1720.0, 13.0, 16.0, 39.90306, false, Hill, 3),
    mode(2050.0, 12.0, 14.0, 57.962384, false, Hill, 4),
    mode(2480.0, 14.0, 22.0, 40.068771, false, Hill, 5),
    mode(3400.0, 16.0, 42.0, 18.692476, false, Hill, 10),
    mode(4500.0, 18.0, 45.0, 9.424778, false, Corpus, 11),
];
const CELLO_MODES: [ModeRow; 13] = [
    mode(97.0, 15.0, 30.0, 1.137675, true, Air, 0),
    mode(138.0, 20.0, 22.0, 0.520247, false, Weak, 6),
    mode(173.3, 18.5, 16.0, 3.237199, true, Corpus, 1),
    mode(200.0, 22.0, 28.0, 1.713596, true, Corpus, 2),
    mode(209.0, 24.0, 32.0, 1.860346, true, Corpus, 7),
    mode(281.0, 22.0, 25.0, 2.006335, true, Corpus, 8),
    mode(410.0, 20.0, 34.0, 2.576106, false, Corpus, 9),
    mode(620.0, 18.0, 30.0, 3.895575, false, Corpus, 10),
    mode(980.0, 12.0, 14.0, 16.420058, true, Hill, 3),
    mode(1200.0, 11.0, 12.0, 26.046659, true, Hill, 4),
    mode(1480.0, 13.0, 20.0, 17.167595, true, Hill, 5),
    mode(2150.0, 15.0, 38.0, 8.105309, false, Hill, 11),
    mode(3100.0, 16.0, 45.0, 4.869468, false, Corpus, 12),
];
const BASS_MODES: [ModeRow; 11] = [
    mode(62.0, 12.0, 30.0, 0.454484, true, Air, 0),
    mode(112.0, 16.0, 18.0, 1.055575, true, Corpus, 1),
    mode(146.0, 18.0, 26.0, 1.019272, true, Corpus, 2),
    mode(190.0, 18.0, 24.0, 1.06116, true, Corpus, 5),
    mode(250.0, 17.0, 28.0, 1.385997, true, Corpus, 6),
    mode(325.0, 16.0, 30.0, 1.659153, true, Corpus, 7),
    mode(410.0, 15.0, 32.0, 1.889144, false, Corpus, 8),
    mode(560.0, 11.0, 16.0, 4.798069, false, Hill, 3),
    mode(710.0, 11.0, 15.0, 6.894368, false, Hill, 4),
    mode(1150.0, 14.0, 38.0, 3.096713, false, Hill, 9),
    mode(1850.0, 16.0, 45.0, 1.816234, false, Corpus, 10),
];

fn family_modes(family: StringFamily) -> &'static [ModeRow] {
    match family {
        StringFamily::Violin => &VIOLIN_MODES,
        StringFamily::Viola => &VIOLA_MODES,
        StringFamily::Cello => &CELLO_MODES,
        StringFamily::Contrabass => &BASS_MODES,
    }
}

/// One third-octave band of the measured radiation of a family: level of the
/// left and right side lobes over the spherical mean, and the share of the
/// radiated power that is omnidirectional.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DirectionalBand {
    pub fc_hz: f64,
    pub left_db: f64,
    pub right_db: f64,
    pub monopole_frac: f64,
}

const fn band(fc_hz: f64, left_db: f64, right_db: f64, monopole_frac: f64) -> DirectionalBand {
    DirectionalBand {
        fc_hz,
        left_db,
        right_db,
        monopole_frac,
    }
}

// Third-octave directional statistics of each family, aggregated from an open
// anechoic 32-microphone sphere database (measured).
const VIOLIN_BANDS: [DirectionalBand; 21] = [
    band(200.0, 1.03, -0.26, 0.6665),
    band(250.0, 0.55, 0.23, 0.8418),
    band(315.0, 0.38, -0.34, 0.842),
    band(400.0, 0.75, -1.85, 0.2097),
    band(500.0, 2.23, 0.44, 0.3839),
    band(630.0, 3.08, -0.16, 0.0675),
    band(800.0, 2.51, -3.76, 0.1152),
    band(1000.0, -0.44, -2.06, 0.042),
    band(1250.0, -1.88, 1.67, 0.0299),
    band(1600.0, 1.26, 1.71, 0.046),
    band(2000.0, 1.09, 1.16, 0.0013),
    band(2500.0, 0.53, -0.17, 0.1261),
    band(3150.0, -1.59, 0.51, 0.0583),
    band(4000.0, 1.28, 0.84, 0.083),
    band(5000.0, 0.06, 1.9, 0.0224),
    band(6300.0, 2.88, 1.39, 0.0613),
    band(8000.0, 1.82, 2.51, 0.0098),
    band(10000.0, 0.5, 2.23, 0.017),
    band(12500.0, 0.12, 3.35, 0.003),
    band(16000.0, 1.19, 2.25, 0.0311),
    band(20000.0, 1.16, 0.95, 0.0311),
];
const VIOLA_BANDS: [DirectionalBand; 23] = [
    band(125.0, -0.96, 1.33, 0.6451),
    band(160.0, 0.53, 0.51, 0.8426),
    band(200.0, 0.6, -0.09, 0.7785),
    band(250.0, 0.66, -0.27, 0.6361),
    band(315.0, 0.89, -0.61, 0.1389),
    band(400.0, 1.51, -1.3, 0.142),
    band(500.0, 2.23, -1.43, 0.1894),
    band(630.0, 1.87, 0.6, 0.5009),
    band(800.0, 1.96, 1.17, 0.166),
    band(1000.0, 0.28, 0.27, 0.0178),
    band(1250.0, 1.92, -0.12, 0.0206),
    band(1600.0, 0.65, 2.41, 0.0703),
    band(2000.0, 1.92, 0.13, 0.0045),
    band(2500.0, -0.66, 2.09, 0.063),
    band(3150.0, -1.26, 2.27, 0.0009),
    band(4000.0, -0.25, 1.36, 0.0163),
    band(5000.0, -0.59, 2.91, 0.0023),
    band(6300.0, 1.19, 2.9, 0.002),
    band(8000.0, 0.11, 3.74, 0.0641),
    band(10000.0, 0.0, 3.42, 0.0309),
    band(12500.0, 1.01, 2.95, 0.0207),
    band(16000.0, 0.82, 1.17, 0.022),
    band(20000.0, 2.99, 1.4, 0.0168),
];
const CELLO_BANDS: [DirectionalBand; 26] = [
    band(63.0, 0.82, -3.35, 0.4933),
    band(80.0, -0.21, -0.65, 0.8079),
    band(100.0, -0.58, -0.29, 0.3499),
    band(125.0, -0.55, -0.35, 0.8399),
    band(160.0, -0.47, -0.13, 0.7213),
    band(200.0, -0.43, -0.08, 0.6234),
    band(250.0, 0.14, 0.54, 0.5927),
    band(315.0, 0.27, -1.26, 0.2696),
    band(400.0, 0.74, 1.48, 0.0159),
    band(500.0, 0.69, -1.5, 0.062),
    band(630.0, 2.51, 2.05, 0.1797),
    band(800.0, 1.74, 3.07, 0.2665),
    band(1000.0, -0.02, -2.62, 0.0021),
    band(1250.0, 0.06, -0.63, 0.0183),
    band(1600.0, -1.23, -0.61, 0.0866),
    band(2000.0, -1.4, -3.28, 0.0224),
    band(2500.0, -1.48, -2.22, 0.1466),
    band(3150.0, 0.17, -1.44, 0.0278),
    band(4000.0, -1.13, -1.51, 0.0329),
    band(5000.0, -0.15, 0.06, 0.0239),
    band(6300.0, 1.68, 0.65, 0.0898),
    band(8000.0, 0.32, 0.82, 0.0817),
    band(10000.0, -0.01, -0.55, 0.0201),
    band(12500.0, 1.34, -1.28, 0.1286),
    band(16000.0, 3.3, -1.65, 0.063),
    band(20000.0, 1.28, -1.96, 0.063),
];
const BASS_BANDS: [DirectionalBand; 28] = [
    band(40.0, 0.58, -3.17, 0.4288),
    band(50.0, 0.69, -3.22, 0.4862),
    band(63.0, -0.3, -1.36, 0.6401),
    band(80.0, -0.03, -1.87, 0.6707),
    band(100.0, -0.25, -1.12, 0.716),
    band(125.0, 0.46, -1.4, 0.677),
    band(160.0, 0.99, -1.85, 0.6318),
    band(200.0, 1.95, -3.78, 0.2283),
    band(250.0, 0.75, -1.21, 0.0629),
    band(315.0, 0.59, -3.85, 0.1016),
    band(400.0, 1.64, -0.86, 0.0247),
    band(500.0, 0.3, -1.58, 0.2334),
    band(630.0, 0.67, -1.04, 0.1838),
    band(800.0, 0.56, -1.97, 0.0037),
    band(1000.0, -1.19, -3.9, 0.0604),
    band(1250.0, -2.51, -3.67, 0.0348),
    band(1600.0, -1.0, -3.92, 0.0475),
    band(2000.0, -1.39, -3.52, 0.0467),
    band(2500.0, 1.47, -2.44, 0.0257),
    band(3150.0, 0.01, -2.51, 0.0074),
    band(4000.0, 0.86, -0.73, 0.0091),
    band(5000.0, -0.56, -1.39, 0.0187),
    band(6300.0, 0.27, -1.08, 0.0427),
    band(8000.0, 1.65, -1.54, 0.0427),
    band(10000.0, -0.67, -0.93, 0.0427),
    band(12500.0, -0.86, -0.87, 0.0427),
    band(16000.0, -0.24, -1.09, 0.0427),
    band(20000.0, -0.63, -1.88, 0.0427),
];

/// The measured third-octave directional statistics of a family.
pub fn directional_bands(family: StringFamily) -> &'static [DirectionalBand] {
    match family {
        StringFamily::Violin => &VIOLIN_BANDS,
        StringFamily::Viola => &VIOLA_BANDS,
        StringFamily::Cello => &CELLO_BANDS,
        StringFamily::Contrabass => &BASS_BANDS,
    }
}

/// Median levels of partials 1..=10 relative to the first, dB, over the notes
/// of a family played fortissimo and pianissimo in an open anechoic database,
/// and the dynamic range between the two (measured). A reference for what
/// the radiation should come to, not a table the model reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopulationTarget {
    pub h1_to_h10_ff_db: [f64; 10],
    pub h1_to_h10_pp_db: [f64; 10],
    pub dynamic_range_db: f64,
    /// Harmonic centroid at fortissimo over that at pianissimo.
    pub centroid_bloom: f64,
    pub provenance: Provenance,
}

pub fn population_target(family: StringFamily) -> PopulationTarget {
    let (ff, pp, range, bloom) = match family {
        StringFamily::Violin => (
            [
                0.0, -4.94, -8.22, -10.2, -14.84, -19.25, -25.01, -29.2, -27.56, -36.54,
            ],
            [
                0.0, -7.29, -19.69, -22.78, -34.44, -33.87, -41.01, -40.1, -54.43, -56.29,
            ],
            30.98,
            1.665,
        ),
        StringFamily::Viola => (
            [
                0.0, -1.94, -8.77, -12.68, -16.02, -20.4, -26.06, -28.01, -34.11, -35.23,
            ],
            [
                0.0, -7.45, -12.88, -20.01, -26.22, -39.49, -40.76, -48.27, -55.82, -58.89,
            ],
            21.43,
            1.414,
        ),
        StringFamily::Cello => (
            [
                0.0, -6.18, -13.91, -18.55, -21.08, -25.38, -28.45, -32.21, -35.14, -34.63,
            ],
            [
                0.0, -7.71, -20.15, -30.34, -41.81, -42.88, -44.68, -54.34, -61.28, -68.1,
            ],
            21.29,
            1.401,
        ),
        StringFamily::Contrabass => (
            [
                0.0, -10.71, -16.08, -22.14, -34.21, -33.2, -40.48, -48.36, -49.55, -54.39,
            ],
            [
                0.0, -9.62, -23.21, -37.19, -45.81, -48.58, -58.33, -58.2, -64.69, -74.09,
            ],
            19.69,
            1.302,
        ),
    };
    PopulationTarget {
        h1_to_h10_ff_db: ff,
        h1_to_h10_pp_db: pp,
        dynamic_range_db: range,
        centroid_bloom: bloom,
        provenance: Provenance::Measured,
    }
}

/// Above this the body is the high-frequency residual FIR, below it the
/// recursive bank.
pub const RADIATION_SPLIT_HZ: f64 = 2200.0;

/// Most taps of the high-frequency residual FIR at 48 kHz.
pub const HF_FIR_TAPS: usize = 512;

/// One mode of the recursive radiation bank: driven by the bridge-foot force
/// along `drive_angle`, heard by each channel with its own gain and phase.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RadiationModeSpec {
    pub freq_hz: f64,
    pub q: f64,
    /// Direction in the H/V plane of the force that drives the mode, radians.
    pub drive_angle: f64,
    /// Output at resonance per newton of driving force.
    pub gain_l: f64,
    pub gain_r: f64,
    pub phase_l: f64,
    pub phase_r: f64,
    pub provenance: Provenance,
}

/// Deterministic generator behind every seeded choice (xorshift64*).
#[derive(Clone, Copy, Debug)]
pub(crate) struct SeedStream(pub(crate) u64);

impl SeedStream {
    pub(crate) fn new(seed: u64, stream: u64) -> Self {
        let mut z = seed
            .wrapping_add(stream.wrapping_mul(0x9E37_79B9_7F4A_7C15))
            .wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Self((z ^ (z >> 31)) | 1)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in 0..1.
    pub(crate) fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in -1..1.
    pub(crate) fn bipolar(&mut self) -> f64 {
        2.0 * self.unit() - 1.0
    }
}

/// A complete instrument: strings, the modes in the string loop, the
/// radiation bank and the residual FIR.
#[derive(Clone, Debug, PartialEq)]
pub struct InstrumentCalibration {
    pub family: StringFamily,
    pub tier: QualityTier,
    pub instrument_seed: u64,
    /// `<family>_standard_a` for seed 0, with `_v<seed>` appended otherwise.
    pub body_name: String,
    pub strings: Vec<StringSpec>,
    /// Angle of each string's bowing plane at its bridge notch, radians.
    pub notch_angles: Vec<f64>,
    pub in_loop: Vec<BridgeModeSpec>,
    pub radiation: Vec<RadiationModeSpec>,
    /// The modes above [`RADIATION_SPLIT_HZ`] that are not in the string
    /// loop: short-lived, and heard through one finite response
    /// ([`Self::residual_fir`]) for all of them.
    pub residual: Vec<RadiationModeSpec>,
    /// Provenance of the directional gains of the radiation.
    pub directional_provenance: Provenance,
    /// Provenance of the level envelope of the radiation.
    pub envelope_provenance: Provenance,
    pub output_gain: f64,
    /// How much of the bridge's motion a string that is not being played
    /// takes up, and of its own pull gives back, over what the string being
    /// played does. The body's admittance is the one felt at the notch of
    /// the string that drives it; another notch moves with a share of every
    /// mode only, and this is that share folded into one number. Fitted so
    /// that an open string at the unison of a bowed note rings on some
    /// twenty decibels under the note once the bow has left.
    pub notch_coupling: f64,
    /// Static friction coefficient of this instrument's rosined strings.
    pub mu_static: f64,
    pub mu_dynamic: f64,
}

/// Which draw of the unfitted part of the radiation (the signs and tilts
/// of the fitted modes, and the layout of the generated bank) the bodies of
/// each family are built on.
const NOMINAL_DRAW: [u64; 4] = [570, 281, 204, 935];

/// Upper edge of the coherent low register, in multiples of the air mode.
const MONO_END: f64 = 2.8;

/// How far one instrument's body lies from the nominal one of its family:
/// most of its size, and most of each mode's own frequency, damping and
/// radiated level, as shares of the nominal value.
const BODY_SIZE_SPREAD: f64 = 0.012;
const IN_LOOP_FREQ_SPREAD: f64 = 0.006;
const IN_LOOP_HILL_FREQ_SPREAD: f64 = 0.036;
const IN_LOOP_HILL_Q_SPREAD: f64 = 0.16;
const IN_LOOP_HILL_LEVEL_SPREAD: f64 = 0.20;
const MODE_FREQ_SPREAD: f64 = 0.028;
const MODE_Q_SPREAD: f64 = 0.10;
const MODE_LEVEL_SPREAD: f64 = 0.12;

/// Level of the radiation prior at `hz`: flat to a little past the bridge
/// hill, falling ~5.1 dB per octave (`hz^-0.85`) to 12 kHz, with a smooth
/// air-radiation rolloff above 14 kHz.
fn envelope(family: StringFamily, hz: f64) -> f64 {
    let knee = 1.3 * FAMILY_ROWS[family.index()].hill_hz;
    let base = if hz <= knee {
        1.0
    } else {
        (hz / knee).powf(-0.85)
    };
    if hz <= 12_000.0 {
        base
    } else {
        let excess = (hz - 12_000.0) / 4_000.0;
        base / (1.0 + excess * excess).powf(0.75)
    }
}

/// Measured side-lobe levels and monopole share at `hz`, interpolated over
/// log frequency between band centres.
fn directional_at(family: StringFamily, hz: f64) -> (f64, f64, f64) {
    let bands = directional_bands(family);
    let first = bands[0];
    let last = bands[bands.len() - 1];
    if hz <= first.fc_hz {
        return (first.left_db, first.right_db, first.monopole_frac);
    }
    if hz >= last.fc_hz {
        return (last.left_db, last.right_db, last.monopole_frac);
    }
    let at = bands.partition_point(|b| b.fc_hz <= hz);
    let (a, b) = (bands[at - 1], bands[at]);
    let t = (hz / a.fc_hz).ln() / (b.fc_hz / a.fc_hz).ln();
    (
        a.left_db + t * (b.left_db - a.left_db),
        a.right_db + t * (b.right_db - a.right_db),
        a.monopole_frac + t * (b.monopole_frac - a.monopole_frac),
    )
}

/// How often the two sides of an instrument hear a mode with one sign, when
/// `monopole` of the power it radiates goes out alike in all directions.
/// Each side hears the omnidirectional part, of amplitude `sqrt(monopole)`,
/// plus the rest, which the two sides hear anywhere between alike (a lobe
/// to the front) and opposed (one lobe to each side), every orientation as
/// likely as any other. The signs differ only where the rest is both the
/// larger part and turned more to the sides than the omnidirectional part
/// makes up for.
fn in_phase_share(monopole: f64) -> f64 {
    let monopole = monopole.clamp(0.0, 1.0);
    if monopole >= 0.5 {
        1.0
    } else {
        0.5 * (1.0 + (monopole / (1.0 - monopole)).sqrt())
    }
}

/// Gains and phases with which the two channels hear a mode at `hz` whose
/// radiated level is `level`: near-monopole and in-phase below the body's
/// diffraction transition (`2.8 * A0`) so a single instrument does not smear
/// low-mid chest across L/R, transitioning smoothly to the measured directional
/// lobes above `5.5 * A0`.
fn channel_response(
    family: StringFamily,
    hz: f64,
    level: f64,
    rng: &mut SeedStream,
) -> (f64, f64, f64, f64) {
    let (left_db, right_db, monopole) = directional_at(family, hz);
    let gain_l = level * 10f64.powf(left_db / 20.0);
    let gain_r = level * 10f64.powf(right_db / 20.0);
    // Sign of the mode among its neighbours, and a tilt off pure velocity.
    let polarity = if rng.unit() < 0.5 { 0.0 } else { PI };
    let phase_l = polarity + 0.5 * rng.bipolar();
    let coherent = rng.unit() < in_phase_share(monopole);
    let spread = 0.5 * rng.bipolar();
    let phase_r = if coherent {
        phase_l + 0.3 * spread
    } else {
        phase_l + PI + spread
    };
    let a0 = family_modes(family)[0].freq_hz;
    let width = ((hz / a0 - MONO_END) / (5.5 - MONO_END)).clamp(0.0, 1.0);
    narrow_mode(gain_l, gain_r, phase_l, phase_r, width)
}

/// Scale only the side component of a mode. Gains and phases form one
/// complex response per channel. Forcing their signs to agree would turn
/// cancellation into reinforcement and change the timbre heard in mono.
fn narrow_mode(
    gain_l: f64,
    gain_r: f64,
    phase_l: f64,
    phase_r: f64,
    width: f64,
) -> (f64, f64, f64, f64) {
    if width >= 1.0 {
        return (gain_l, gain_r, phase_l, phase_r);
    }
    let (sl, cl) = phase_l.sin_cos();
    let (sr, cr) = phase_r.sin_cos();
    let mix = |a: f64, b: f64| {
        let x = a * gain_l * cl + b * gain_r * cr;
        let y = a * gain_l * sl + b * gain_r * sr;
        (x.hypot(y), y.atan2(x))
    };
    let same = 0.5 * (1.0 + width);
    let cross = 1.0 - same;
    let (l, pl) = mix(same, cross);
    let (r, pr) = mix(cross, same);
    (l, r, pl, pr)
}

impl InstrumentCalibration {
    /// Builds the instrument of `family` at `tier`. Seed 0 is the nominal
    /// body; any other seed is another instrument off the same bench: the
    /// same modes in the same order, the whole body a little larger or
    /// smaller, and each mode moved a little further in frequency, damping,
    /// coupling and radiation. Every seed keeps every residue matrix rank
    /// one and positive semidefinite.
    pub fn build(
        family: StringFamily,
        tier: QualityTier,
        instrument_seed: u64,
        low_extension: bool,
    ) -> Self {
        let fam = &FAMILY_ROWS[family.index()];
        let strings = family_strings(family, low_extension);
        let varied = instrument_seed != 0;
        // Stream 1: the fitted modes. Stream 2: the generated bank. Stream 3:
        // the residual FIR. Stream 4: friction. What a body is made of (the
        // signs and tilts of its modes, the layout of the generated bank
        // and of the residual) comes from the streams of seed 0; the
        // streams of the instrument's own seed only say how far each of
        // those lies from the nominal one.
        let mut vary = SeedStream::new(instrument_seed, 1);
        // Limit independent deviations of the body and bridge from their
        // fitted response. The viola hill straddles the recursive/FIR
        // split. Close spacing here keeps a vibrato sweep moving across
        // the same group of resonances on different instruments.
        let variation = if family == StringFamily::Viola {
            0.25
        } else {
            0.5
        };
        let offset = |rng: &mut SeedStream, amount: f64| {
            if varied { amount * rng.bipolar() } else { 0.0 }
        };
        let jitter = |rng: &mut SeedStream, amount: f64| 1.0 + offset(rng, amount * variation);
        let ratio_jitter = |rng: &mut SeedStream, amount: f64| -> f64 {
            if varied {
                (1.0 + amount * variation).powf(rng.bipolar())
            } else {
                1.0
            }
        };
        // The violin section needs the full variation in overall size
        // to spread its strongest resonance. Move all poles together.
        let size_spread = if family == StringFamily::Violin {
            BODY_SIZE_SPREAD
        } else {
            BODY_SIZE_SPREAD * variation
        };
        let size = 1.0 + offset(&mut vary, size_spread);

        let rows = family_modes(family);
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by_key(|&i| rows[i].priority);
        let in_loop_rows: Vec<usize> = {
            let mut kept: Vec<usize> = order.iter().copied().take(tier.in_loop_modes()).collect();
            kept.sort_unstable();
            kept
        };

        // Radiated level at resonance of a mode of each class, over the prior.
        let class_level = |radiator: Radiator| match radiator {
            Air => 1.0,
            Weak => 0.3,
            Corpus => 1.0,
            Hill => 1.35,
        };

        let mut in_loop = Vec::new();
        let mut radiation = Vec::new();
        let mut fitted_residual = Vec::new();
        let phase_decorrelate_hz = 1.6 * rows[0].freq_hz;
        // Band-coherent polarity decorrelation on radiation above 1.6 * A0:
        // flips mode polarity (0 or PI) in smooth frequency bands across
        // section players so upper plate and Bridge-Hill radiation decorrelate
        // while staying coherent with neighboring modes inside each body.
        let mut phase_rng = SeedStream::new(instrument_seed, 6);
        let hill_band_flip = if varied && SeedStream::new(instrument_seed, 7).unit() < 0.5 {
            PI
        } else {
            0.0
        };
        let phase_offset = if varied { TAU * phase_rng.unit() } else { 0.0 };
        let phase_delay_s = if varied {
            0.00025 * phase_rng.unit()
        } else {
            0.0
        };
        let phase_shift = |hz: f64| -> f64 {
            if family == StringFamily::Viola {
                // Keep the upper plate, bridge and residual on one
                // polarity across the viola's crossover.
                return if hz > MONO_END * rows[0].freq_hz {
                    hill_band_flip
                } else {
                    0.0
                };
            }
            if varied && hz > phase_decorrelate_hz {
                let angle = phase_offset + TAU * phase_delay_s * (hz - phase_decorrelate_hz);
                if angle.cos() < 0.0 { PI } else { 0.0 }
            } else {
                0.0
            }
        };
        let draw = NOMINAL_DRAW[family.index()];
        let mut shape = SeedStream::new(0, 1 + 16 * (family.index() as u64 + 1) + 64 * draw);
        for (i, r) in rows.iter().enumerate() {
            let is_in_loop = in_loop_rows.contains(&i);
            let is_hill = r.radiator == Hill && r.freq_hz >= phase_decorrelate_hz;
            let freq_spread = match (family, is_hill, is_in_loop) {
                // The violin hill needs the full spread for section playing.
                (StringFamily::Violin, true, _) => IN_LOOP_HILL_FREQ_SPREAD,
                (_, true, _) => IN_LOOP_HILL_FREQ_SPREAD * variation,
                (_, false, true) => IN_LOOP_FREQ_SPREAD * variation,
                (_, false, false) => MODE_FREQ_SPREAD * variation,
            };
            let q_spread = if is_hill {
                IN_LOOP_HILL_Q_SPREAD
            } else {
                MODE_Q_SPREAD
            };
            let level_spread = if is_hill {
                IN_LOOP_HILL_LEVEL_SPREAD
            } else {
                MODE_LEVEL_SPREAD
            };
            let freq_hz = r.freq_hz * size * (1.0 + offset(&mut vary, freq_spread));
            let q = r.q
                * if is_hill {
                    ratio_jitter(&mut vary, q_spread)
                } else {
                    jitter(&mut vary, q_spread)
                };
            let residue = r.residue * jitter(&mut vary, 0.08);
            let theta = (r.theta_deg + offset(&mut vary, 3.0 * variation))
                .clamp(2.0, 88.0)
                .to_radians();
            let level = envelope(family, freq_hz)
                * class_level(r.radiator)
                * if is_hill {
                    ratio_jitter(&mut vary, level_spread)
                } else {
                    jitter(&mut vary, level_spread)
                };
            // A mode retains its fitted directivity as its pole moves.
            let (gain_l, gain_r, mut phase_l, mut phase_r) =
                channel_response(family, r.freq_hz, level, &mut shape);
            if r.radiator == Air {
                // The air mode is the monopole: both channels, one sign.
                phase_l = 0.0;
                phase_r = 0.0;
            } else if is_hill && is_in_loop {
                // Keep A0 and low Corpus coherent, but flip Bridge-Hill mode
                // polarity per instrument seed even inside the loop.
                phase_l += hill_band_flip;
                phase_r += hill_band_flip;
            } else if !is_in_loop {
                let shift = phase_shift(freq_hz);
                phase_l += shift;
                phase_r += shift;
            }
            let provenance = if r.fitted {
                Provenance::Fitted
            } else {
                Provenance::Prior
            };
            if is_in_loop {
                let (c, s) = (theta.cos(), theta.sin());
                let spec = BridgeModeSpec {
                    freq_hz,
                    q,
                    residue_h: residue * c * c,
                    residue_v: residue * s * s,
                    cross_hv: residue * c * s,
                    rad_gain_l: 0.0,
                    rad_gain_r: 0.0,
                    rad_phase_l: phase_l,
                    rad_phase_r: phase_r,
                    provenance,
                };
                // The gains are per unit modal velocity; `level` is per
                // newton at resonance.
                let peak = spec.peak_admittance();
                in_loop.push(BridgeModeSpec {
                    rad_gain_l: gain_l / peak,
                    rad_gain_r: gain_r / peak,
                    ..spec
                });
            } else {
                let mode = RadiationModeSpec {
                    freq_hz,
                    q,
                    drive_angle: theta,
                    gain_l,
                    gain_r,
                    phase_l,
                    phase_r,
                    provenance,
                };
                if freq_hz < RADIATION_SPLIT_HZ {
                    radiation.push(mode);
                } else {
                    fitted_residual.push(mode);
                }
            }
        }

        // A seed may not move a bank mode onto a neighbour in the string
        // loop: the two stay separate resonances.
        for b in &mut radiation {
            for m in &in_loop {
                let guard = 1.05 * (b.freq_hz / b.q).min(m.freq_hz / m.q);
                if (b.freq_hz - m.freq_hz).abs() < guard {
                    b.freq_hz = if b.freq_hz >= m.freq_hz {
                        m.freq_hz + guard
                    } else {
                        m.freq_hz - guard
                    };
                }
            }
        }

        // The generated bank: the long-ringing wood modes nobody fitted.
        let generated = tier.radiation_modes().saturating_sub(radiation.len());
        let density_scale = if tier == QualityTier::Hq {
            (QualityTier::Standard.radiation_modes() as f64 / tier.radiation_modes() as f64).sqrt()
        } else {
            1.0
        };
        let low = 1.08 * rows[0].freq_hz;
        let slot = (RADIATION_SPLIT_HZ - low) / generated.max(1) as f64;
        let mut layout = SeedStream::new(0, 2 + 16 * (family.index() as u64 + 1) + 64 * draw);
        let mut vary = SeedStream::new(instrument_seed, 2);
        for j in 0..generated {
            let mut freq_hz = (low + (j as f64 + 0.5 + 0.38 * layout.bipolar()) * slot)
                * size
                * jitter(&mut vary, MODE_FREQ_SPREAD);
            let freq_taper =
                1.0 - 0.14 * ((freq_hz - low) / (RADIATION_SPLIT_HZ - low)).clamp(0.0, 1.0);
            let q = ((22.0 + 5.0 * layout.unit()) * freq_taper * jitter(&mut vary, MODE_Q_SPREAD))
                .clamp(15.0, 27.0);
            // Keep clear of every mode in the string loop by more than the
            // narrower of the two resonances, so that no two are one pole.
            let clear = |hz: f64| {
                hz > 0.5 * low
                    && hz < RADIATION_SPLIT_HZ - 1.0
                    && in_loop
                        .iter()
                        .all(|m| (hz - m.freq_hz).abs() >= 1.25 * (hz / q).min(m.freq_hz / m.q))
            };
            if !clear(freq_hz) {
                // The nearest free place, looking both ways.
                let step = 0.25 * freq_hz / q;
                freq_hz = (1..400)
                    .flat_map(|k| [freq_hz + k as f64 * step, freq_hz - k as f64 * step])
                    .find(|&hz| clear(hz))
                    .unwrap_or(freq_hz);
            }
            let strength = (0.16 + 1.04 * layout.unit().powf(1.6)) * density_scale;
            let level = envelope(family, freq_hz) * strength * jitter(&mut vary, MODE_LEVEL_SPREAD);
            let (gain_l, gain_r, mut phase_l, mut phase_r) =
                channel_response(family, freq_hz, level, &mut layout);
            let shift = phase_shift(freq_hz);
            phase_l += shift;
            phase_r += shift;
            radiation.push(RadiationModeSpec {
                freq_hz,
                q,
                drive_angle: (50.0 * layout.unit()).to_radians(),
                gain_l,
                gain_r,
                phase_l,
                phase_r,
                provenance: Provenance::Prior,
            });
        }
        radiation.sort_by(|a, b| a.freq_hz.total_cmp(&b.freq_hz));

        let residual = residual_modes(family, instrument_seed, size, fitted_residual);

        let count = strings.len();
        let spread = match family {
            StringFamily::Violin | StringFamily::Viola => 22.0f64,
            StringFamily::Cello => 25.0,
            StringFamily::Contrabass => 27.0,
        }
        .to_radians();
        let notch_angles = (0..count)
            .map(|i| spread * (2.0 * i as f64 / (count - 1).max(1) as f64 - 1.0))
            .collect();

        let mut rosin = SeedStream::new(instrument_seed, 4);
        let body_name = if varied {
            format!("{}_v{instrument_seed}", family.body_name())
        } else {
            family.body_name().to_owned()
        };
        Self {
            family,
            tier,
            instrument_seed,
            body_name,
            strings,
            notch_angles,
            in_loop,
            radiation,
            residual,
            directional_provenance: Provenance::Measured,
            envelope_provenance: Provenance::Prior,
            output_gain: fam.output_gain,
            notch_coupling: fam.notch_coupling,
            mu_static: 0.8 * jitter(&mut rosin, 0.03),
            mu_dynamic: 0.3 * jitter(&mut rosin, 0.03),
        }
    }

    /// Smallest distance between a mode in the string loop and a mode of the
    /// radiation bank, in units of the narrower of the two half-power
    /// bandwidths. Above one, the two are separate resonances: no pole is
    /// counted twice.
    pub fn pole_overlap(&self) -> f64 {
        let mut closest = f64::INFINITY;
        for a in &self.in_loop {
            for b in &self.radiation {
                let width = (a.freq_hz / a.q).min(b.freq_hz / b.q);
                closest = closest.min((a.freq_hz - b.freq_hz).abs() / width);
            }
        }
        closest
    }

    /// Smallest eigenvalue of the real part of the continuous-time admittance
    /// of the modes in the string loop over a log grid of `points`
    /// frequencies, s/kg: never negative for a passive bridge.
    pub fn min_admittance_real_part(&self, points: usize) -> f64 {
        let mut least = f64::INFINITY;
        for i in 0..points {
            let hz = 20.0 * (1000.0f64).powf(i as f64 / (points - 1).max(1) as f64);
            let w = TAU * hz;
            let (mut hh, mut vv, mut hv) = (0.0, 0.0, 0.0);
            for m in &self.in_loop {
                let wk = TAU * m.freq_hz;
                // Re{ jw / (wk^2 - w^2 + j w wk / q) }
                let (re, im) = (wk * wk - w * w, w * wk / m.q);
                let g = w * im / (re * re + im * im);
                hh += m.residue_h * g;
                vv += m.residue_v * g;
                hv += m.cross_hv * g;
            }
            let mean = 0.5 * (hh + vv);
            let diff = (0.25 * (hh - vv).powi(2) + hv * hv).sqrt();
            least = least.min(mean - diff);
        }
        least
    }
}

/// The modes of the stereo residual above [`RADIATION_SPLIT_HZ`]: a dense
/// set of short-lived ones, their level the family prior, heard by the two
/// channels as alike as the measured monopole share says. `fitted` holds the
/// fitted modes above the split that are not in the string loop, already
/// those of this instrument; the rest are the nominal body's, moved as far
/// as a body `size` times the nominal one of seed `instrument_seed` has
/// them. The residual hears one mix of the two bridge-foot forces, so the
/// drive angles say nothing here.
fn residual_modes(
    family: StringFamily,
    instrument_seed: u64,
    size: f64,
    fitted: Vec<RadiationModeSpec>,
) -> Vec<RadiationModeSpec> {
    let mut rng = SeedStream::new(0, 3 + 16 * (family.index() as u64 + 1));
    let mut vary = SeedStream::new(instrument_seed, 3);
    let mut phase_rng = SeedStream::new(instrument_seed, 6);
    let jitter = |rng: &mut SeedStream, amount: f64| -> f64 {
        if instrument_seed != 0 {
            1.0 + amount * rng.bipolar()
        } else {
            1.0
        }
    };
    let mut modes = fitted;
    let mut hz = RADIATION_SPLIT_HZ + 20.0;
    while hz < 16_000.0 {
        let q = 6.8 + 3.2 * rng.unit();
        let mean_spacing = 26.0 + 0.0065 * hz;
        let overlap = (hz / q) / mean_spacing;
        // Normalize against the nominal modal overlap at the split so denser
        // high-frequency modes track `envelope()` without upward overlap creep.
        let density_norm = (2.88 / overlap.max(0.5)).sqrt();
        let strength = (0.46 + 0.32 * rng.unit()) * density_norm;
        let level = envelope(family, hz) * strength;
        let (gain_l, gain_r, _, _) = channel_response(family, hz, level, &mut rng);
        let (_, _, monopole) = directional_at(family, hz);
        let mut phase_l = TAU * rng.unit();
        let mut phase_r = if rng.unit() < in_phase_share(monopole) {
            phase_l
        } else {
            TAU * rng.unit()
        };
        if instrument_seed != 0 {
            // Randomize the fine structure above the bridge. For viola,
            // preserve the first kHz above the split and fade diversity
            // in over the next kHz. Propagation delay remains causal.
            let diversity = if family == StringFamily::Viola {
                ((hz - RADIATION_SPLIT_HZ - 1_000.0) / 1_000.0).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let offset = TAU * phase_rng.unit() * diversity;
            phase_l += offset;
            phase_r += offset;
        }
        let (moved, level_jitter) = (
            size * jitter(&mut vary, MODE_FREQ_SPREAD),
            jitter(&mut vary, MODE_LEVEL_SPREAD),
        );
        modes.push(RadiationModeSpec {
            freq_hz: hz * moved,
            q: q * jitter(&mut vary, MODE_Q_SPREAD),
            drive_angle: 0.0,
            gain_l: gain_l * level_jitter,
            gain_r: gain_r * level_jitter,
            phase_l,
            phase_r,
            provenance: Provenance::Prior,
        });
        // Modal overlap grows with frequency: the spacing can widen with it.
        hz += mean_spacing * (0.72 + 0.56 * rng.unit());
    }
    modes
}

/// Minimum-phase 1/3-octave spectral envelope normalization for a multi-mode
/// residual FIR channel: clamps narrowband modal ripple and smooths accidental
/// 1/3-octave lumps against the family's radiation envelope while preserving
/// natural modal decay, causality, onset smoothness, and L/R stereo coloration.
fn smooth_residual_ripple(
    family: StringFamily,
    is_right: bool,
    ir: &mut [f64],
    rate: f64,
    delay_samples: f64,
    onset: f64,
    fade: usize,
) {
    let taps = ir.len();
    let n = (taps * 4).next_power_of_two();
    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let ifft = planner.plan_fft_inverse(n);

    let bins = n / 2 + 1;
    let df = rate / n as f64;
    let f_lo = RADIATION_SPLIT_HZ;
    let f_hi = (0.46 * rate).min(16_000.0);
    if f_hi <= f_lo {
        return;
    }

    let eps = 1e-12;
    let inv_n = 1.0 / n as f64;
    let half_third = 2f64.powf(1.0 / 6.0);
    let db_to_np = std::f64::consts::LN_10 / 20.0;
    // Soft-knee deadzone limiter: leave natural modal ridges untouched near
    // the split (preserving vibrato AM contour on upper partials) while
    // clamping deep Rayleigh notches and rogue spikes toward ±2.6 dB.
    let dev_ceil_np = 2.6 * db_to_np;
    let soft_clamp = |x: f64, knee: f64, ceil: f64| -> f64 {
        let a = x.abs();
        if a <= knee {
            x
        } else {
            let head = ceil - knee;
            x.signum() * (knee + head * ((a - knee) / head).tanh())
        }
    };
    let max_band_dev_np = 1.5 * db_to_np;
    let max_boost_np = 16.0 * db_to_np;
    let max_cut_np = -16.0 * db_to_np;
    let edge_hz = 220.0;
    // Scale the envelope-tracking onset with each family's bridge hill so all
    // fitted residual modes (up to ~2.2 * hill_hz) keep their natural contour
    // for vibrato AM while the upper HF tail tracks `envelope()` cleanly.
    let env_start_hz = 2.4 * FAMILY_ROWS[family.index()].hill_hz;

    // Analytical smooth log-magnitude target: envelope(f) * directional(f),
    // anchored to the lower-passband (2.3-3.5 kHz) RMS level of the raw
    // residual FIR so the residual meets the recursive bank at exact level
    // while tracking the recalibrated HF slope cleanly above `env_start_hz`.
    let target_raw: Vec<f64> = (0..bins)
        .map(|k| {
            let hz = (k as f64 * df).max(f_lo);
            let (left_db, right_db, _) = directional_at(family, hz);
            let dir_db = if is_right { right_db } else { left_db };
            (envelope(family, hz) * 10f64.powf(dir_db / 20.0))
                .max(eps)
                .ln()
        })
        .collect();
    let lo_pass = ((f_lo / df).ceil() as usize).max(1);
    let hi_pass = ((f_hi / df).floor() as usize).min(bins - 1);
    let lo_anchor = ((2_300.0 / df).ceil() as usize).max(lo_pass);
    let hi_anchor = ((3_500.0_f64.min(f_hi) / df).floor() as usize).min(hi_pass);

    let mut spec = vec![Complex64::new(0.0, 0.0); n];
    let mut corr_log = vec![Complex64::new(0.0, 0.0); n];
    let mut cep = vec![Complex64::new(0.0, 0.0); n];
    let mut pow_prefix = vec![0.0f64; bins + 1];
    let mut mean_offset = 0.0f64;
    let mut orig_anchor_pow = 0.0f64;

    // Two strictly causal minimum-phase cepstral passes handle >99% of the
    // spectrum without disturbing natural modal ridges or onset crispness.
    for pass in 0..2 {
        spec.fill(Complex64::new(0.0, 0.0));
        for (i, &x) in ir.iter().enumerate() {
            spec[i] = Complex64::new(x, 0.0);
        }
        fft.process(&mut spec);

        pow_prefix[0] = 0.0;
        for k in 0..bins {
            pow_prefix[k + 1] = pow_prefix[k] + spec[k].norm_sqr();
        }
        if pass == 0 {
            let anchor_count = (hi_anchor.saturating_sub(lo_anchor) + 1).max(1) as f64;
            orig_anchor_pow = (pow_prefix[hi_anchor + 1] - pow_prefix[lo_anchor]) / anchor_count;
            let target_anchor_log =
                (lo_anchor..=hi_anchor).map(|k| target_raw[k]).sum::<f64>() / anchor_count;
            mean_offset = 0.5 * orig_anchor_pow.max(eps * eps).ln() - target_anchor_log;
        }

        corr_log.fill(Complex64::new(0.0, 0.0));
        for k in 1..bins {
            let hz = k as f64 * df;
            if hz < f_lo - edge_hz || hz > f_hi + edge_hz {
                continue;
            }
            let blend = if hz < f_lo {
                0.5 - 0.5 * (PI * (hz - (f_lo - edge_hz)) / edge_hz).cos()
            } else if hz > f_hi {
                0.5 + 0.5 * (PI * (hz - f_hi) / edge_hz).cos()
            } else {
                1.0
            };
            let lo = ((hz / half_third / df).floor() as usize).max(1);
            let hi = ((hz * half_third / df).ceil() as usize).min(bins - 1);
            let count = (hi - lo + 1).max(1) as f64;
            let smooth_log = 0.5
                * ((pow_prefix[hi + 1] - pow_prefix[lo]) / count)
                    .max(eps * eps)
                    .ln();
            let mag_log = spec[k].norm().max(eps).ln();
            let diff = mag_log - smooth_log;
            let target_log = target_raw[k] + mean_offset;
            let env_blend = ((hz - env_start_hz) / 1_200.0).clamp(0.0, 1.0);
            let band_err = smooth_log - target_log;
            let clamped_smooth = target_log + max_band_dev_np * (band_err / max_band_dev_np).tanh();
            let desired_smooth = smooth_log + env_blend * (clamped_smooth - smooth_log);
            let hf_t = ((hz - 3_400.0) / 800.0).clamp(0.0, 1.0);
            let dev_knee_np = (2.3 - 0.6 * hf_t) * db_to_np;
            let desired_log = desired_smooth + soft_clamp(diff, dev_knee_np, dev_ceil_np);
            let corr = (desired_log - mag_log).clamp(max_cut_np, max_boost_np) * blend;
            corr_log[k] = Complex64::new(corr, 0.0);
            if k < n / 2 {
                corr_log[n - k] = Complex64::new(corr, 0.0);
            }
        }

        // Build a strictly causal minimum-phase equalizer via the real cepstrum.
        ifft.process(&mut corr_log);
        cep.fill(Complex64::new(0.0, 0.0));
        cep[0] = corr_log[0] * inv_n;
        for i in 1..n / 2 {
            cep[i] = corr_log[i] * (2.0 * inv_n);
        }
        cep[n / 2] = corr_log[n / 2] * inv_n;
        fft.process(&mut cep);
        for k in 0..n {
            spec[k] *= cep[k].exp();
        }
        ifft.process(&mut spec);

        for (i, out) in ir.iter_mut().enumerate() {
            let t = i as f64 - delay_samples;
            if t <= 0.0 {
                *out = 0.0;
                continue;
            }
            let w_on = if pass == 1 && t < onset {
                0.5 - 0.5 * (PI * t / onset).cos()
            } else {
                1.0
            };
            let from_end = taps - 1 - i;
            let w_fade = if from_end < fade {
                0.5 - 0.5 * (PI * from_end as f64 / fade as f64).cos()
            } else {
                1.0
            };
            *out = spec[i].re * inv_n * w_on * w_fade;
        }
    }

    // Isolated non-minimum-phase zero guard via idempotent alternating
    // projections (POCS): lifts only isolated bins outside [-3.0, +3.1] dB
    // while enforcing exact causal support and onset-envelope bounds without
    // repeatedly multiplying by the onset/fade windows.
    let peak = ir.iter().map(|x| x.abs()).fold(0.0f64, f64::max).max(eps);
    let notch_floor_np = -3.1 * db_to_np;
    let peak_ceil_np = 3.4 * db_to_np;
    let lo_guard = ((2_500.0 / df).floor() as usize).max(lo_pass);
    for _ in 0..8 {
        spec.fill(Complex64::new(0.0, 0.0));
        for (i, &x) in ir.iter().enumerate() {
            spec[i] = Complex64::new(x, 0.0);
        }
        fft.process(&mut spec);
        pow_prefix[0] = 0.0;
        for k in 0..bins {
            pow_prefix[k + 1] = pow_prefix[k] + spec[k].norm_sqr();
        }
        let mut touched = false;
        for k in lo_guard..=hi_pass {
            let hz = k as f64 * df;
            let lo = ((hz / half_third / df).floor() as usize).max(1);
            let hi = ((hz * half_third / df).ceil() as usize).min(bins - 1);
            let count = (hi - lo + 1).max(1) as f64;
            let smooth_log = 0.5
                * ((pow_prefix[hi + 1] - pow_prefix[lo]) / count)
                    .max(eps * eps)
                    .ln();
            let mag = spec[k].norm();
            let floor_mag = (smooth_log + notch_floor_np).exp();
            let ceil_mag = (smooth_log + peak_ceil_np).exp();
            let clamped = mag.clamp(floor_mag, ceil_mag);
            if (clamped - mag).abs() > 1e-12 && mag > eps {
                let scale = clamped / mag;
                spec[k] *= scale;
                if k < n / 2 {
                    spec[n - k] *= scale;
                }
                touched = true;
            }
        }
        if !touched {
            break;
        }
        ifft.process(&mut spec);
        for (i, out) in ir.iter_mut().enumerate() {
            let t = i as f64 - delay_samples;
            if t <= 0.0 {
                *out = 0.0;
                continue;
            }
            let val = spec[i].re * inv_n;
            if t < onset {
                let w_on = 0.5 - 0.5 * (PI * t / onset).cos();
                let bound = w_on * peak;
                *out = val.clamp(-bound, bound);
            } else {
                *out = val;
            }
        }
    }

    // Preserve exact crossover-band (2.3-3.5 kHz) RMS energy so filling deep
    // narrowband notches never inflates the residual level relative to the
    // recursive radiation bank.
    if orig_anchor_pow > eps * eps {
        spec.fill(Complex64::new(0.0, 0.0));
        for (i, &x) in ir.iter().enumerate() {
            spec[i] = Complex64::new(x, 0.0);
        }
        fft.process(&mut spec);
        let anchor_count = (hi_anchor.saturating_sub(lo_anchor) + 1).max(1) as f64;
        let final_anchor_pow = (lo_anchor..=hi_anchor)
            .map(|k| spec[k].norm_sqr())
            .sum::<f64>()
            / anchor_count;
        if final_anchor_pow > eps * eps {
            let gain = (orig_anchor_pow / final_anchor_pow).sqrt();
            for x in ir.iter_mut() {
                *x *= gain;
            }
        }
    }
}

impl InstrumentCalibration {
    /// The response of the residual ([`Self::residual`]) to an impulse of
    /// force, left and right, sampled at the output rate of `rate` Hz: every
    /// mode at its own frequency and decay time whatever the rate, and none
    /// of the modes the rate cannot carry.
    pub fn residual_fir(&self, rate: f64) -> [Vec<f32>; 2] {
        let taps = self.tier.residual_taps_at(rate);
        let onset = (6.0 * rate / 48_000.0).round().max(4.0);
        let fade = 96 * taps / HF_FIR_TAPS;
        // Modest causal body-propagation delay (0.15-0.80 ms) for seeded
        // instruments, shifting both envelope and carrier identically.
        let delay_s = if self.instrument_seed != 0 {
            0.00015 + 0.00065 * SeedStream::new(self.instrument_seed, 8).unit()
        } else {
            0.0
        };
        let delay_samples = (delay_s * rate).min((taps / 4) as f64);

        let mut left = vec![0.0f64; taps];
        let mut right = vec![0.0f64; taps];
        let mut env = vec![0.0f64; taps];
        for m in &self.residual {
            if m.freq_hz >= 0.47 * rate {
                continue;
            }
            let tau = m.q / (PI * m.freq_hz) * rate;
            let w = TAU * m.freq_hz / rate;
            let mut env_sum = 0.0;
            for (n, slot) in env.iter_mut().enumerate() {
                let t = n as f64 - delay_samples;
                if t <= 0.0 {
                    *slot = 0.0;
                    continue;
                }
                let w_on = if t < onset {
                    0.5 - 0.5 * (PI * t / onset).cos()
                } else {
                    1.0
                };
                let from_end = taps - 1 - n;
                let w_fade = if from_end < fade {
                    0.5 - 0.5 * (PI * from_end as f64 / fade as f64).cos()
                } else {
                    1.0
                };
                let e = w_on * w_fade * (-t / tau).exp();
                *slot = e;
                env_sum += e;
            }
            if env_sum <= 1e-12 {
                continue;
            }
            // Compensate for the onset and fade windows so each mode peaks at
            // its nominal gain across all sample rates.
            let scale = 2.0 / env_sum;
            for n in 0..taps {
                let e = env[n];
                if e == 0.0 {
                    continue;
                }
                let t = n as f64 - delay_samples;
                let a = scale * e;
                left[n] += a * m.gain_l * (w * t + m.phase_l).sin();
                right[n] += a * m.gain_r * (w * t + m.phase_r).sin();
            }
        }
        if self.residual.len() > 1 {
            smooth_residual_ripple(
                self.family,
                false,
                &mut left,
                rate,
                delay_samples,
                onset,
                fade,
            );
            smooth_residual_ripple(
                self.family,
                true,
                &mut right,
                rate,
                delay_samples,
                onset,
                fade,
            );
            // Match the instrument's Bridge-Hill polarity flip so in-loop Hill
            // modes and the adjacent HF residual stay constructive inside each
            // solo body while flipping polarity together across section players.
            if self.instrument_seed != 0 && SeedStream::new(self.instrument_seed, 7).unit() < 0.5 {
                for x in &mut left {
                    *x = -*x;
                }
                for x in &mut right {
                    *x = -*x;
                }
            }
        }
        [
            left.into_iter().map(|x| x as f32).collect(),
            right.into_iter().map(|x| x as f32).collect(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_is_passive_and_counts_each_pole_once() {
        for family in StringFamily::ALL {
            for tier in QualityTier::ALL {
                for seed in [0, 1, 7, 12345] {
                    let cal = InstrumentCalibration::build(family, tier, seed, false);
                    assert_eq!(cal.in_loop.len(), tier.in_loop_modes());
                    assert_eq!(cal.radiation.len(), tier.radiation_modes());
                    assert_eq!(cal.strings.len(), 4);
                    for m in &cal.in_loop {
                        assert!(m.residue_h > 0.0 && m.residue_v > 0.0);
                        assert!(
                            m.residue_det().abs() <= 1e-9 * m.residue_total().powi(2),
                            "{m:?}"
                        );
                    }
                    assert!(cal.min_admittance_real_part(400) >= 0.0);
                    assert!(
                        cal.pole_overlap() > 1.0,
                        "{family:?} {tier:?} {seed}: {}",
                        cal.pole_overlap()
                    );
                    for m in &cal.radiation {
                        assert!(m.freq_hz < RADIATION_SPLIT_HZ && (10.0..=60.5).contains(&m.q));
                    }
                    let [fir_l, fir_r] = cal.residual_fir(48_000.0);
                    assert_eq!(
                        (fir_l.len(), fir_r.len()),
                        (tier.residual_taps(), tier.residual_taps())
                    );
                }
            }
        }
        assert_eq!(
            InstrumentCalibration::build(StringFamily::Contrabass, QualityTier::Standard, 0, true)
                .strings
                .len(),
            5
        );
    }

    #[test]
    fn seeds_make_different_instruments_of_the_same_family() {
        let a = InstrumentCalibration::build(StringFamily::Cello, QualityTier::Standard, 0, false);
        let b = InstrumentCalibration::build(StringFamily::Cello, QualityTier::Standard, 3, false);
        assert_eq!(a.body_name, "cello_standard_a");
        assert_eq!(b.body_name, "cello_standard_a_v3");
        assert_eq!(
            a,
            InstrumentCalibration::build(StringFamily::Cello, QualityTier::Standard, 0, false)
        );
        for (x, y) in a.in_loop.iter().zip(&b.in_loop) {
            let shift = (x.freq_hz / y.freq_hz - 1.0).abs();
            assert!(shift > 0.0 && shift < 0.075, "{shift}");
        }
        assert_ne!(a.residual, b.residual);
        assert_ne!(a.residual_fir(48_000.0), b.residual_fir(48_000.0));
    }

    #[test]
    fn narrowing_preserves_the_mono_waveform_including_opposed_modes() {
        for phase in [0.0, 0.3, PI / 2., PI, PI + 0.2] {
            for width in [0., 0.25, 0.5, 1.] {
                let (l, r, pl, pr) = narrow_mode(0.8, 1.1, 0., phase, width);
                for t in [0., PI / 2., PI] {
                    let (left, right) = (0.8 * t.sin(), 1.1 * (t + phase).sin());
                    let (a, b) = (l * (t + pl).sin(), r * (t + pr).sin());
                    assert!((left + right - a - b).abs() < 1e-12);
                    assert!(((left - right) * width - (a - b)).abs() < 1e-12);
                }
            }
        }
    }

    #[test]
    fn low_mid_corpus_radiation_stays_phase_coherent_for_soloists() {
        for family in StringFamily::ALL {
            let a0_hz = family_modes(family)[0].freq_hz;
            let mono_lo = 2.8 * a0_hz;
            for seed in [0, 1, 4, 7] {
                let cal = InstrumentCalibration::build(family, QualityTier::Hq, seed, false);
                for m in &cal.radiation {
                    if m.freq_hz <= mono_lo {
                        let dphi = (m.phase_l - m.phase_r).sin().abs();
                        let cos_dphi = (m.phase_l - m.phase_r).cos();
                        assert!(
                            cos_dphi > 0.95 && dphi < 0.30,
                            "{family:?} seed={seed} mode {} Hz broke low-mid phase coherence: cos={cos_dphi}",
                            m.freq_hz
                        );
                    }
                }
            }
        }
    }
}
