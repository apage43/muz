//! One string, and the decimator that follows the string loop.
//!
//! The string is a pair of travelling velocity waves per polarization on
//! integer delay lines. Nothing in the propagation interpolates. Everything
//! that touches the string (nut, finger, bow hair, plucking finger,
//! fingerboard) is a point force spread over a few cells by an interpolation
//! stencil `w`: the force reads the string through `w` and pushes it back
//! through the same `w`. With the aggregate footprint's admittance
//! `w.w / 2Z` in the contact law, the injected work is exactly
//! `T * force * midpoint_velocity`, so
//!
//! ```text
//! E = Z T sum(b^2 + n^2)  (+ springs)
//! ```
//!
//! is an exact discrete energy. A passive contact cannot increase it beyond
//! external work (including bow motion and normal-load changes). Stencil
//! positions may change at every sample.

use std::f64::consts::{PI, TAU};

use rustfft::num_complex::Complex64;

use super::Diagnostics;
use super::calibration::{QualityTier, StringSpec};
use super::friction::{ContactInput, ContactState, FrictionLawKind, FrictionParams, solve_contact};

/// Most points a stencil spreads a contact over.
pub const MAX_STENCIL: usize = 6;
/// Most first-order sections of a string's stiffness allpass.
pub const MAX_DISPERSION: usize = 8;
/// Most contact sites across the bow hair.
pub const MAX_SITES: usize = 3;

/// A contact's footprint on the string: weights over consecutive cells.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stencil {
    first: usize,
    len: usize,
    weights: [f64; MAX_STENCIL],
    /// `w.w`.
    norm: f64,
}

impl Default for Stencil {
    fn default() -> Self {
        Self::point(0)
    }
}

impl Stencil {
    /// The whole contact on one cell.
    pub fn point(cell: usize) -> Self {
        let mut weights = [0.0; MAX_STENCIL];
        weights[0] = 1.0;
        Self {
            first: cell,
            len: 1,
            weights,
            norm: 1.0,
        }
    }

    /// Two cells around `position`, weighted linearly.
    pub fn linear(position: f64) -> Self {
        // Positions are never negative: cutting the fraction off rounds down.
        let cell = position as usize;
        let t = position - cell as f64;
        let mut weights = [0.0; MAX_STENCIL];
        weights[0] = 1.0 - t;
        weights[1] = t;
        Self {
            first: cell,
            len: 2,
            weights,
            norm: (1.0 - t) * (1.0 - t) + t * t,
        }
    }

    /// Lagrange weights of `points` (4 or 6) cells for a contact `frac` of
    /// the way from `cell` to the next. `cell` needs `points / 2 - 1` cells
    /// below it.
    pub fn lagrange(cell: usize, frac: f64, points: usize) -> Self {
        let half = points / 2 - 1;
        let d = frac + half as f64;
        let mut weights = [0.0; MAX_STENCIL];
        const SCALE4: [f64; 4] = [-1.0 / 6.0, 1.0 / 2.0, -1.0 / 2.0, 1.0 / 6.0];
        const SCALE6: [f64; 6] = [
            -1.0 / 120.0,
            1.0 / 24.0,
            -1.0 / 12.0,
            1.0 / 12.0,
            -1.0 / 24.0,
            1.0 / 120.0,
        ];
        // Products of the distances to the points below and above each one.
        let mut below = [1.0; MAX_STENCIL];
        let mut above = [1.0; MAX_STENCIL];
        for k in 1..points {
            below[k] = below[k - 1] * (d - (k - 1) as f64);
            above[points - 1 - k] = above[points - k] * (d - (points - k) as f64);
        }
        let mut norm = 0.0;
        for k in 0..points {
            let scale = if points == 4 { SCALE4[k] } else { SCALE6[k] };
            let w = below[k] * above[k] * scale;
            weights[k] = w;
            norm += w * w;
        }
        Self {
            first: cell - half,
            len: points,
            weights,
            norm,
        }
    }

    pub fn norm(&self) -> f64 {
        self.norm
    }

    /// `sum w_j w_m |j - m|`: how far the contact's own reflection lags
    /// behind a point contact at the same place, in samples at low
    /// frequency.
    fn self_lag(&self) -> f64 {
        let mut lag = 0.0;
        for j in 0..self.len {
            for m in 0..self.len {
                lag += self.weights[j] * self.weights[m] * j.abs_diff(m) as f64;
            }
        }
        lag
    }

    /// Reflection of a wave coming from the bridge side off a contact with
    /// this footprint, referred to cell 0, at `theta` radians per sample.
    /// `stiffness` is how much of a rigid stop the contact is: `K Zc / (1 +
    /// K Zc)` for a contact of impedance `Zc`, one for a rigid one.
    pub fn reflection(&self, theta: f64, stiffness: Complex64) -> Complex64 {
        let mut direct = Complex64::new(0.0, 0.0);
        let mut own = Complex64::new(0.0, 0.0);
        for j in 0..self.len {
            direct +=
                self.weights[j] * Complex64::from_polar(1.0, -theta * (self.first + j) as f64);
            for m in 0..self.len {
                own += self.weights[j]
                    * self.weights[m]
                    * Complex64::from_polar(1.0, -theta * j.abs_diff(m) as f64);
            }
        }
        -stiffness * direct * direct / (stiffness * own + (1.0 - stiffness) * self.norm)
    }
}

/// Where to put a Lagrange stencil so that its low-frequency reflection comes
/// from a given place: the stencil's own lag moves the reflection back by
/// half of [`Stencil::self_lag`], which this table undoes.
#[derive(Clone, Debug, PartialEq)]
pub struct StencilMap {
    points: usize,
    /// Fraction to give the stencil, over the fraction wanted.
    inverse: Vec<f64>,
}

const MAP_STEPS: usize = 256;

impl StencilMap {
    pub fn new(points: usize) -> Self {
        let effective = |frac: f64| frac - 0.5 * Stencil::lagrange(points, frac, points).self_lag();
        let mut inverse = Vec::with_capacity(MAP_STEPS + 1);
        for i in 0..=MAP_STEPS {
            let want = i as f64 / MAP_STEPS as f64;
            let (mut low, mut high) = (0.0, 1.0);
            for _ in 0..48 {
                let mid = 0.5 * (low + high);
                if effective(mid) < want {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            inverse.push(0.5 * (low + high));
        }
        inverse[0] = 0.0;
        inverse[MAP_STEPS] = 1.0;
        Self { points, inverse }
    }

    /// The stencil whose reflection comes from `position` cells.
    pub fn stencil(&self, position: f64) -> Stencil {
        let cell = position as usize;
        let at = (position - cell as f64) * MAP_STEPS as f64;
        let i = (at as usize).min(MAP_STEPS - 1);
        let t = at - i as f64;
        let frac = self.inverse[i] + t * (self.inverse[i + 1] - self.inverse[i]);
        Stencil::lagrange(cell, frac, self.points)
    }
}

/// A stencil that is only rebuilt when its contact has moved.
#[derive(Clone, Copy, Debug, Default)]
struct Placed {
    position: f64,
    stencil: Stencil,
}

impl Placed {
    #[inline]
    fn lagrange(&mut self, position: f64, map: &StencilMap) -> &Stencil {
        if position != self.position {
            self.position = position;
            self.stencil = map.stencil(position);
        }
        &self.stencil
    }
}

/// The footprint of a contact that lies between two cells and is shared
/// between them in proportion: [`Stencil::linear`], without room for more.
#[derive(Clone, Copy, Debug)]
struct Pair {
    first: usize,
    weights: [f64; 2],
    /// `w.w`.
    norm: f64,
}

/// Squared norm of the aggregate ribbon footprint. Sites are ordered along
/// the string; disjoint pairs need only an index comparison, and a single
/// site retains its diagonal-only path.
#[inline]
fn ribbon_norm(places: &[Pair], shares: &[f64]) -> f64 {
    let mut norm = 0.0;
    for (site, pair) in places.iter().enumerate() {
        norm += shares[site] * shares[site] * pair.norm;
        for previous in (0..site).rev() {
            let other = &places[previous];
            if pair.first >= other.first + 2 {
                break;
            }
            let overlap = if pair.first == other.first {
                pair.weights[0] * other.weights[0] + pair.weights[1] * other.weights[1]
            } else {
                pair.weights[0] * other.weights[1]
            };
            norm += 2.0 * shares[site] * shares[previous] * overlap;
        }
    }
    norm
}

/// A [`Pair`] that is only rebuilt when its contact has moved.
#[derive(Clone, Copy, Debug)]
struct PlacedPair {
    position: f64,
    pair: Pair,
}

impl Default for PlacedPair {
    fn default() -> Self {
        Self {
            position: 0.0,
            pair: Pair {
                first: 0,
                weights: [1.0, 0.0],
                norm: 1.0,
            },
        }
    }
}

impl PlacedPair {
    #[inline(always)]
    fn linear(&mut self, position: f64) -> Pair {
        if position != self.position {
            // Positions are never negative: cutting the fraction off rounds
            // down.
            let cell = position as usize;
            let t = position - cell as f64;
            self.position = position;
            self.pair = Pair {
                first: cell,
                weights: [1.0 - t, t],
                norm: (1.0 - t) * (1.0 - t) + t * t,
            };
        }
        self.pair
    }
}

/// The two travelling waves of one polarization. Cell 0 is at the bridge.
#[derive(Clone, Debug)]
pub struct WaveLine {
    toward_bridge: Vec<f64>,
    toward_nut: Vec<f64>,
    head: usize,
    mask: usize,
    cells: usize,
}

impl WaveLine {
    pub fn new(cells: usize) -> Self {
        let size = (cells + 2).next_power_of_two();
        Self {
            toward_bridge: vec![0.0; size],
            toward_nut: vec![0.0; size],
            head: 0,
            mask: size - 1,
            cells,
        }
    }

    pub fn cells(&self) -> usize {
        self.cells
    }

    pub fn clear(&mut self) {
        self.toward_bridge.fill(0.0);
        self.toward_nut.fill(0.0);
        self.head = 0;
    }

    /// Velocity of the string under the stencil.
    #[inline(always)]
    pub fn read(&self, stencil: &Stencil) -> f64 {
        match stencil.len {
            2 => self.read_taps::<2>(stencil),
            4 => self.read_taps::<4>(stencil),
            6 => self.read_taps::<6>(stencil),
            _ => self.read_taps::<1>(stencil),
        }
    }

    #[inline(always)]
    fn read_taps<const N: usize>(&self, stencil: &Stencil) -> f64 {
        let (bridge, nut) = (&self.toward_bridge[..], &self.toward_nut[..]);
        let (mb, mn) = (bridge.len() - 1, nut.len() - 1);
        let (up, down) = (
            self.head + stencil.first,
            self.head.wrapping_sub(stencil.first),
        );
        let mut v = 0.0;
        for k in 0..N {
            v += stencil.weights[k] * (bridge[(up + k) & mb] + nut[down.wrapping_sub(k) & mn]);
        }
        v
    }

    /// Adds `amount` of velocity wave under the stencil, both ways.
    #[inline(always)]
    pub fn inject(&mut self, stencil: &Stencil, amount: f64) {
        match stencil.len {
            2 => self.inject_taps::<2>(stencil, amount),
            4 => self.inject_taps::<4>(stencil, amount),
            6 => self.inject_taps::<6>(stencil, amount),
            _ => self.inject_taps::<1>(stencil, amount),
        }
    }

    #[inline(always)]
    fn inject_taps<const N: usize>(&mut self, stencil: &Stencil, amount: f64) {
        let (up, down) = (
            self.head + stencil.first,
            self.head.wrapping_sub(stencil.first),
        );
        let (bridge, nut) = (&mut self.toward_bridge[..], &mut self.toward_nut[..]);
        let (mb, mn) = (bridge.len() - 1, nut.len() - 1);
        for k in 0..N {
            let push = amount * stencil.weights[k];
            bridge[(up + k) & mb] += push;
            nut[down.wrapping_sub(k) & mn] += push;
        }
    }

    /// [`Self::read`] under a pair of cells.
    #[inline(always)]
    fn read_pair(&self, pair: &Pair) -> f64 {
        let (bridge, nut) = (&self.toward_bridge[..], &self.toward_nut[..]);
        let (mb, mn) = (bridge.len() - 1, nut.len() - 1);
        let (up, down) = (self.head + pair.first, self.head.wrapping_sub(pair.first));
        pair.weights[0] * (bridge[up & mb] + nut[down & mn])
            + pair.weights[1] * (bridge[(up + 1) & mb] + nut[down.wrapping_sub(1) & mn])
    }

    /// [`Self::inject`] under a pair of cells.
    #[inline(always)]
    fn inject_pair(&mut self, pair: &Pair, amount: f64) {
        let (up, down) = (self.head + pair.first, self.head.wrapping_sub(pair.first));
        let (bridge, nut) = (&mut self.toward_bridge[..], &mut self.toward_nut[..]);
        let (mb, mn) = (bridge.len() - 1, nut.len() - 1);
        let (near, far) = (amount * pair.weights[0], amount * pair.weights[1]);
        bridge[up & mb] += near;
        nut[down & mn] += near;
        bridge[(up + 1) & mb] += far;
        nut[down.wrapping_sub(1) & mn] += far;
    }

    /// Takes the wave on its way to the nut out of `cell`.
    #[inline(always)]
    fn take_toward_nut(&mut self, cell: usize) -> f64 {
        let at = self.head.wrapping_sub(cell) & self.mask;
        std::mem::take(&mut self.toward_nut[at])
    }

    /// Adds to the wave on its way to the bridge at `cell`.
    #[inline(always)]
    fn add_toward_bridge(&mut self, cell: usize, amount: f64) {
        let at = (self.head + cell) & self.mask;
        self.toward_bridge[at] += amount;
    }

    /// The wave arriving at the bridge.
    #[inline]
    pub fn arriving(&self) -> f64 {
        self.toward_bridge[self.head & self.mask]
    }

    /// Moves both waves one cell. `leaving` is what the bridge sends back;
    /// what reaches the far end is absorbed there.
    #[inline]
    pub fn advance(&mut self, leaving: f64) {
        self.head = self.head.wrapping_add(1);
        self.toward_bridge[(self.head + self.cells - 1) & self.mask] = 0.0;
        self.toward_nut[self.head & self.mask] = leaving;
    }

    /// `sum(b^2 + n^2)` over the cells.
    pub fn square_sum(&self) -> f64 {
        (0..self.cells)
            .map(|j| {
                let b = self.toward_bridge[(self.head + j) & self.mask];
                let n = self.toward_nut[self.head.wrapping_sub(j) & self.mask];
                b * b + n * n
            })
            .sum()
    }

    fn any_non_finite(&self) -> bool {
        (0..self.cells).any(|j| {
            !(self.toward_bridge[(self.head + j) & self.mask]
                + self.toward_nut[self.head.wrapping_sub(j) & self.mask])
                .is_finite()
        })
    }
}

impl crate::state::State for WaveLine {
    const SIZE: usize = 0;
    fn bytes(&self) -> usize {
        16 * self.cells
    }
    fn encode(&self, w: &mut muz_rt::SnapshotWriter<'_>) -> Result<(), muz_rt::SnapshotError> {
        // In string order, so that a snapshot does not depend on where the
        // ring buffer happens to stand.
        for j in 0..self.cells {
            w.write_f64(self.toward_bridge[(self.head + j) & self.mask])?;
            w.write_f64(self.toward_nut[self.head.wrapping_sub(j) & self.mask])?;
        }
        Ok(())
    }
    fn decode(&mut self, r: &mut muz_rt::SnapshotReader<'_>) -> Result<(), muz_rt::SnapshotError> {
        self.clear();
        for j in 0..self.cells {
            self.toward_bridge[j & self.mask] = r.read_f64()?;
            self.toward_nut[0usize.wrapping_sub(j) & self.mask] = r.read_f64()?;
        }
        Ok(())
    }
}

/// What the player and the bow do to one string during one sample of the
/// string loop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StringDrive {
    /// Cells from the bridge to the stopping finger.
    pub stop_cells: f64,
    /// 0 lifts the finger, 1 stops the string firmly.
    pub finger_pressure: f64,
    /// Cells from the bridge to a finger that only touches; 0 for none.
    pub touch_cells: f64,
    /// Coefficient of the stiffness allpass for the sounding length.
    pub dispersion: f64,
    /// Cells from the bridge to the middle of the bow hair.
    pub bow_cells: f64,
    pub bow_velocity: f64,
    /// Normal force on each contact site of the hair, N.
    pub site_force: [f64; MAX_SITES],
    /// Cells from the bridge to the plucking finger.
    pub pluck_cells: f64,
    /// Force of the plucking finger along and across the bowing plane, N.
    pub pluck_force: [f64; 2],
    /// Resistance of the plucking finger while it holds the string, kg/s.
    pub pluck_damping: f64,
    /// Clearance to the fingerboard under the plucking finger, m; 0 keeps
    /// the fingerboard out of reach.
    pub fingerboard_gap_m: f64,
}

impl StringDrive {
    /// `self + step * rate`, field by field, for the fields that glide.
    #[inline]
    pub(crate) fn glide(&mut self, rate: &StringDrive) {
        self.stop_cells += rate.stop_cells;
        self.touch_cells += rate.touch_cells;
        self.dispersion += rate.dispersion;
        self.finger_pressure += rate.finger_pressure;
        self.bow_cells += rate.bow_cells;
        self.bow_velocity += rate.bow_velocity;
        for k in 0..MAX_SITES {
            self.site_force[k] += rate.site_force[k];
        }
        self.pluck_force[0] += rate.pluck_force[0];
        self.pluck_force[1] += rate.pluck_force[1];
    }

    /// Whether no finger, bow or fingerboard is at the string.
    pub(crate) fn touches_nothing(&self) -> bool {
        self.finger_pressure == 0.0
            && self.touch_cells == 0.0
            && self.site_force == [0.0; MAX_SITES]
            && self.pluck_force == [0.0; 2]
            && self.pluck_damping == 0.0
            && self.fingerboard_gap_m == 0.0
    }
}

state! {
    pub(crate) struct StringState {
        dispersion: [[f64; MAX_DISPERSION]; 2],
        energy: f64,
        collide_x: f64,
        collide_psi: f64,
        bowed: u32,
        sliding: u32,
        rel_velocity: f64,
        bristle: f64,
        heat: [f64; 2],
        slide_m: f64,
        slip_samples: u64,
        bow_samples: u64,
        // How much the string's own motion has shortened its round trip,
        // and the nut of a coarse string, which follows it.
        shorten: f64,
        nut_a: f64,
        nut_c: f64,
        nut_allpass: [f64; 2],
        // Samples the torsional waves are still worth running for.
        torsion_live: u32,
    }
}

opaque_debug!(StringState);

/// One string between nut and bridge: both transverse polarizations and
/// torsion, the stopping and the touching finger, the bow hair, the plucking
/// finger and the fingerboard.
#[derive(Clone, Debug)]
pub struct PhysicalString {
    spec: StringSpec,
    dt: f64,
    z: f64,
    z_torsion: f64,
    sections: usize,
    sites: usize,
    site_spacing: f64,
    /// Cells from bridge to nut at rest.
    nut_cells: f64,
    torsion_ratio: f64,
    torsion_reflect: f64,
    finger_resistance: f64,
    /// Cells from a stopping finger to where the hand damps the string
    /// behind it.
    behind_cells: f64,
    energy_rate: f64,
    /// Nearest a Lagrange stencil may come to the bridge.
    floor: f64,
    /// The nut is one cell that reflects through an allpass for the
    /// fraction, and the tension follows the string's motion only as often
    /// as [`Self::retension`] is called.
    coarse: bool,
    nut_cell: usize,
    /// Samples after the bow has gone for which the torsional waves run on.
    torsion_hold: u32,
    /// `sqrt(1 - a^2)` of the stiffness allpass, for the `a` last seen.
    dispersion_seen: f64,
    dispersion_cos: f64,
    map: StencilMap,
    dispersion_table: Vec<f64>,
    roughness_seed: u64,
    transverse: [WaveLine; 2],
    torsion: WaveLine,
    state: StringState,
    // Stencils, rebuilt whenever their contact moves; never state.
    nut: Placed,
    finger: Placed,
    behind: PlacedPair,
    touch: Placed,
    torsion_stop: PlacedPair,
    bow: [PlacedPair; MAX_SITES],
    bow_torsion: PlacedPair,
    bow_cross: PlacedPair,
    pluck: PlacedPair,
}

const DISPERSION_STEPS: usize = 64;
const DISPERSION_FLOOR: f64 = 0.08;
/// Resistance of a finger that only touches the string, over the string's
/// wave impedance.
const TOUCH_RESISTANCE: f64 = 3.0;
/// Share of a torsional wave's power absorbed per reflection by a firm
/// stopping finger pad.
const TORSION_FLESH_LOSS: f64 = 0.36;
/// Resistance of the bow hair across the bowing plane, over the string's.
const HAIR_CROSS_RESISTANCE: f64 = 0.4;
/// How far behind a stopping finger the hand rests on the string, m, and
/// its resistance there over the string's wave impedance.
const BEHIND_M: f64 = 0.015;
const BEHIND_RESISTANCE: f64 = 2.0;
const FINGERBOARD_STIFFNESS: f64 = 4.0e5;
const FINGERBOARD_RESISTANCE: f64 = 2.0;
/// Least distance from a coarse string's nut cell to its nut, cells: the
/// allpass that stands for it is best between a quarter of a sample and a
/// few.
const COARSE_NUT_LEAD: f64 = 0.25;
/// Round trips of the torsional waves after the bow has left before they
/// are let go.
const TORSION_RING_TRIPS: f64 = 224.0;

/// Phase lag of `sections` allpass sections of coefficient `a` at `theta`.
pub fn dispersion_lag(a: f64, sections: usize, theta: f64) -> f64 {
    sections as f64 * (theta - 2.0 * (a * theta.sin()).atan2(1.0 + a * theta.cos()))
}

/// Coefficient of a first-order allpass whose phase lag bends by `cubic`
/// radians per (radian per sample) cubed: negative, so that high partials
/// travel faster.
fn dispersion_coefficient(cubic: f64) -> f64 {
    let bend = |a: f64| -a * (1.0 - a) / (3.0 * (1.0 + a).powi(3));
    let (mut low, mut high) = (-0.999_999, 0.0);
    for _ in 0..80 {
        let mid = 0.5 * (low + high);
        if bend(mid) > cubic {
            low = mid;
        } else {
            high = mid;
        }
    }
    0.5 * (low + high)
}

impl PhysicalString {
    /// A string of `spec` in a loop running at `rate` Hz, its nut where an
    /// ideal string would have it until [`Self::set_nut_cells`] tunes it.
    /// `hair_width_m` is the width of the bow that will play it.
    pub fn new(
        spec: &StringSpec,
        tier: QualityTier,
        rate: f64,
        hair_width_m: f64,
        roughness_seed: u64,
    ) -> Self {
        let points = tier.stencil_points();
        let sections = tier.dispersion_sections();
        let sites = tier.bow_sites();
        let nut_cells = 0.5 * rate / spec.f0_hz;
        let cells = (1.03 * nut_cells).ceil() as usize + points + 4;
        let torsion_cells = (1.03 * nut_cells / spec.torsion_speed_ratio).ceil() as usize + 4;
        let cell_m = spec.length_m / nut_cells;
        // Normally disjoint; clipping against a stop or bridge can merge sites.
        let site_spacing = if sites > 1 {
            (hair_width_m / cell_m / sites as f64).round().max(2.0)
        } else {
            0.0
        };
        // Bend of the open string's round trip, shared among the sections.
        let period = rate / spec.f0_hz;
        let cubic = spec.stiffness_b0 * period.powi(3) / (8.0 * PI * PI);
        let dispersion_table = (0..=DISPERSION_STEPS)
            .map(|i| {
                let alpha = DISPERSION_FLOOR
                    + (1.0 - DISPERSION_FLOOR) * i as f64 / DISPERSION_STEPS as f64;
                dispersion_coefficient(cubic * alpha / sections as f64)
            })
            .collect();
        let z = spec.z0;
        let finger_resistance = 4.0 * z / spec.flesh_loss;
        Self {
            spec: *spec,
            dt: 1.0 / rate,
            z,
            z_torsion: z * spec.torsion_z_ratio,
            sections,
            sites,
            site_spacing,
            nut_cells,
            torsion_ratio: spec.torsion_speed_ratio,
            torsion_reflect: (-PI / spec.torsion_q).exp(),
            finger_resistance,
            behind_cells: (BEHIND_M / cell_m).round().max(6.0),
            energy_rate: 1.0 / (0.02 * rate),
            floor: (points / 2 + 1) as f64,
            coarse: tier.coarse_nut(),
            nut_cell: 0,
            // A thousandth of a thousandth is left of them by then.
            torsion_hold: (TORSION_RING_TRIPS * 2.0 * nut_cells / spec.torsion_speed_ratio) as u32,
            dispersion_seen: f64::NAN,
            dispersion_cos: 0.0,
            map: StencilMap::new(points),
            dispersion_table,
            roughness_seed,
            transverse: [WaveLine::new(cells), WaveLine::new(cells)],
            torsion: WaveLine::new(torsion_cells),
            state: StringState::default(),
            nut: Placed::default(),
            finger: Placed::default(),
            behind: PlacedPair::default(),
            touch: Placed::default(),
            torsion_stop: PlacedPair::default(),
            bow: [PlacedPair::default(); MAX_SITES],
            bow_torsion: PlacedPair::default(),
            bow_cross: PlacedPair::default(),
            pluck: PlacedPair::default(),
        }
        .settled()
    }

    fn settled(mut self) -> Self {
        self.settle();
        self
    }

    /// The tension of the string at rest.
    fn settle(&mut self) {
        self.nut_cell = (self.nut_cells - COARSE_NUT_LEAD).floor() as usize;
        self.state.shorten = 1.0;
        self.place_nut();
    }

    /// Delay of the allpass that stands for the fraction of a cell between
    /// a coarse string's nut cell and a nut at `cells`, and its coefficient.
    fn coarse_nut(cells: f64, nut_cell: usize) -> f64 {
        let delay = (2.0 * (cells - nut_cell as f64)).clamp(0.25, 3.5);
        (1.0 - delay) / (1.0 + delay)
    }

    fn place_nut(&mut self) {
        let a = Self::coarse_nut(self.nut_cells * self.state.shorten, self.nut_cell);
        self.state.nut_a = a;
        self.state.nut_c = (1.0 - a * a).sqrt();
    }

    /// Lets the tension follow the string's motion (Kirchhoff-Carrier): the
    /// string's own swing stretches it, and the tension it gains shortens
    /// every round trip. Called once per output sample, or less often for a
    /// coarse string.
    #[inline]
    pub(crate) fn retension(&mut self, drive: &StringDrive) {
        let sounding = if drive.finger_pressure > 0.0 {
            drive.stop_cells / self.nut_cells
        } else {
            1.0
        };
        let rise = self.spec.axial_stiffness_n * self.state.energy
            / (2.0 * sounding * self.spec.length_m * self.spec.tension_n * self.spec.tension_n);
        self.state.shorten = 1.0 / (1.0 + rise).sqrt();
        if self.coarse {
            self.place_nut();
        }
    }

    pub fn spec(&self) -> &StringSpec {
        &self.spec
    }

    pub fn nut_cells(&self) -> f64 {
        self.nut_cells
    }

    /// Moves the nut: tunes the open string. Kept inside the string's
    /// buffers.
    pub fn set_nut_cells(&mut self, cells: f64) {
        let most = (self.transverse[0].cells() - self.map.points - 2) as f64;
        self.nut_cells = cells.clamp(self.floor + 4.0, most);
        self.settle();
    }

    /// Wave impedance of the string, kg/s.
    pub fn impedance(&self) -> f64 {
        self.z
    }

    pub fn clear(&mut self) {
        for line in &mut self.transverse {
            line.clear();
        }
        self.torsion.clear();
        // The hair's roughness goes on from where it was: no two strokes
        // pass over the same rosin.
        let slide_m = self.state.slide_m;
        self.state = StringState {
            slide_m,
            ..StringState::default()
        };
        self.settle();
    }

    pub(crate) fn reset(&mut self) {
        self.clear();
        self.state = StringState::default();
        self.settle();
    }

    /// Coefficient of the stiffness allpass when the string sounds over
    /// `alpha` of its length.
    pub fn dispersion_for(&self, alpha: f64) -> f64 {
        let at = ((alpha - DISPERSION_FLOOR) / (1.0 - DISPERSION_FLOOR)).clamp(0.0, 1.0)
            * DISPERSION_STEPS as f64;
        let i = (at as usize).min(DISPERSION_STEPS - 1);
        let t = at - i as f64;
        self.dispersion_table[i] + t * (self.dispersion_table[i + 1] - self.dispersion_table[i])
    }

    /// Smallest and largest place a finger or the nut may be, cells.
    pub fn stop_range(&self) -> (f64, f64) {
        (self.floor + 2.0, self.nut_cells)
    }

    /// Effective stopping-finger resistance at `stop_cells`: in high positions
    /// (`alpha < 0.5`) the fingertip spans a larger share of the sounding
    /// length, raising effective flesh loss.
    #[inline]
    fn finger_resistance_at(&self, stop_cells: f64) -> f64 {
        let alpha = (stop_cells / self.nut_cells).clamp(0.0, 1.0);
        let scale = 1.0 + 0.55 * (1.0 - (alpha / 0.5).clamp(0.0, 1.0));
        self.finger_resistance / scale
    }

    /// Round-trip gain of the string stopped (`pressure > 0`) or ended
    /// (`pressure == 0`, the nut) at `cells`, at `theta` radians per sample,
    /// given the bridge's reflection there: one where a partial stands.
    pub fn loop_gain(
        &self,
        cells: f64,
        pressure: f64,
        theta: f64,
        bridge_reflection: Complex64,
    ) -> Complex64 {
        let alpha = (cells / self.nut_cells).min(1.0);
        let lag = dispersion_lag(self.dispersion_for(alpha), self.sections, theta);
        let far_end = if pressure > 0.0 {
            let stencil = self.map.stencil(cells);
            let k = stencil.norm / (2.0 * self.z);
            let pad = pressure * self.finger_resistance_at(cells);
            stencil.reflection(theta, Complex64::new(k * pad / (1.0 + k * pad), 0.0))
        } else if self.coarse {
            let nut_cell = (cells - COARSE_NUT_LEAD).floor() as usize;
            let a = Self::coarse_nut(cells, nut_cell);
            let z = Complex64::from_polar(1.0, -theta);
            -Complex64::from_polar(1.0, -2.0 * theta * nut_cell as f64) * (a + z) / (1.0 + a * z)
        } else {
            self.map
                .stencil(cells)
                .reflection(theta, Complex64::new(1.0, 0.0))
        };
        far_end * bridge_reflection * Complex64::from_polar(1.0, -lag - theta)
    }

    /// Node nearest `node_share * cells` of a partial at `theta`. The
    /// bridge reflection and the stiffness allpass are lumped at cell zero,
    /// so geometric fractions of the delay line are not standing-wave nodes.
    /// The caller first solves the untapped partial's round-trip phase.
    pub(crate) fn touch_node(
        &self,
        cells: f64,
        theta: f64,
        bridge_reflection: Complex64,
        node_share: f64,
    ) -> f64 {
        let alpha = (cells / self.nut_cells).min(1.0);
        let lag = dispersion_lag(self.dispersion_for(alpha), self.sections, theta);
        let left = bridge_reflection * Complex64::from_polar(1.0, -lag - theta);
        let step = Complex64::from_polar(1.0, theta);
        let mut position = (node_share * cells).clamp(self.floor, cells);
        // At the sampled footprint W, minimum standing-wave velocity has
        // -R_left conj(W)/W real and positive. Use the actual touch stencil,
        // not its rigid-stop reflection phase or just its geometric centre.
        for _ in 0..4 {
            let stencil = self.map.stencil(position);
            let mut wave = Complex64::from_polar(1.0, theta * stencil.first as f64);
            let mut sample = Complex64::new(0.0, 0.0);
            for weight in &stencil.weights[..stencil.len] {
                sample += *weight * wave;
                wave *= step;
            }
            let error = (-left * sample.conj() / sample).arg();
            position = (position + error / (2.0 * theta)).clamp(self.floor, cells);
        }
        position
    }

    /// Runs every contact on the string for one sample and returns the
    /// waves arriving at the bridge, along and across the bowing plane.
    #[inline]
    pub fn excite(
        &mut self,
        drive: &StringDrive,
        law: FrictionLawKind,
        friction: &FrictionParams,
        diagnostics: &mut Diagnostics,
    ) -> [f64; 2] {
        let (dt, z) = (self.dt, self.z);
        let stopped = drive.finger_pressure > 0.0;
        let shorten = self.state.shorten;
        let normal = drive.site_force[0] + drive.site_force[1] + drive.site_force[2];
        let plucking = drive.pluck_force != [0.0; 2] || drive.pluck_damping > 0.0;
        let snapping = drive.fingerboard_gap_m > 0.0;
        // A string nothing touches only meets its nut.
        let idle = !(stopped || plucking || snapping)
            && drive.touch_cells == 0.0
            && normal <= 0.0
            && self.state.bowed == 0
            && self.state.torsion_live == 0
            && self.state.collide_x == 0.0
            && self.state.collide_psi == 0.0;

        let floor = self.floor;
        // Behind a firm finger the hand lies on the string: nothing comes
        // back from there.
        self.meet_nut(!(stopped && drive.finger_pressure >= 0.5));
        if idle {
            return self.arrive(drive.dispersion);
        }
        if stopped {
            // A stopping finger holds the string almost still and its pad
            // takes a share of every reflection; the rest of the hand lies
            // on the string behind it.
            let st = *self
                .finger
                .lagrange((drive.stop_cells * shorten).max(floor), &self.map);
            let c = drive.finger_pressure * self.finger_resistance_at(drive.stop_cells);
            let kk = st.norm / (2.0 * z);
            let take = -c / (2.0 * z * (1.0 + kk * c));
            for line in &mut self.transverse {
                let v = line.read(&st);
                line.inject(&st, take * v);
            }
            if !self.coarse || drive.finger_pressure < 0.5 {
                let behind = self
                    .behind
                    .linear((drive.stop_cells + self.behind_cells).min(self.nut_cells - 2.0));
                let r = drive.finger_pressure * BEHIND_RESISTANCE * z;
                let kb = behind.norm / (2.0 * z);
                let take = -r / (2.0 * z * (1.0 + kb * r));
                for line in &mut self.transverse {
                    let v = line.read_pair(&behind);
                    line.inject_pair(&behind, take * v);
                }
            }
        }
        if drive.touch_cells > 0.0 {
            let st = *self
                .touch
                .lagrange((drive.touch_cells * shorten).max(floor), &self.map);
            let r = TOUCH_RESISTANCE * z;
            let kk = st.norm / (2.0 * z);
            let take = -r / (2.0 * z * (1.0 + kk * r));
            for line in &mut self.transverse {
                let v = line.read(&st);
                line.inject(&st, take * v);
            }
        }
        if normal > 0.0 && !self.coarse {
            self.state.torsion_live = self.torsion_hold;
        }
        if self.state.torsion_live > 0 {
            let finger_stopped = stopped && drive.finger_pressure >= 0.5;
            let end = if finger_stopped {
                drive.stop_cells
            } else {
                self.nut_cells
            };
            let st = self
                .torsion_stop
                .linear((end / self.torsion_ratio).max(1.0));
            let v = self.torsion.read_pair(&st);
            if finger_stopped {
                // Passive resistive termination at the stopping finger pad.
                let r_finger = drive.finger_pressure * (4.0 * self.z_torsion / TORSION_FLESH_LOSS);
                let kk = st.norm / (2.0 * self.z_torsion);
                let take = -r_finger / (2.0 * self.z_torsion * (1.0 + kk * r_finger));
                self.torsion.inject_pair(&st, take * v);
            } else {
                self.torsion.inject_pair(&st, -v / st.norm);
            }
        }

        if normal > 0.0 {
            // The ribbon of hair is one contact: its sites are the places it
            // presses, each with its share of the force, and they stick and
            // slide together.
            let centre = 0.5 * (self.sites - 1) as f64;
            let reach = if stopped {
                drive.stop_cells
            } else {
                self.nut_cells
            } - 2.0;
            let middle = drive.bow_cells.min(reach).max(1.0);
            let mut places = [PlacedPair::default().pair; MAX_SITES];
            let mut shares = [0.0; MAX_SITES];
            let mut v_free = 0.0;
            for site in 0..self.sites {
                let at = (drive.bow_cells + (site as f64 - centre) * self.site_spacing)
                    .min(reach)
                    .max(1.0);
                places[site] = self.bow[site].linear(at);
                shares[site] = drive.site_force[site] / normal;
                v_free += shares[site] * self.transverse[0].read_pair(&places[site]);
            }
            let spread = ribbon_norm(&places[..self.sites], &shares[..self.sites]);
            // A coarse string does not twist under the hair.
            let twist = self.bow_torsion.linear(middle / self.torsion_ratio);
            let (give, turning) = if self.coarse {
                (0.0, 0.0)
            } else {
                (twist.norm, self.torsion.read_pair(&twist))
            };
            let admittance = spread / (2.0 * z) + give / (2.0 * self.z_torsion);
            let mut contact = ContactState {
                sliding: self.state.sliding,
                rel_velocity: self.state.rel_velocity,
                bristle: self.state.bristle,
                heat: self.state.heat,
                slide_m: self.state.slide_m,
            };
            let input = ContactInput {
                v_free: v_free + turning,
                admittance,
                v_bow: drive.bow_velocity,
                normal_force: normal,
                dt,
                roughness_seed: self.roughness_seed,
            };
            let force = solve_contact(law, friction, &mut contact, &input, diagnostics);
            for site in 0..self.sites {
                self.transverse[0].inject_pair(&places[site], shares[site] * force / (2.0 * z));
            }
            if !self.coarse {
                self.torsion
                    .inject_pair(&twist, force / (2.0 * self.z_torsion));
            }
            self.state.sliding = contact.sliding;
            self.state.rel_velocity = contact.rel_velocity;
            self.state.bristle = contact.bristle;
            self.state.heat = contact.heat;
            self.state.slide_m = contact.slide_m;
            // The hair also rests on the string across the bowing plane.
            let st = self.bow_cross.linear(middle);
            let r = HAIR_CROSS_RESISTANCE * z;
            let kk = st.norm / (2.0 * z);
            let v = self.transverse[1].read_pair(&st) / (1.0 + kk * r);
            self.transverse[1].inject_pair(&st, -r * v / (2.0 * z));
            self.state.bow_samples += 1;
            // Sliding, as the player feels it: the string under the hair
            // going back against the bow. (A sticking contact also creeps,
            // but with the bow.)
            let string_velocity = contact.rel_velocity + drive.bow_velocity;
            self.state.slip_samples += u64::from(
                string_velocity * drive.bow_velocity < 0.0 && contact.rel_velocity.abs() > 1e-4,
            );
            self.state.bowed = 1;
        } else if self.state.bowed == 1 {
            self.state.bowed = 0;
            self.state.sliding = 0;
            self.state.rel_velocity = 0.0;
            self.state.bristle = 0.0;
            self.state.heat = [0.0; 2];
        }

        if plucking || snapping {
            let st = self
                .pluck
                .linear(drive.pluck_cells.min(self.nut_cells).max(1.0));
            let kk = st.norm / (2.0 * z);
            if plucking {
                for (line, pull) in self.transverse.iter_mut().zip(drive.pluck_force) {
                    let v = (line.read_pair(&st) + kk * pull) / (1.0 + kk * drive.pluck_damping);
                    line.inject_pair(&st, (pull - drive.pluck_damping * v) / (2.0 * z));
                }
            }
            if snapping {
                // A one-sided spring and dashpot, the spring kept as the
                // square root of its energy so that the step is passive.
                let line = &mut self.transverse[1];
                let free = line.read_pair(&st);
                let touching = self.state.collide_x < -drive.fingerboard_gap_m;
                let v = if touching {
                    let g = -FINGERBOARD_STIFFNESS.sqrt();
                    let r = FINGERBOARD_RESISTANCE * z;
                    let v = (free - kk * g * self.state.collide_psi)
                        / (1.0 + kk * (0.5 * g * g * dt + r));
                    let force = -g * (self.state.collide_psi + 0.5 * dt * g * v) - r * v;
                    self.state.collide_psi = (self.state.collide_psi + dt * g * v).max(0.0);
                    line.inject_pair(&st, force / (2.0 * z));
                    v
                } else {
                    self.state.collide_psi = 0.0;
                    free
                };
                self.state.collide_x += dt * v;
            }
        }
        if !snapping {
            self.state.collide_x = 0.0;
            self.state.collide_psi = 0.0;
        }

        self.arrive(drive.dispersion)
    }

    /// The far end of the string. A coarse nut gives nothing back unless
    /// `open`.
    #[inline(always)]
    fn meet_nut(&mut self, open: bool) {
        if self.coarse {
            let open = if open { 1.0 } else { 0.0 };
            let (at, a, c) = (self.nut_cell, self.state.nut_a, self.state.nut_c);
            for (line, s) in self.transverse.iter_mut().zip(&mut self.state.nut_allpass) {
                let x = open * line.take_toward_nut(at);
                let y = a * x + c * *s;
                *s = c * x - a * *s;
                line.add_toward_bridge(at, -y);
            }
        } else {
            let at = (self.nut_cells * self.state.shorten).max(self.floor);
            let nut = *self.nut.lagrange(at, &self.map);
            let scale = -1.0 / nut.norm;
            for line in &mut self.transverse {
                let v = line.read(&nut);
                line.inject(&nut, scale * v);
            }
        }
    }

    /// Whether the string keeps nothing of a bow or a fingerboard: with a
    /// drive that touches nothing, [`Self::ring`] then does all that
    /// [`Self::excite`] would.
    #[inline(always)]
    pub(crate) fn is_free(&self) -> bool {
        self.state.bowed == 0
            && self.state.torsion_live == 0
            && self.state.collide_x == 0.0
            && self.state.collide_psi == 0.0
    }

    /// One sample of a string that only meets its nut. Returns the waves
    /// arriving at the bridge.
    #[inline(always)]
    pub(crate) fn ring(&mut self, dispersion: f64) -> [f64; 2] {
        self.meet_nut(true);
        self.arrive(dispersion)
    }

    /// The waves arriving at the bridge, through the stiffness allpass of
    /// coefficient `a`.
    #[inline(always)]
    fn arrive(&mut self, a: f64) -> [f64; 2] {
        if a != self.dispersion_seen {
            self.dispersion_seen = a;
            self.dispersion_cos = (1.0 - a * a).sqrt();
        }
        let c = self.dispersion_cos;
        let mut arriving = [0.0; 2];
        for ((out, line), states) in arriving
            .iter_mut()
            .zip(&self.transverse)
            .zip(&mut self.state.dispersion)
        {
            let mut x = line.arriving();
            for s in &mut states[..self.sections] {
                let y = a * x + c * *s;
                *s = c * x - a * *s;
                x = y;
            }
            *out = x;
        }
        arriving
    }

    /// Ends the sample: `leaving` comes back from the bridge.
    #[inline]
    pub fn advance(&mut self, leaving: [f64; 2]) {
        self.transverse[0].advance(leaving[0]);
        self.transverse[1].advance(leaving[1]);
        if self.state.torsion_live > 0 {
            let twist = self.torsion.arriving();
            self.torsion.advance(-self.torsion_reflect * twist);
            if self.state.bowed == 0 {
                self.state.torsion_live -= 1;
                if self.state.torsion_live == 0 {
                    self.torsion.clear();
                }
            }
        }
    }

    /// Takes what passed the bridge in one sample, `arriving` and `leaving`,
    /// into the running estimate of the energy on the `sounding_cells`: the
    /// string's swing, as the tension feels it. `samples` is how many
    /// samples this one stands for.
    #[inline]
    pub fn weigh(
        &mut self,
        arriving: [f64; 2],
        leaving: [f64; 2],
        sounding_cells: f64,
        samples: f64,
    ) {
        let passing = arriving[0] * arriving[0]
            + arriving[1] * arriving[1]
            + leaving[0] * leaving[0]
            + leaving[1] * leaving[1];
        let estimate = self.z * self.dt * sounding_cells * passing;
        self.state.energy += samples * self.energy_rate * (estimate - self.state.energy);
    }

    /// Energy of the string's waves and springs, J.
    pub fn stored_energy(&self) -> f64 {
        let waves: f64 = self.transverse.iter().map(WaveLine::square_sum).sum();
        let allpass: f64 = self
            .state
            .dispersion
            .iter()
            .flatten()
            .chain(&self.state.nut_allpass)
            .map(|s| s * s)
            .sum();
        self.z * self.dt * (waves + allpass)
            + self.z_torsion * self.dt * self.torsion.square_sum()
            + 0.5 * self.state.collide_psi * self.state.collide_psi
    }

    /// Samples the hair was on the string and samples it slid, since the
    /// last call.
    pub(crate) fn take_slip_counts(&mut self) -> (u64, u64) {
        let counts = (self.state.bow_samples, self.state.slip_samples);
        self.state.bow_samples = 0;
        self.state.slip_samples = 0;
        counts
    }

    pub(crate) fn any_non_finite(&self) -> bool {
        self.transverse.iter().any(WaveLine::any_non_finite) || self.torsion.any_non_finite()
    }

    /// Whether what has lately passed the bridge end, or twists there now,
    /// was finite: a state gone wrong anywhere on the string shows here
    /// within a round trip.
    #[inline]
    pub(crate) fn seems_finite(&self) -> bool {
        self.state.energy.is_finite() && self.torsion.arriving().is_finite()
    }
}

payload!(PhysicalString, transverse, torsion, state);

/// Coefficients of an elliptic halfband lowpass built from two allpass
/// branches, `count` of them, for a transition band `transition` wide (as a
/// fraction of the input rate) centred on a quarter of it.
fn halfband_coefficients(count: usize, transition: f64) -> Vec<f64> {
    let mut k = ((1.0 - 2.0 * transition) * PI / 4.0).tan();
    k *= k;
    let kk = (1.0 - k * k).powf(0.25);
    let e = 0.5 * (1.0 - kk) / (1.0 + kk);
    let e4 = e.powi(4);
    let q = e * (1.0 + e4 * (2.0 + e4 * (15.0 + 150.0 * e4)));
    let order = (2 * count + 1) as f64;
    (1..=count)
        .map(|c| {
            let c = c as f64;
            let mut num = 0.0;
            let mut sign = 1.0;
            for i in 0..64 {
                let term = q.powi(i * (i + 1)) * ((2 * i + 1) as f64 * c * PI / order).sin() * sign;
                num += term;
                sign = -sign;
                if term.abs() < 1e-100 {
                    break;
                }
            }
            let mut den = 0.5;
            let mut sign = -1.0;
            for i in 1..64 {
                let term = q.powi(i * i) * (2.0 * i as f64 * c * PI / order).cos() * sign;
                den += term;
                sign = -sign;
                if term.abs() < 1e-100 {
                    break;
                }
            }
            let ww = (num * q.powf(0.25) / den).powi(2);
            let x = ((1.0 - ww * k) * (1.0 - ww / k)).sqrt() / (1.0 + ww);
            (1.0 - x) / (1.0 + x)
        })
        .collect()
}

/// Gain of the halfband built from `coefficients` at `theta` radians per
/// input sample.
fn halfband_gain(coefficients: &[f64], theta: f64) -> f64 {
    let z2 = Complex64::from_polar(1.0, -2.0 * theta);
    let mut branch = [Complex64::new(1.0, 0.0), Complex64::from_polar(1.0, -theta)];
    for (i, &c) in coefficients.iter().enumerate() {
        branch[i % 2] *= (c + z2) / (1.0 + c * z2);
    }
    (0.5 * (branch[0] + branch[1])).norm()
}

/// Channels the decimator carries: the two radiated by the modes in the
/// string loop and the two components of the bridge-foot force.
pub const DECIMATED_CHANNELS: usize = 4;
type Frame = [f64; DECIMATED_CHANNELS];

#[derive(Clone, Debug)]
struct HalfbandStage {
    coefficients: Vec<f64>,
    /// Input and output history of each allpass section.
    x: Vec<Frame>,
    y: Vec<Frame>,
    held: Frame,
    phase: u32,
}

payload!(HalfbandStage, x, y, held, phase);

impl HalfbandStage {
    fn new(transition: f64, stopband_db: f64) -> Self {
        let mut count = 2;
        let coefficients = loop {
            let coefficients = halfband_coefficients(count, transition);
            let edge = TAU * (0.25 + 0.5 * transition);
            let worst = (0..=512)
                .map(|i| halfband_gain(&coefficients, edge + (PI - edge) * i as f64 / 512.0))
                .fold(0.0, f64::max);
            if 20.0 * worst.log10() <= -stopband_db || count == 24 {
                break coefficients;
            }
            count += 1;
        };
        Self {
            x: vec![[0.0; DECIMATED_CHANNELS]; coefficients.len()],
            y: vec![[0.0; DECIMATED_CHANNELS]; coefficients.len()],
            coefficients,
            held: [0.0; DECIMATED_CHANNELS],
            phase: 0,
        }
    }

    #[inline]
    fn branch(&mut self, mut frame: Frame, first: usize) -> Frame {
        let mut i = first;
        while i < self.coefficients.len() {
            let c = self.coefficients[i];
            let (x, y) = (&mut self.x[i], &mut self.y[i]);
            for ch in 0..DECIMATED_CHANNELS {
                let out = (frame[ch] - y[ch]) * c + x[ch];
                x[ch] = frame[ch];
                y[ch] = out;
                frame[ch] = out;
            }
            i += 2;
        }
        frame
    }

    /// Takes one input frame; every second call returns an output frame.
    #[inline]
    fn push(&mut self, frame: Frame) -> Option<Frame> {
        if self.phase == 0 {
            self.held = frame;
            self.phase = 1;
            return None;
        }
        self.phase = 0;
        // The later sample of the pair takes the branch without the delay.
        let direct = self.branch(frame, 0);
        let held = self.held;
        let delayed = self.branch(held, 1);
        let mut out = [0.0; DECIMATED_CHANNELS];
        for ch in 0..DECIMATED_CHANNELS {
            out[ch] = 0.5 * (direct[ch] + delayed[ch]);
        }
        Some(out)
    }
}

/// Brings the string loop's rate down to the output rate through halfband
/// stages of two allpass branches each, every stage keeping what would fold
/// onto the audio band more than 80 dB down.
#[derive(Clone, Debug)]
pub struct PolyphaseDecimator {
    stages: Vec<HalfbandStage>,
}

payload!(PolyphaseDecimator, stages);

/// Share of the output rate the decimator protects: 20.5 kHz at 48 kHz.
const PROTECTED_BAND: f64 = 0.427;
const STOPBAND_DB: f64 = 96.0;

impl PolyphaseDecimator {
    /// A decimator by `factor`: 1, 2, 4 or 8.
    pub fn new(factor: usize) -> Self {
        let mut stages = Vec::new();
        let mut ratio = factor;
        while ratio > 1 {
            // This stage halves `ratio` times the output rate. What folds
            // onto the protected band lies above half its input rate less
            // that band.
            let transition = 0.5 - 2.0 * PROTECTED_BAND / ratio as f64;
            stages.push(HalfbandStage::new(transition, STOPBAND_DB));
            ratio /= 2;
        }
        Self { stages }
    }

    pub fn factor(&self) -> usize {
        1 << self.stages.len()
    }

    /// Takes one frame at the loop's rate; every `factor`-th call returns a
    /// frame at the output rate.
    #[inline]
    pub fn push(&mut self, mut frame: Frame) -> Option<Frame> {
        for stage in &mut self.stages {
            frame = stage.push(frame)?;
        }
        Some(frame)
    }

    pub fn clear(&mut self) {
        for stage in &mut self.stages {
            stage.x.fill([0.0; DECIMATED_CHANNELS]);
            stage.y.fill([0.0; DECIMATED_CHANNELS]);
            stage.held = [0.0; DECIMATED_CHANNELS];
            stage.phase = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::string_instrument::calibration::{StringFamily, family_strings};

    #[test]
    fn harmonic_touch_uses_standing_wave_phase_and_suppresses_non_nodes() {
        fn mode(string: &PhysicalString, cells: f64, pressure: f64, mut theta: f64) -> f64 {
            let reflection = Complex64::new(-1.0, 0.0);
            for _ in 0..24 {
                let gain = string.loop_gain(cells, pressure, theta, reflection);
                let alpha = cells / string.nut_cells();
                let lag = dispersion_lag(string.dispersion_for(alpha), string.sections, theta);
                theta += gain.arg() / (2.0 * cells + lag / theta + 1.0);
            }
            assert!(
                string
                    .loop_gain(cells, pressure, theta, reflection)
                    .arg()
                    .abs()
                    < 1e-10
            );
            theta
        }
        fn ring_modes(
            template: &PhysicalString,
            mut drive: StringDrive,
            theta: [f64; 2],
        ) -> [f64; 2] {
            let mut string = template.clone();
            let count = (0.18 / string.dt) as usize;
            let mut sums = [Complex64::new(0.0, 0.0); 2];
            let mut phase = [Complex64::new(1.0, 0.0); 2];
            let step = theta.map(|w| Complex64::from_polar(1.0, w));
            let friction = FrictionParams::rosin(0.8, 0.3);
            let mut diagnostics = Diagnostics::default();
            for n in 0..count {
                drive.pluck_force = if n == 0 { [0.1, 0.0] } else { [0.0; 2] };
                let arriving = string.excite(
                    &drive,
                    FrictionLawKind::ElastoPlastic,
                    &friction,
                    &mut diagnostics,
                );
                string.advance([-arriving[0], -arriving[1]]);
                if n >= count / 2 {
                    let window = 0.5
                        - 0.5 * (TAU * (n - count / 2) as f64 / (count - count / 2) as f64).cos();
                    for k in 0..2 {
                        sums[k] += window * arriving[0] * phase[k];
                    }
                }
                for k in 0..2 {
                    phase[k] *= step[k];
                }
            }
            assert_eq!(diagnostics, Diagnostics::default());
            sums.map(|sum| sum.norm())
        }
        let spec = family_strings(StringFamily::Cello, false)[2];
        for tier in [QualityTier::Monitor, QualityTier::Standard] {
            let rate = 48_000.0 * tier.oversampling() as f64;
            let string = PhysicalString::new(&spec, tier, rate, 0.011, 1);
            for (order, share, pressure, alpha) in [(2.0, 0.5, 0.0, 1.0), (4.0, 0.75, 1.0, 0.87)] {
                let cells = alpha * string.nut_cells();
                let theta = mode(
                    &string,
                    cells,
                    pressure,
                    TAU * spec.f0_hz * order / (rate * alpha),
                );
                let unwanted = mode(&string, cells, pressure, TAU * spec.f0_hz / (rate * alpha));
                let node = string.touch_node(cells, theta, Complex64::new(-1.0, 0.0), share);
                let mut drive = StringDrive {
                    stop_cells: cells,
                    finger_pressure: pressure,
                    dispersion: string.dispersion_for(alpha),
                    pluck_cells: 0.173 * cells,
                    ..StringDrive::default()
                };
                let untouched = ring_modes(&string, drive, [theta, unwanted]);
                drive.touch_cells = node;
                let touched = ring_modes(&string, drive, [theta, unwanted]);
                drive.touch_cells = node + cells / 12.0;
                let non_node = ring_modes(&string, drive, [theta, unwanted]);
                assert!(
                    touched[0] > 0.8 * untouched[0],
                    "{tier:?} order {order}: {untouched:?} -> {touched:?}"
                );
                assert!(
                    touched[1] < 0.1 * untouched[1],
                    "{tier:?} order {order}: {untouched:?} -> {touched:?}"
                );
                assert!(
                    non_node[0] < 0.5 * touched[0],
                    "{tier:?} order {order}: {touched:?} -> {non_node:?}"
                );
            }
        }
    }

    #[test]
    fn ribbon_midpoint_admittance_includes_coincident_and_partial_sites() {
        for positions in [[8.25, 8.25, 8.25], [8.25, 8.75, 9.25], [8.25, 10.5, 14.75]] {
            for shares in [[0.2, 0.3, 0.5], [0.0, 0.0, 1.0]] {
                let mut places = [PlacedPair::default().pair; MAX_SITES];
                let mut aggregate = [0.0; 32];
                for site in 0..MAX_SITES {
                    places[site] = PlacedPair::default().linear(positions[site]);
                    for tap in 0..2 {
                        aggregate[places[site].first + tap] +=
                            shares[site] * places[site].weights[tap];
                    }
                }
                let norm = ribbon_norm(&places, &shares);
                let expected: f64 = aggregate.iter().map(|w| w * w).sum();
                assert!((norm - expected).abs() < 8.0 * f64::EPSILON);
                let mut line = WaveLine::new(32);
                line.inject(&Stencil::linear(8.7), 0.4);
                let z = 0.7;
                let dt = 1.0 / 192_000.0;
                let free: f64 = places
                    .iter()
                    .zip(shares)
                    .map(|(p, s)| s * line.read_pair(p))
                    .sum();
                for force in [-0.9, 0.0, 0.7] {
                    let mut pushed = line.clone();
                    for (place, share) in places.iter().zip(shares) {
                        pushed.inject_pair(place, share * force / (2.0 * z));
                    }
                    let after: f64 = places
                        .iter()
                        .zip(shares)
                        .map(|(p, s)| s * pushed.read_pair(p))
                        .sum();
                    let midpoint = 0.5 * (free + after);
                    assert!((midpoint - free - norm * force / (2.0 * z)).abs() < 1e-15);
                    let delta = z * dt * (pushed.square_sum() - line.square_sum());
                    let work = dt * force * midpoint;
                    let rounding =
                        64.0 * f64::EPSILON * z * dt * (pushed.square_sum() + line.square_sum());
                    assert!((delta - work).abs() <= rounding);
                }
                assert_eq!(
                    ribbon_norm(&places[..1], &shares[..1]),
                    shares[0].powi(2) * places[0].norm
                );
            }
        }
    }

    #[test]
    fn stopped_ribbon_matches_single_footprint_and_lifts_without_drive() {
        let spec = family_strings(StringFamily::Cello, false)[2];
        let friction = FrictionParams::rosin(0.8, 0.3);
        for coarse in [false, true] {
            let mut ribbon = PhysicalString::new(&spec, QualityTier::Standard, 192_000.0, 0.011, 1);
            ribbon.coarse = coarse;
            ribbon.sites = 3;
            let mut single = ribbon.clone();
            single.sites = 1;
            // All three sites clip onto the same short stopped length.
            let mut drive = StringDrive {
                stop_cells: 6.25,
                finger_pressure: 1.0,
                bow_cells: 20.0 + 2.0 * ribbon.site_spacing,
                bow_velocity: 0.4,
                site_force: [0.2, 0.3, 0.5],
                ..StringDrive::default()
            };
            let mut diagnostics = Diagnostics::default();
            for step in 0..16 {
                drive.bow_velocity = if step < 8 { 0.4 } else { -0.1 };
                let mut one = drive;
                one.site_force = [1.0, 0.0, 0.0];
                ribbon.excite(
                    &drive,
                    FrictionLawKind::ElastoPlastic,
                    &friction,
                    &mut diagnostics,
                );
                single.excite(
                    &one,
                    FrictionLawKind::ElastoPlastic,
                    &friction,
                    &mut diagnostics,
                );
                assert!((ribbon.state.rel_velocity - single.state.rel_velocity).abs() < 1e-12);
                assert!((ribbon.state.bristle - single.state.bristle).abs() < 1e-15);
                assert!(
                    (ribbon.transverse[0].square_sum() - single.transverse[0].square_sum()).abs()
                        < 1e-12
                );
                assert!((ribbon.torsion.square_sum() - single.torsion.square_sum()).abs() < 1e-12);
            }
            if coarse {
                assert_eq!(ribbon.torsion.square_sum(), 0.0);
            }
            let idle = StringDrive::default();
            let before = ribbon.transverse[0].square_sum() + ribbon.transverse[1].square_sum();
            ribbon.excite(
                &idle,
                FrictionLawKind::ElastoPlastic,
                &friction,
                &mut diagnostics,
            );
            assert_eq!(ribbon.state.bristle, 0.0);
            assert_eq!(ribbon.state.bowed, 0);
            let after = ribbon.transverse[0].square_sum() + ribbon.transverse[1].square_sum();
            assert!(after <= before + 64.0 * f64::EPSILON * before);
            // A genuinely untouched string uses the no-drive path.
            let mut untouched =
                PhysicalString::new(&spec, QualityTier::Standard, 192_000.0, 0.011, 1);
            untouched.coarse = coarse;
            assert_eq!(
                untouched.excite(
                    &idle,
                    FrictionLawKind::ElastoPlastic,
                    &friction,
                    &mut diagnostics
                ),
                [0.0; 2]
            );
            assert_eq!(untouched.transverse[0].square_sum(), 0.0);
            assert_eq!(diagnostics, Diagnostics::default());
        }
    }

    #[test]
    fn driven_ribbon_port_work_bounds_bristle_storage_through_load_and_lift() {
        let params = FrictionParams::rosin(0.8, 0.3);
        let dt = 1.0 / 192_000.0;
        let z = 0.7;
        let z_twist = 0.4;
        for positions in [[8.25, 8.25, 8.25], [8.25, 8.75, 9.25], [8.25, 11.5, 14.75]] {
            for coarse in [false, true] {
                for law in [
                    FrictionLawKind::ElastoPlastic,
                    FrictionLawKind::ElastoPlasticThermal,
                ] {
                    let shares = [0.2, 0.3, 0.5];
                    let places = positions.map(|p| PlacedPair::default().linear(p));
                    let twist = PlacedPair::default().linear(5.4);
                    let mut line = WaveLine::new(32);
                    let mut torsion = WaveLine::new(16);
                    line.inject(&Stencil::linear(9.1), 0.1);
                    let mut contact = ContactState::default();
                    let mut previous_load = 0.0;
                    let mut diagnostics = Diagnostics::default();
                    for (normal, bow) in [
                        (0.8, 0.3),
                        (2.0, -0.02),
                        (0.1, -4.0),
                        (0.0, 0.0),
                        (0.4, 0.2),
                    ] {
                        for _ in 0..8 {
                            let free: f64 = places
                                .iter()
                                .zip(shares)
                                .map(|(p, s)| s * line.read_pair(p))
                                .sum();
                            let turning = if coarse {
                                0.0
                            } else {
                                torsion.read_pair(&twist)
                            };
                            let admittance = ribbon_norm(&places, &shares) / (2.0 * z)
                                + if coarse {
                                    0.0
                                } else {
                                    twist.norm / (2.0 * z_twist)
                                };
                            let before =
                                z * dt * line.square_sum() + z_twist * dt * torsion.square_sum();
                            let old_bristle = contact.bristle;
                            let old_storage = 0.5
                                * previous_load
                                * params.bristle_stiffness
                                * old_bristle.powi(2);
                            let normal_work = 0.5
                                * (normal - previous_load)
                                * params.bristle_stiffness
                                * old_bristle.powi(2);
                            let input = ContactInput {
                                v_free: free + turning,
                                admittance,
                                v_bow: bow,
                                normal_force: normal,
                                dt,
                                roughness_seed: 7,
                            };
                            let force =
                                solve_contact(law, &params, &mut contact, &input, &mut diagnostics);
                            for (p, share) in places.iter().zip(shares) {
                                line.inject_pair(p, share * force / (2.0 * z));
                            }
                            if !coarse {
                                torsion.inject_pair(&twist, force / (2.0 * z_twist));
                            }
                            let post: f64 = places
                                .iter()
                                .zip(shares)
                                .map(|(p, s)| s * line.read_pair(p))
                                .sum();
                            let post_turn = if coarse {
                                0.0
                            } else {
                                torsion.read_pair(&twist)
                            };
                            let midpoint = 0.5 * (free + turning + post + post_turn);
                            assert!((midpoint - bow - contact.rel_velocity).abs() < 2e-14);
                            let after =
                                z * dt * line.square_sum() + z_twist * dt * torsion.square_sum();
                            let storage =
                                0.5 * normal * params.bristle_stiffness * contact.bristle.powi(2);
                            let roundoff = 256.0
                                * f64::EPSILON
                                * (before
                                    + after
                                    + old_storage
                                    + storage
                                    + normal_work.abs()
                                    + dt * force.abs() * (midpoint.abs() + bow.abs()));
                            // Actual injected wave energy, not a
                            // contact-only reconstruction of port work.
                            assert!((after - before - dt * force * midpoint).abs() <= roundoff);
                            let scale = (input.v_free - bow).abs()
                                + normal
                                    * admittance
                                    * params.mu_static
                                    * (1.0 + 3.0 * params.roughness)
                                + 1e-12;
                            let residual_work = dt
                                * contact.rel_velocity.abs()
                                * super::super::friction::RESIDUAL_TOLERANCE
                                * scale
                                / admittance;
                            assert!(
                                after - before + storage
                                    - old_storage
                                    - dt * force * bow
                                    - normal_work
                                    <= roundoff + residual_work
                            );
                            previous_load = normal;
                        }
                    }
                    assert_eq!(diagnostics, Diagnostics::default());
                }
            }
        }
    }

    #[test]
    fn stencil_map_is_monotone_and_puts_reflections_where_asked() {
        for points in [4, 6] {
            let map = StencilMap::new(points);
            assert!(map.inverse.windows(2).all(|w| w[1] > w[0]), "{points}");
            // At low frequency the reflection's phase says where it came from.
            let theta = 0.01;
            for i in 0..40 {
                let position = 20.0 + i as f64 * 0.137;
                let r = map
                    .stencil(position)
                    .reflection(theta, Complex64::new(1.0, 0.0));
                let from = (-(-r).arg()).rem_euclid(TAU) / (2.0 * theta);
                assert!((from - position).abs() < 2e-3, "{points} {position} {from}");
                assert!(r.norm() <= 1.0 + 1e-12);
            }
        }
    }

    #[test]
    fn contacts_keep_the_energy_account() {
        // A rigid stop reflects everything that the stencil can resolve and
        // never adds to it, wherever it sits.
        let map = StencilMap::new(6);
        let mut line = WaveLine::new(64);
        line.inject(&Stencil::linear(20.3), 1.0);
        let mut before = line.square_sum();
        for step in 0..4000 {
            let st = map.stencil(48.0 + 3.0 * (step as f64 * 0.01).sin());
            let v = line.read(&st);
            line.inject(&st, -v / st.norm());
            let arriving = line.arriving();
            line.advance(-arriving);
            let now = line.square_sum();
            assert!(now <= before * (1.0 + 1e-12), "{step}: {before} -> {now}");
            before = now;
        }
        assert!(before > 0.5, "{before}");
    }

    #[test]
    fn dispersion_sections_are_allpass_and_speed_up_high_partials() {
        let spec = family_strings(StringFamily::Cello, false)[2];
        let string = PhysicalString::new(&spec, QualityTier::Standard, 192_000.0, 0.011, 1);
        let a = string.dispersion_for(1.0);
        assert!((-1.0..0.0).contains(&a), "{a}");
        // Delay per radian falls with frequency.
        let low = dispersion_lag(a, 4, 0.005) / 0.005;
        let high = dispersion_lag(a, 4, 0.05) / 0.05;
        assert!(high < low, "{low} {high}");
        // The bend is the stiff string's: partial n sharp by B n^2 / 2.
        let theta = TAU * 10.0 * spec.f0_hz / 192_000.0;
        let lead = low * theta - dispersion_lag(a, 4, theta);
        let wanted = TAU * 10.0 * 0.5 * spec.stiffness_b0 * 100.0;
        assert!((lead / wanted - 1.0).abs() < 0.1, "{lead} {wanted}");
    }

    #[test]
    fn decimator_stopband_is_over_80_db() {
        for factor in [2usize, 4, 8] {
            let rate = 48_000.0 * factor as f64;
            let mut worst_pass: f64 = 0.0;
            let mut worst_stop: f64 = -200.0;
            // Tones that land in the audio band after folding, and tones in it.
            for (hz, folds) in [
                (1_000.0, false),
                (10_000.0, false),
                (19_000.0, false),
                (28_000.0, true),
                (31_000.0, true),
                (47_000.0, true),
                (rate / 2.0 - 3_000.0, true),
                (rate / 2.0 - 15_000.0, true),
            ] {
                if hz >= rate / 2.0 {
                    continue;
                }
                let mut decimator = PolyphaseDecimator::new(factor);
                assert_eq!(decimator.factor(), factor);
                let (mut sum, mut count) = (0.0, 0);
                for n in 0..(rate as usize) {
                    let x = (TAU * hz * n as f64 / rate).sin();
                    if let Some(out) = decimator.push([x, 0.0, 0.0, x])
                        && n > rate as usize / 4
                    {
                        sum += out[0] * out[0];
                        count += 1;
                        assert_eq!(out[0], out[3]);
                    }
                }
                let db = 10.0 * (2.0 * sum / count as f64).log10();
                if folds {
                    worst_stop = worst_stop.max(db);
                } else {
                    worst_pass = worst_pass.max(db.abs());
                }
            }
            assert!(worst_stop < -80.0, "x{factor}: {worst_stop} dB");
            assert!(worst_pass < 0.01, "x{factor}: {worst_pass} dB");
        }
    }
}
