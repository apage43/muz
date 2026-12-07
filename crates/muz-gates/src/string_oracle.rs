//! Offline reference solver for one stiff string with two transverse
//! polarizations: a double-precision finite-difference time-domain scheme with
//! an exact discrete energy balance. It is a measuring stick for production
//! string cores, not a real-time kernel: it allocates, and it favours an
//! auditable scheme over speed.
//!
//! # Model
//!
//! Each polarization `u(x, t)` of a string of length `L` obeys
//!
//! ```text
//! mu u_tt = T u_xx - EI u_xxxx - 2 mu s0 u_t + 2 mu s1 u_txx + delta(x - x_bow) F_bow
//! ```
//!
//! with a simply supported nut at `x = 0`. The bridge end at `x = L` is either
//! simply supported too, or rides a passive set of bridge modes (mass, spring
//! and damper, each moving along its own direction in the H/V plane), which is
//! the only thing that couples the two polarizations. The bow acts on H.
//!
//! # Scheme
//!
//! Kinetic, potential and dissipation energies are assembled as quadratic
//! forms `M`, `K`, `C` of the grid displacements, with the bridge constraint
//! substituted in, and stepped as
//!
//! ```text
//! J (x+ - 2x + x-)/k^2 + C (x+ - x-)/(2k) + K x = f,   J = M + k^2 K_bend / 4
//! ```
//!
//! Tension is explicit, loss is centred, and bending is averaged over the
//! three time levels (which is what the `K_bend` term in `J` amounts to). The
//! grid can therefore sit at the wave equation's stability limit `h = c k`,
//! where the tension term has no numerical dispersion, however stiff the
//! string is. The energy
//!
//! ```text
//! H = 1/2 v' J v + 1/2 x' K x-,   v = (x - x-)/k
//! ```
//!
//! obeys `H+ - H = k (-w' C w + w' f)` with `w = (x+ - x-)/(2k)` exactly, in
//! exact arithmetic: stored energy, dissipated energy and bow work balance to
//! rounding error ([`EnergyBalance`]). `H` is non-negative when `J - k^2 K / 4`
//! is positive definite, which is checked when the solver is built.
//!
//! The bow is a friction junction solved exactly each step: the linear update
//! leaves a scalar relation between the bow force and the string's velocity
//! under the bow, which is intersected with the friction curve. Where the
//! curve gives several answers the one nearest the previous relative velocity
//! is kept, which is the stick-slip hysteresis rule.

use std::f64::consts::{PI, TAU};

/// Physical parameters of one string.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StiffStringParams {
    pub length_m: f64,
    pub tension_n: f64,
    pub linear_density_kg_m: f64,
    /// Bending stiffness `E I`, N m^2.
    pub stiffness_ei: f64,
    /// Frequency-independent loss, 1/s.
    pub loss_s0: f64,
    /// Frequency-dependent loss, m^2/s.
    pub loss_s1: f64,
}

impl StiffStringParams {
    /// A string whose first partial is `first_partial_hz`, with tension and
    /// bending stiffness derived from the inharmonicity coefficient `b`.
    pub fn tuned(
        length_m: f64,
        first_partial_hz: f64,
        linear_density_kg_m: f64,
        inharmonicity_b: f64,
        loss_s0: f64,
        loss_s1: f64,
    ) -> Self {
        let ideal_f0 = first_partial_hz / (1.0 + inharmonicity_b).sqrt();
        let tension_n = linear_density_kg_m * (2.0 * length_m * ideal_f0).powi(2);
        Self {
            length_m,
            tension_n,
            linear_density_kg_m,
            stiffness_ei: inharmonicity_b * tension_n * length_m * length_m / (PI * PI),
            loss_s0,
            loss_s1,
        }
    }

    /// A cello open D string (first partial 146.83 Hz) from literature-order
    /// constants. Provenance: prior.
    pub fn cello_open_d() -> Self {
        Self::tuned(0.69, 146.83, 3.3e-3, 2.0e-4, 1.6, 1.2e-3)
    }

    /// The same string for bowing against a rigid termination: the losses of
    /// the bridge and of torsion, which a rigid end and a purely transverse
    /// string leave out and without which the Helmholtz corner never rounds,
    /// are lumped into the frequency-dependent loss. Provenance: prior.
    pub fn cello_open_d_bowed() -> Self {
        Self {
            loss_s1: 0.05,
            ..Self::cello_open_d()
        }
    }

    pub fn wave_speed_m_s(&self) -> f64 {
        (self.tension_n / self.linear_density_kg_m).sqrt()
    }

    /// Fundamental of the same string without stiffness, `c / 2L`.
    pub fn ideal_f0_hz(&self) -> f64 {
        self.wave_speed_m_s() / (2.0 * self.length_m)
    }

    /// Inharmonicity coefficient `B = pi^2 EI / (T L^2)`.
    pub fn inharmonicity(&self) -> f64 {
        PI * PI * self.stiffness_ei / (self.tension_n * self.length_m * self.length_m)
    }

    /// Frequency of partial `n` of the simply supported string,
    /// `n f0 sqrt(1 + B n^2)`.
    pub fn partial_hz(&self, n: u32) -> f64 {
        let n = f64::from(n);
        n * self.ideal_f0_hz() * (1.0 + self.inharmonicity() * n * n).sqrt()
    }

    /// Wave impedance `sqrt(T mu)`, kg/s.
    pub fn characteristic_impedance(&self) -> f64 {
        (self.tension_n * self.linear_density_kg_m).sqrt()
    }
}

/// One mode of the bridge: a damped oscillator moving along a fixed direction
/// in the plane of the two polarizations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BridgeMode {
    pub mass_kg: f64,
    pub frequency_hz: f64,
    pub q: f64,
    /// Direction of motion: 0 is H (the bowing direction), pi/2 is V.
    pub angle_rad: f64,
}

/// A passive modal bridge termination. The string end follows the sum of the
/// modes' displacements projected on each polarization.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModalBridge {
    pub modes: Vec<BridgeMode>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OracleConfig {
    pub sample_rate_hz: f64,
    /// Bow contact point as a fraction of the string length from the bridge.
    pub bow_position: f64,
    /// Number of grid segments. `None` takes the finest stable grid.
    pub grid_segments: Option<usize>,
    /// `None` is a simply supported (rigid) bridge end.
    pub bridge: Option<ModalBridge>,
}

/// A parameter the solver rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleParam {
    Length,
    Tension,
    LinearDensity,
    Stiffness,
    Loss,
    SampleRate,
    BowPosition,
    BridgeMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleError {
    /// The parameter is not finite or lies outside its physical range.
    InvalidParameter(OracleParam),
    /// Fewer than four grid segments fit the string at this sample rate.
    GridTooCoarse { segments: usize },
    /// More segments were asked for than the stability limit `h >= c k` admits.
    GridBeyondStability { segments: usize, limit: usize },
    /// The stored energy is not positive definite at this time step: a bridge
    /// mode is tuned above `sample_rate / pi`.
    Unstable,
}

/// Friction between bow hair and string as a coefficient curve.
pub trait FrictionCurve {
    /// Largest coefficient the contact holds without sliding.
    fn static_coefficient(&self) -> f64;
    /// Coefficient while sliding at `slip_speed >= 0` (m/s).
    fn slip_coefficient(&self, slip_speed: f64) -> f64;
}

/// `mu_d + (mu_s - mu_d) v0 / (v0 + |v|)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HyperbolicFriction {
    pub mu_static: f64,
    pub mu_dynamic: f64,
    pub v0_m_s: f64,
}

impl Default for HyperbolicFriction {
    fn default() -> Self {
        Self {
            mu_static: 0.8,
            mu_dynamic: 0.3,
            v0_m_s: 0.1,
        }
    }
}

impl FrictionCurve for HyperbolicFriction {
    fn static_coefficient(&self) -> f64 {
        self.mu_static
    }

    fn slip_coefficient(&self, slip_speed: f64) -> f64 {
        self.mu_dynamic
            + (self.mu_static - self.mu_dynamic) * self.v0_m_s / (self.v0_m_s + slip_speed)
    }
}

/// `mu_d + (mu_s - mu_d) exp(-|v| / v0)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExponentialFriction {
    pub mu_static: f64,
    pub mu_dynamic: f64,
    pub v0_m_s: f64,
}

impl FrictionCurve for ExponentialFriction {
    fn static_coefficient(&self) -> f64 {
        self.mu_static
    }

    fn slip_coefficient(&self, slip_speed: f64) -> f64 {
        self.mu_dynamic + (self.mu_static - self.mu_dynamic) * (-slip_speed / self.v0_m_s).exp()
    }
}

/// Bow state for one step. A `force_n` of zero or less is a lifted bow.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BowInput {
    pub velocity_m_s: f64,
    pub force_n: f64,
}

/// A bow stroke at constant normal force whose speed ramps from rest at
/// `accel_m_s2` up to `speed_m_s`. An acceleration of zero or less starts at
/// full speed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BowStroke {
    pub force_n: f64,
    pub speed_m_s: f64,
    pub accel_m_s2: f64,
}

impl BowStroke {
    pub fn velocity_at(&self, seconds: f64) -> f64 {
        if self.accel_m_s2 > 0.0 {
            (self.accel_m_s2 * seconds).min(self.speed_m_s)
        } else {
            self.speed_m_s
        }
    }
}

/// Observables of one time step.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OracleFrame {
    /// Transverse force of the string on the bridge, H polarization, N.
    pub bridge_force_h: f64,
    /// The same for the V polarization.
    pub bridge_force_v: f64,
    /// Friction force of the bow on the string, N.
    pub bow_force: f64,
    /// String velocity under the bow minus bow velocity, m/s.
    pub relative_velocity_m_s: f64,
    pub sticking: bool,
}

/// The discrete energy ledger. `stored_j + dissipated_j` equals
/// `initial_j + work_in_j` up to rounding; `relative_drift` is the mismatch
/// relative to the energy that has passed through the string.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnergyBalance {
    /// Kinetic plus potential energy of string and bridge now.
    pub stored_j: f64,
    /// Energy lost to string and bridge damping so far.
    pub dissipated_j: f64,
    /// Net work the bow's friction force has done on the string.
    pub work_in_j: f64,
    /// Stored energy when the state was last set ([`StiffStringOracle::pluck`]
    /// or construction).
    pub initial_j: f64,
    /// Heat generated in the sliding contact (never negative).
    pub friction_heat_j: f64,
    pub relative_drift: f64,
}

/// Which transverse polarization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polarization {
    /// Along the bowing direction.
    H,
    /// Perpendicular to the bowing direction.
    V,
}

/// Symmetric banded matrix, full band stored row by row.
#[derive(Clone, Debug)]
struct Banded {
    n: usize,
    p: usize,
    a: Vec<f64>,
}

impl Banded {
    fn zeros(n: usize, p: usize) -> Self {
        Self {
            n,
            p,
            a: vec![0.0; n * (2 * p + 1)],
        }
    }

    /// Adds `scale * a a'` for the sparse vector `a`.
    fn add_outer(&mut self, scale: f64, a: &[(usize, f64)]) {
        let w = 2 * self.p + 1;
        for &(i, ci) in a {
            for &(j, cj) in a {
                debug_assert!(i.abs_diff(j) <= self.p);
                self.a[i * w + j + self.p - i] += scale * ci * cj;
            }
        }
    }

    /// `self * ca + other * cb`.
    fn combined(&self, ca: f64, other: &Self, cb: f64) -> Self {
        Self {
            n: self.n,
            p: self.p,
            a: self
                .a
                .iter()
                .zip(&other.a)
                .map(|(x, y)| ca * x + cb * y)
                .collect(),
        }
    }

    fn mul_into(&self, x: &[f64], y: &mut [f64]) {
        let (n, p) = (self.n, self.p);
        let w = 2 * p + 1;
        for i in 0..n {
            let row = &self.a[i * w..(i + 1) * w];
            let lo = i.saturating_sub(p);
            let hi = (i + p).min(n - 1);
            let mut acc = 0.0;
            for j in lo..=hi {
                acc += row[j + p - i] * x[j];
            }
            y[i] = acc;
        }
    }

    /// `x' A y`.
    fn bilinear(&self, x: &[f64], y: &[f64]) -> f64 {
        let (n, p) = (self.n, self.p);
        let w = 2 * p + 1;
        let mut total = 0.0;
        for i in 0..n {
            let row = &self.a[i * w..(i + 1) * w];
            let lo = i.saturating_sub(p);
            let hi = (i + p).min(n - 1);
            let mut acc = 0.0;
            for j in lo..=hi {
                acc += row[j + p - i] * y[j];
            }
            total += x[i] * acc;
        }
        total
    }
}

/// Cholesky factor of a symmetric positive definite banded matrix.
#[derive(Clone, Debug)]
struct BandedCholesky {
    n: usize,
    p: usize,
    /// Row `i` holds `L[i][i - p ..= i]`.
    l: Vec<f64>,
}

impl BandedCholesky {
    /// `None` when the matrix is not positive definite.
    fn factor(a: &Banded) -> Option<Self> {
        let (n, p) = (a.n, a.p);
        let (w, lw) = (2 * p + 1, p + 1);
        let mut l = vec![0.0; n * lw];
        for i in 0..n {
            let row_lo = i.saturating_sub(p);
            for j in row_lo..=i {
                let mut sum = a.a[i * w + j + p - i];
                for k in row_lo.max(j.saturating_sub(p))..j {
                    sum -= l[i * lw + k + p - i] * l[j * lw + k + p - j];
                }
                if i == j {
                    if sum <= 0.0 || !sum.is_finite() {
                        return None;
                    }
                    l[i * lw + p] = sum.sqrt();
                } else {
                    l[i * lw + j + p - i] = sum / l[j * lw + p];
                }
            }
        }
        Some(Self { n, p, l })
    }

    fn solve_in_place(&self, b: &mut [f64]) {
        let (n, p) = (self.n, self.p);
        let lw = p + 1;
        for i in 0..n {
            let row = &self.l[i * lw..(i + 1) * lw];
            let lo = i.saturating_sub(p);
            let mut acc = b[i];
            for k in lo..i {
                acc -= row[k + p - i] * b[k];
            }
            b[i] = acc / row[p];
        }
        for i in (0..n).rev() {
            let hi = (i + p).min(n - 1);
            let mut acc = b[i];
            for (offset, &solved) in b[i + 1..=hi].iter().enumerate() {
                let k = i + 1 + offset;
                acc -= self.l[k * lw + i + p - k] * solved;
            }
            b[i] = acc / self.l[i * lw + p];
        }
    }
}

type Sparse = Vec<(usize, f64)>;

fn dot_sparse(a: &[(usize, f64)], x: &[f64]) -> f64 {
    a.iter().map(|&(i, c)| c * x[i]).sum()
}

/// Maps grid nodes of either polarization onto the solver's unknowns:
/// `[H_1 .. H_{N-1}, q_1 .. q_M, V_{N-1} .. V_1]`. Node 0 is the fixed nut and
/// node `N` follows the bridge modes, so the matrices stay banded.
#[derive(Clone, Debug)]
struct Layout {
    segments: usize,
    /// Projection of each bridge mode on (H, V).
    shapes: Vec<(f64, f64)>,
}

impl Layout {
    fn unknowns(&self) -> usize {
        2 * (self.segments - 1) + self.shapes.len()
    }

    fn half_bandwidth(&self) -> usize {
        (self.shapes.len() + 1).max(2)
    }

    fn mode(&self, m: usize) -> usize {
        self.segments - 1 + m
    }

    fn push_node(&self, pol: Polarization, node: usize, coeff: f64, out: &mut Sparse) {
        let n = self.segments;
        if node == 0 || coeff == 0.0 {
            return;
        }
        if node < n {
            out.push(match pol {
                Polarization::H => (node - 1, coeff),
                Polarization::V => (n - 1 + self.shapes.len() + (n - 1 - node), coeff),
            });
            return;
        }
        for (m, &(h, v)) in self.shapes.iter().enumerate() {
            let shape = match pol {
                Polarization::H => h,
                Polarization::V => v,
            };
            if shape != 0.0 {
                out.push((self.mode(m), coeff * shape));
            }
        }
    }

    /// Linear interpolation of a polarization at `position_m` from the nut.
    fn interpolant(&self, pol: Polarization, position_m: f64, spacing_m: f64) -> Sparse {
        let cells = position_m / spacing_m;
        let node = (cells.floor() as usize).min(self.segments - 1);
        let frac = cells - node as f64;
        let mut out = Sparse::new();
        self.push_node(pol, node, 1.0 - frac, &mut out);
        self.push_node(pol, node + 1, frac, &mut out);
        out
    }
}

const SCAN_POINTS: usize = 48;

/// The reference solver. See the module documentation for the scheme.
#[derive(Clone, Debug)]
pub struct StiffStringOracle<F: FrictionCurve = HyperbolicFriction> {
    params: StiffStringParams,
    friction: F,
    dt: f64,
    spacing_m: f64,
    layout: Layout,
    /// `M + k^2 K_bend / 4`.
    inertia: Banded,
    damping: Banded,
    stiffness: Banded,
    /// `2J/k^2 - K`.
    now_op: Banded,
    /// `J/k^2 - C/(2k)`.
    prev_op: Banded,
    /// Factor of `J/k^2 + C/(2k)`.
    solver: BandedCholesky,
    stiffness_factor: BandedCholesky,
    x_now: Vec<f64>,
    x_prev: Vec<f64>,
    x_next: Vec<f64>,
    scratch: Vec<f64>,
    bow_position: f64,
    bow_shape: Sparse,
    /// Response of the next state to a unit bow force.
    bow_response: Vec<f64>,
    bow_gain: f64,
    bridge_row_h: Sparse,
    bridge_row_v: Sparse,
    /// Slip speeds scanned for friction roots, as fractions of the largest
    /// possible slip.
    scan_fractions: [f64; SCAN_POINTS + 1],
    prev_relative_velocity: f64,
    initial_j: f64,
    dissipated_j: f64,
    work_in_j: f64,
    gross_work_j: f64,
    friction_heat_j: f64,
}

impl StiffStringOracle<HyperbolicFriction> {
    /// A solver with the default hyperbolic friction curve.
    pub fn new(params: StiffStringParams, config: &OracleConfig) -> Result<Self, OracleError> {
        Self::with_friction(params, config, HyperbolicFriction::default())
    }
}

impl<F: FrictionCurve> StiffStringOracle<F> {
    pub fn with_friction(
        params: StiffStringParams,
        config: &OracleConfig,
        friction: F,
    ) -> Result<Self, OracleError> {
        let positive = |v: f64| v.is_finite() && v > 0.0;
        let non_negative = |v: f64| v.is_finite() && v >= 0.0;
        if !positive(params.length_m) {
            return Err(OracleError::InvalidParameter(OracleParam::Length));
        }
        if !positive(params.tension_n) {
            return Err(OracleError::InvalidParameter(OracleParam::Tension));
        }
        if !positive(params.linear_density_kg_m) {
            return Err(OracleError::InvalidParameter(OracleParam::LinearDensity));
        }
        if !non_negative(params.stiffness_ei) {
            return Err(OracleError::InvalidParameter(OracleParam::Stiffness));
        }
        if !non_negative(params.loss_s0) || !non_negative(params.loss_s1) {
            return Err(OracleError::InvalidParameter(OracleParam::Loss));
        }
        if !positive(config.sample_rate_hz) {
            return Err(OracleError::InvalidParameter(OracleParam::SampleRate));
        }
        if !(config.bow_position > 0.0 && config.bow_position < 1.0) {
            return Err(OracleError::InvalidParameter(OracleParam::BowPosition));
        }
        let modes: &[BridgeMode] = config.bridge.as_ref().map_or(&[], |b| &b.modes);
        if modes.iter().any(|m| {
            !positive(m.mass_kg)
                || !positive(m.frequency_hz)
                || !positive(m.q)
                || !m.angle_rad.is_finite()
        }) {
            return Err(OracleError::InvalidParameter(OracleParam::BridgeMode));
        }

        let dt = 1.0 / config.sample_rate_hz;
        let (length, tension, density) = (
            params.length_m,
            params.tension_n,
            params.linear_density_kg_m,
        );
        // Smallest spacing at which the explicit tension update is stable; a
        // hair coarser keeps the Nyquist mode strictly inside.
        let min_spacing = (tension / density).sqrt() * dt;
        let limit = (length / (min_spacing * (1.0 + 1e-9))).floor() as usize;
        let segments = config.grid_segments.unwrap_or(limit);
        if segments > limit {
            return Err(OracleError::GridBeyondStability { segments, limit });
        }
        if segments < 4 {
            return Err(OracleError::GridTooCoarse { segments });
        }
        let h = length / segments as f64;

        let layout = Layout {
            segments,
            shapes: modes
                .iter()
                .map(|m| (m.angle_rad.cos(), m.angle_rad.sin()))
                .collect(),
        };
        let (n, p) = (layout.unknowns(), layout.half_bandwidth());
        let mut inertia = Banded::zeros(n, p);
        let mut damping = Banded::zeros(n, p);
        let mut stiffness = Banded::zeros(n, p);
        let mut rows = [vec![0.0; n], vec![0.0; n]];
        let mut element = Sparse::new();
        for (pol, row) in [Polarization::H, Polarization::V]
            .into_iter()
            .zip(&mut rows)
        {
            // Lumped mass and mass-proportional loss; the bridge end carries
            // half a cell.
            for node in 1..=segments {
                let m = if node < segments {
                    density * h
                } else {
                    0.5 * density * h
                };
                element.clear();
                layout.push_node(pol, node, 1.0, &mut element);
                inertia.add_outer(m, &element);
                damping.add_outer(2.0 * params.loss_s0 * m, &element);
            }
            // Tension: one spring per segment, with the frequency-dependent
            // loss as a dashpot across the same segment.
            for cell in 0..segments {
                element.clear();
                layout.push_node(pol, cell + 1, 1.0, &mut element);
                layout.push_node(pol, cell, -1.0, &mut element);
                stiffness.add_outer(tension / h, &element);
                damping.add_outer(2.0 * params.loss_s1 * density / h, &element);
                if cell + 1 == segments {
                    for &(i, c) in &element {
                        row[i] += tension / h * c;
                    }
                }
            }
            // Bending: curvature at every interior node. None at the ends,
            // which is the simply supported (zero moment) condition. A
            // quarter of it, times k^2, joins the inertia: the bending force
            // is averaged over three time levels.
            for node in 1..segments {
                element.clear();
                layout.push_node(pol, node - 1, 1.0, &mut element);
                layout.push_node(pol, node, -2.0, &mut element);
                layout.push_node(pol, node + 1, 1.0, &mut element);
                let bend = params.stiffness_ei / (h * h * h);
                stiffness.add_outer(bend, &element);
                inertia.add_outer(0.25 * dt * dt * bend, &element);
                if node + 1 == segments {
                    for &(i, c) in &element {
                        row[i] += bend * c;
                    }
                }
            }
        }
        for (m, mode) in modes.iter().enumerate() {
            let omega = TAU * mode.frequency_hz;
            let unit = [(layout.mode(m), 1.0)];
            inertia.add_outer(mode.mass_kg, &unit);
            stiffness.add_outer(mode.mass_kg * omega * omega, &unit);
            damping.add_outer(mode.mass_kg * omega / mode.q, &unit);
        }

        // Positive stored energy needs J - k^2 K / 4 positive definite.
        if BandedCholesky::factor(&inertia.combined(1.0, &stiffness, -0.25 * dt * dt)).is_none() {
            return Err(OracleError::Unstable);
        }
        let inv_k2 = 1.0 / (dt * dt);
        let solver = BandedCholesky::factor(&inertia.combined(inv_k2, &damping, 0.5 / dt))
            .ok_or(OracleError::Unstable)?;
        let stiffness_factor = BandedCholesky::factor(&stiffness).ok_or(OracleError::Unstable)?;
        let now_op = inertia.combined(2.0 * inv_k2, &stiffness, -1.0);
        let prev_op = inertia.combined(inv_k2, &damping, -0.5 / dt);
        let sparse = |row: &[f64]| -> Sparse {
            row.iter()
                .enumerate()
                .filter(|&(_, &c)| c != 0.0)
                .map(|(i, &c)| (i, c))
                .collect()
        };
        let mut scan_fractions = [1.0; SCAN_POINTS + 1];
        for (i, f) in scan_fractions.iter_mut().enumerate() {
            *f = 10f64.powf(-6.0 * (1.0 - i as f64 / SCAN_POINTS as f64));
        }
        let mut oracle = Self {
            params,
            friction,
            dt,
            spacing_m: h,
            inertia,
            damping,
            stiffness,
            now_op,
            prev_op,
            solver,
            stiffness_factor,
            x_now: vec![0.0; n],
            x_prev: vec![0.0; n],
            x_next: vec![0.0; n],
            scratch: vec![0.0; n],
            bow_position: config.bow_position,
            bow_shape: Sparse::new(),
            bow_response: vec![0.0; n],
            bow_gain: 0.0,
            bridge_row_h: sparse(&rows[0]),
            bridge_row_v: sparse(&rows[1]),
            scan_fractions,
            prev_relative_velocity: 0.0,
            initial_j: 0.0,
            dissipated_j: 0.0,
            work_in_j: 0.0,
            gross_work_j: 0.0,
            friction_heat_j: 0.0,
            layout,
        };
        oracle.place_bow(config.bow_position);
        Ok(oracle)
    }

    fn place_bow(&mut self, bow_position: f64) {
        self.bow_position = bow_position;
        let x = self.params.length_m * (1.0 - bow_position);
        self.bow_shape = self.layout.interpolant(Polarization::H, x, self.spacing_m);
        self.bow_response.fill(0.0);
        for &(i, c) in &self.bow_shape {
            self.bow_response[i] = c;
        }
        self.solver.solve_in_place(&mut self.bow_response);
        self.bow_gain = dot_sparse(&self.bow_shape, &self.bow_response);
    }

    /// Moves the bow contact point (a fraction of the length from the bridge,
    /// strictly between 0 and 1).
    pub fn set_bow_position(&mut self, bow_position: f64) -> Result<(), OracleError> {
        if !(bow_position > 0.0 && bow_position < 1.0) {
            return Err(OracleError::InvalidParameter(OracleParam::BowPosition));
        }
        self.place_bow(bow_position);
        Ok(())
    }

    pub fn params(&self) -> &StiffStringParams {
        &self.params
    }

    pub fn sample_rate_hz(&self) -> f64 {
        1.0 / self.dt
    }

    pub fn grid_segments(&self) -> usize {
        self.layout.segments
    }

    pub fn bow_position(&self) -> f64 {
        self.bow_position
    }

    /// Displacement of one polarization at `position` (a fraction of the
    /// length from the nut), m.
    pub fn displacement(&self, pol: Polarization, position: f64) -> f64 {
        let x = self.params.length_m * position.clamp(0.0, 1.0);
        dot_sparse(
            &self.layout.interpolant(pol, x, self.spacing_m),
            &self.x_now,
        )
    }

    /// Releases the string from rest in the static shape a point force takes
    /// it to: `position` is a fraction of the length from the bridge, `angle_rad`
    /// the pull direction in the H/V plane (0 is H) and `displacement_m` the
    /// deflection at the plucking point. Restarts the energy ledger.
    pub fn pluck(&mut self, position: f64, displacement_m: f64, angle_rad: f64) {
        let x = self.params.length_m * (1.0 - position.clamp(0.0, 1.0));
        let pull_h = self.layout.interpolant(Polarization::H, x, self.spacing_m);
        let pull_v = self.layout.interpolant(Polarization::V, x, self.spacing_m);
        let mut shape = vec![0.0; self.x_now.len()];
        for &(i, c) in &pull_h {
            shape[i] += angle_rad.cos() * c;
        }
        for &(i, c) in &pull_v {
            shape[i] += angle_rad.sin() * c;
        }
        self.stiffness_factor.solve_in_place(&mut shape);
        let reach = dot_sparse(&pull_h, &shape).hypot(dot_sparse(&pull_v, &shape));
        let scale = if reach > 0.0 {
            displacement_m / reach
        } else {
            0.0
        };
        for (now, s) in self.x_now.iter_mut().zip(&shape) {
            *now = scale * s;
        }
        self.x_prev.copy_from_slice(&self.x_now);
        self.prev_relative_velocity = 0.0;
        self.dissipated_j = 0.0;
        self.work_in_j = 0.0;
        self.gross_work_j = 0.0;
        self.friction_heat_j = 0.0;
        self.initial_j = self.stored_energy();
    }

    fn stored_energy(&self) -> f64 {
        let velocity: Vec<f64> = self
            .x_now
            .iter()
            .zip(&self.x_prev)
            .map(|(now, prev)| (now - prev) / self.dt)
            .collect();
        0.5 * self.inertia.bilinear(&velocity, &velocity)
            + 0.5 * self.stiffness.bilinear(&self.x_now, &self.x_prev)
    }

    pub fn energy_balance(&self) -> EnergyBalance {
        let stored_j = self.stored_energy();
        let scale = self.initial_j + self.gross_work_j;
        let mismatch = stored_j + self.dissipated_j - self.initial_j - self.work_in_j;
        EnergyBalance {
            stored_j,
            dissipated_j: self.dissipated_j,
            work_in_j: self.work_in_j,
            initial_j: self.initial_j,
            friction_heat_j: self.friction_heat_j,
            relative_drift: if scale > 0.0 {
                mismatch.abs() / scale
            } else {
                0.0
            },
        }
    }

    /// Solves `v + gain * F = free` with `F` the friction force opposing the
    /// relative velocity `v` under `normal` force. Returns `(v, F on the
    /// string, sticking)`.
    fn solve_contact(&self, free: f64, gain: f64, normal: f64) -> (f64, f64, bool) {
        let reach = gain * normal;
        let magnitude = free.abs();
        let sign = if free >= 0.0 { 1.0 } else { -1.0 };
        let previous = self.prev_relative_velocity;
        let stick = (0.0, -free / gain, true);
        let mut best: Option<(f64, f64, bool)> = None;
        let mut consider = |candidate: (f64, f64, bool)| {
            if best.is_none_or(|b| (candidate.0 - previous).abs() < (b.0 - previous).abs()) {
                best = Some(candidate);
            }
        };
        if magnitude <= reach * self.friction.static_coefficient() {
            consider(stick);
        }
        if magnitude > 0.0 {
            // Sliding at speed s in the direction of `free` needs
            // s + reach * mu(s) = |free|, so s lies in (0, |free|]. Roots where
            // the residual rises through zero are the stable ones.
            let residual = |s: f64| s + reach * self.friction.slip_coefficient(s) - magnitude;
            let (mut lo, mut r_lo) = (0.0, residual(0.0));
            for fraction in self.scan_fractions {
                let hi = magnitude * fraction;
                let r_hi = residual(hi);
                if r_lo < 0.0 && r_hi >= 0.0 {
                    let (mut a, mut b) = (lo, hi);
                    for _ in 0..64 {
                        let mid = 0.5 * (a + b);
                        if mid <= a || mid >= b {
                            break;
                        }
                        if residual(mid) < 0.0 {
                            a = mid;
                        } else {
                            b = mid;
                        }
                    }
                    let s = 0.5 * (a + b);
                    consider((
                        sign * s,
                        -sign * normal * self.friction.slip_coefficient(s),
                        false,
                    ));
                }
                lo = hi;
                r_lo = r_hi;
            }
        }
        best.unwrap_or(stick)
    }

    /// Advances one time step.
    pub fn step(&mut self, bow: BowInput) -> OracleFrame {
        let n = self.x_now.len();
        self.now_op.mul_into(&self.x_now, &mut self.x_next);
        self.prev_op.mul_into(&self.x_prev, &mut self.scratch);
        for i in 0..n {
            self.x_next[i] -= self.scratch[i];
        }
        self.solver.solve_in_place(&mut self.x_next);

        let two_k = 2.0 * self.dt;
        let (mut force, mut relative, mut sticking) = (0.0, 0.0, false);
        let bowing = bow.force_n > 0.0;
        if bowing {
            let free = (dot_sparse(&self.bow_shape, &self.x_next)
                - dot_sparse(&self.bow_shape, &self.x_prev))
                / two_k
                - bow.velocity_m_s;
            (relative, force, sticking) =
                self.solve_contact(free, self.bow_gain / two_k, bow.force_n);
            for i in 0..n {
                self.x_next[i] += self.bow_response[i] * force;
            }
        }

        // Centred velocity: the one the energy identity is written in.
        for i in 0..n {
            self.scratch[i] = (self.x_next[i] - self.x_prev[i]) / two_k;
        }
        self.dissipated_j += self.dt * self.damping.bilinear(&self.scratch, &self.scratch);
        if bowing {
            let string_velocity = dot_sparse(&self.bow_shape, &self.scratch);
            let work = self.dt * force * string_velocity;
            self.work_in_j += work;
            self.gross_work_j += work.abs();
            self.friction_heat_j -= self.dt * force * (string_velocity - bow.velocity_m_s);
            self.prev_relative_velocity = relative;
        } else {
            self.prev_relative_velocity = 0.0;
        }

        std::mem::swap(&mut self.x_prev, &mut self.x_now);
        std::mem::swap(&mut self.x_now, &mut self.x_next);
        OracleFrame {
            bridge_force_h: -dot_sparse(&self.bridge_row_h, &self.x_now),
            bridge_force_v: -dot_sparse(&self.bridge_row_v, &self.x_now),
            bow_force: force,
            relative_velocity_m_s: relative,
            sticking,
        }
    }

    /// Runs `frames` steps with the bow lifted.
    pub fn run_free(&mut self, frames: usize) -> Vec<OracleFrame> {
        (0..frames)
            .map(|_| self.step(BowInput::default()))
            .collect()
    }

    /// Runs `frames` steps of `stroke`, starting the stroke now.
    pub fn run_bowed(&mut self, stroke: &BowStroke, frames: usize) -> Vec<OracleFrame> {
        (0..frames)
            .map(|frame| {
                self.step(BowInput {
                    velocity_m_s: stroke.velocity_at(frame as f64 * self.dt),
                    force_n: stroke.force_n,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strings::{
        BowRegime, BowSweepPoint, F0Search, GuettlerScanner, OnsetDetector, RegimeClassifier,
        SchellengScanner, Spectrum, Window, estimate_f0,
    };

    const OPEN_D_HZ: f64 = 146.83;

    fn rigid(sample_rate_hz: f64, bow_position: f64) -> OracleConfig {
        OracleConfig {
            sample_rate_hz,
            bow_position,
            grid_segments: None,
            bridge: None,
        }
    }

    fn bridge_force(point: BowSweepPoint, sample_rate_hz: f64, seconds: f64) -> Vec<f32> {
        let mut oracle = StiffStringOracle::new(
            StiffStringParams::cello_open_d_bowed(),
            &rigid(sample_rate_hz, point.bow_position),
        )
        .unwrap();
        let stroke = BowStroke {
            force_n: point.bow_force,
            speed_m_s: point.bow_speed,
            accel_m_s2: point.bow_accel,
        };
        oracle
            .run_bowed(&stroke, (seconds * sample_rate_hz) as usize)
            .iter()
            .map(|frame| frame.bridge_force_h as f32)
            .collect()
    }

    /// With the bow lifted the string only loses energy, and what it has lost
    /// plus what it still holds is what the pluck gave it.
    #[test]
    fn free_decay_is_passive_and_energy_is_accounted_for() {
        let coupled = ModalBridge {
            modes: vec![
                BridgeMode {
                    mass_kg: 0.02,
                    frequency_hz: 480.0,
                    q: 12.0,
                    angle_rad: 0.35,
                },
                BridgeMode {
                    mass_kg: 0.012,
                    frequency_hz: 1150.0,
                    q: 20.0,
                    angle_rad: 1.9,
                },
            ],
        };
        for bridge in [None, Some(coupled)] {
            let config = OracleConfig {
                bridge,
                ..rigid(24_000.0, 0.1)
            };
            let mut oracle =
                StiffStringOracle::new(StiffStringParams::cello_open_d(), &config).unwrap();
            oracle.pluck(0.127, 0.002, 0.4);
            let initial = oracle.energy_balance();
            assert!(initial.initial_j > 0.0 && initial.stored_j == initial.initial_j);
            let mut stored = initial.stored_j;
            let mut v_force = 0.0f64;
            for _ in 0..40 {
                for frame in oracle.run_free(150) {
                    v_force = v_force.max(frame.bridge_force_v.abs());
                    assert!(frame.bow_force == 0.0 && !frame.sticking);
                }
                let now = oracle.energy_balance();
                assert!(
                    now.stored_j < stored,
                    "stored energy rose with the bow lifted: {now:?}"
                );
                assert!(now.relative_drift < 1e-10, "{now:?}");
                assert!(now.work_in_j == 0.0 && now.friction_heat_j == 0.0);
                stored = now.stored_j;
            }
            let end = oracle.energy_balance();
            assert!(end.dissipated_j > 0.2 * end.initial_j, "{end:?}");
            assert!(v_force > 0.0, "the pluck was angled, so V must move");
        }
    }

    /// A bridge mode leaning between the polarizations couples them; a rigid
    /// bridge keeps a string plucked along H in H.
    #[test]
    fn only_the_bridge_couples_the_polarizations() {
        let run = |bridge: Option<ModalBridge>| -> f64 {
            let config = OracleConfig {
                bridge,
                ..rigid(16_000.0, 0.1)
            };
            let mut oracle =
                StiffStringOracle::new(StiffStringParams::cello_open_d(), &config).unwrap();
            oracle.pluck(0.2, 0.002, 0.0);
            oracle
                .run_free(1600)
                .iter()
                .fold(0.0, |peak: f64, frame| peak.max(frame.bridge_force_v.abs()))
        };
        assert_eq!(run(None), 0.0);
        let leaning = ModalBridge {
            modes: vec![BridgeMode {
                mass_kg: 0.02,
                frequency_hz: 480.0,
                q: 12.0,
                angle_rad: 0.6,
            }],
        };
        assert!(run(Some(leaning)) > 1e-3);
    }

    /// Partials of the plucked string against `n f1 sqrt((1 + B n^2) / (1 + B))`.
    #[test]
    fn plucked_partials_follow_the_stiff_string_series() {
        for inharmonicity in [2.0e-4, 1.5e-3] {
            let params = StiffStringParams::tuned(0.69, OPEN_D_HZ, 3.3e-3, inharmonicity, 0.4, 0.0);
            assert!((params.inharmonicity() - inharmonicity).abs() < 1e-12);
            assert!((params.partial_hz(1) - OPEN_D_HZ).abs() < 1e-9);
            let mut oracle = StiffStringOracle::new(params, &rigid(48_000.0, 0.1)).unwrap();
            oracle.pluck(0.1273, 0.002, 0.0);
            let force: Vec<f32> = oracle
                .run_free(16_800)
                .iter()
                .map(|frame| frame.bridge_force_h as f32)
                .collect();
            assert!(oracle.energy_balance().relative_drift < 1e-10);
            let spectrum = Spectrum::of(&force, 48_000, Window::Hann, 8);
            let cents = |a: f64, b: f64| 1200.0 * (a / b).log2();
            let first = spectrum.peak(OPEN_D_HZ, 8.0).1;
            assert!(cents(first, OPEN_D_HZ).abs() < 2.0, "f1 {first}");
            for n in 1..=10u32 {
                let nf = f64::from(n);
                let expected =
                    nf * first * ((1.0 + inharmonicity * nf * nf) / (1.0 + inharmonicity)).sqrt();
                let (amplitude, measured) = spectrum.peak(expected, 8.0);
                assert!(amplitude > 1e-4, "partial {n} is missing");
                let error = cents(measured, expected);
                assert!(
                    error.abs() < 2.0,
                    "B {inharmonicity} partial {n}: {error:+.2} cents"
                );
                // The stretch itself is many times the tolerance at the top.
                if n == 10 {
                    assert!(cents(measured, nf * first) > 15.0);
                }
            }
        }
    }

    /// Bowed inside the playable range the open D locks into Helmholtz motion:
    /// one slip per period, sticking for the rest, a sawtooth force on the
    /// bridge at the string's pitch, and an energy ledger that still balances.
    #[test]
    fn bowed_open_d_settles_into_helmholtz_motion() {
        let sample_rate = 16_000.0;
        let beta = 0.135;
        let mut oracle = StiffStringOracle::new(
            StiffStringParams::cello_open_d_bowed(),
            &rigid(sample_rate, beta),
        )
        .unwrap();
        let stroke = BowStroke {
            force_n: 0.4,
            speed_m_s: 0.1,
            accel_m_s2: 0.0,
        };
        let frames = oracle.run_bowed(&stroke, 16_000);
        let balance = oracle.energy_balance();
        assert!(balance.relative_drift < 1e-10, "{balance:?}");
        assert!(balance.work_in_j > 0.0 && balance.friction_heat_j > 0.0);
        assert!(balance.stored_j > 0.0 && balance.dissipated_j > 0.0);

        let tail = &frames[12_800..];
        let periods = tail.len() as f64 * OPEN_D_HZ / sample_rate;
        let releases = tail
            .windows(2)
            .filter(|w| w[0].sticking && !w[1].sticking)
            .count();
        let per_period = releases as f64 / periods;
        assert!(
            (per_period - 1.0).abs() < 0.08,
            "{per_period} slips per period"
        );
        let stuck = tail.iter().filter(|f| f.sticking).count() as f64 / tail.len() as f64;
        // Ideally `1 - beta`; the rounded Helmholtz corner lengthens the slip.
        assert!(stuck > 0.72 && stuck < 1.0 - 0.6 * beta, "sticking {stuck}");
        // While it sticks the string moves with the bow; friction never pushes.
        for frame in tail {
            if frame.sticking {
                assert_eq!(frame.relative_velocity_m_s, 0.0);
            } else {
                assert!(frame.bow_force * frame.relative_velocity_m_s <= 0.0);
            }
            assert!(frame.bow_force.abs() <= 0.8 * stroke.force_n + 1e-12);
        }

        let force: Vec<f32> = tail.iter().map(|f| f.bridge_force_h as f32).collect();
        let pitch = estimate_f0(&force, sample_rate as u32, F0Search::default());
        assert!(pitch.clarity > 0.95, "{pitch:?}");
        assert!(
            (1200.0 * (pitch.hz / OPEN_D_HZ).log2()).abs() < 15.0,
            "{pitch:?}"
        );
        let classifier = RegimeClassifier::bridge_force(sample_rate as u32, OPEN_D_HZ, 1e-4);
        let seen = classifier.classify(&force);
        assert_eq!(seen.regime, BowRegime::Helmholtz, "{seen:?}");
        assert!((seen.slips_per_period - 1.0).abs() < 0.15, "{seen:?}");
        // A sawtooth: partials fall as 1/n (the ones the bow point does not
        // touch).
        let spectrum = Spectrum::of(&force, sample_rate as u32, Window::Hann, 4);
        let first = spectrum.peak(pitch.hz, 6.0).0;
        for (n, expected_db) in [(2.0, -6.0), (3.0, -9.5), (4.0, -12.0)] {
            let level = 20.0 * (spectrum.peak(n * pitch.hz, 6.0).0 / first).log10();
            assert!(
                (level - expected_db).abs() < 3.0,
                "partial {n}: {level:.1} dB"
            );
        }
    }

    /// The steady-state map over bow position and force has Schelleng's
    /// shape: at each position a band of Helmholtz motion, multiple slipping
    /// beneath it, raucous or anomalously low motion above it, the band lying
    /// at higher force the nearer the bridge, with the lower bound rising
    /// faster than the upper one.
    #[test]
    fn schelleng_wedge_of_the_open_d() {
        let sample_rate = 16_000.0;
        let scanner = SchellengScanner {
            bow_positions: vec![0.06, 0.09, 0.135, 0.2],
            bow_forces: (0..8).map(|i| 0.05 * 2f64.powi(i)).collect(),
            bow_speed: 0.1,
            settle_s: 0.88,
            classifier: RegimeClassifier::bridge_force(sample_rate as u32, OPEN_D_HZ, 1e-4),
        };
        let map = scanner.scan(|point| bridge_force(point, sample_rate, 1.0));
        let picture = format!(
            "{:?}",
            map.cells.iter().map(|c| c.regime).collect::<Vec<_>>()
        );
        assert!(map.dead_positions().is_empty(), "{picture}");
        assert_eq!(map.count(BowRegime::Silent), 0, "{picture}");
        assert!(
            map.playable_fraction() > 0.25 && map.playable_fraction() < 0.6,
            "{picture}"
        );
        assert!(map.wedge_area_decades() > 0.4, "{picture}");
        assert!(map.count(BowRegime::MultipleSlip) >= 6, "{picture}");
        assert!(
            map.count(BowRegime::Raucous) + map.count(BowRegime::Subharmonic) >= 4,
            "{picture}"
        );

        let bounds: Vec<(f64, f64)> = map.force_bounds().into_iter().map(Option::unwrap).collect();
        let forces = &map.bow_forces;
        for (position, &(low, high)) in bounds.iter().enumerate() {
            let below = forces.iter().position(|&f| f == low).unwrap();
            let above = forces.iter().position(|&f| f == high).unwrap();
            if below > 0 {
                assert_eq!(
                    map.regime(position, below - 1),
                    BowRegime::MultipleSlip,
                    "{picture}"
                );
            }
            if above + 1 < forces.len() {
                let over = map.regime(position, above + 1);
                assert!(
                    matches!(over, BowRegime::Raucous | BowRegime::Subharmonic),
                    "{picture}"
                );
            }
        }
        // Nearer the bridge both bounds are higher.
        let (near, far) = (bounds[0], bounds[bounds.len() - 1]);
        assert!(near.0 >= 4.0 * far.0 && near.1 >= 2.0 * far.1, "{bounds:?}");
        let (upper, lower) = (map.max_force_slope(), map.min_force_slope());
        assert!((-1.8..=-0.5).contains(&upper), "max force slope {upper}");
        assert!((-3.5..=-1.3).contains(&lower), "min force slope {lower}");
        assert!(lower < upper, "the wedge must close toward the bridge");
    }

    /// The onset map over bow acceleration and force has Guettler's shape:
    /// clean attacks lie on a band where more acceleration needs more force,
    /// too little force for the acceleration never gives Helmholtz motion,
    /// and too much holds it back.
    #[test]
    fn guettler_onset_region_of_the_open_d() {
        let sample_rate = 16_000.0;
        let scanner = GuettlerScanner {
            bow_position: 0.135,
            bow_accels: (0..7).map(|i| 0.1 * 2f64.powi(i)).collect(),
            bow_forces: (0..6).map(|i| 0.1 * 2f64.powi(i)).collect(),
            bow_speed: 0.1,
            sample_rate: sample_rate as u32,
            f0_hz: OPEN_D_HZ,
            detector: OnsetDetector::SlipIntervals,
            acceptable_ms: 100.0,
        };
        let map = scanner.scan(|point| bridge_force(point, sample_rate, 0.6));
        let picture = format!(
            "{:?}",
            map.onsets
                .iter()
                .map(|o| o.pre_helmholtz_ms.round())
                .collect::<Vec<_>>()
        );
        let share = map.acceptable_fraction();
        assert!(share > 0.15 && share < 0.7, "{share} {picture}");
        assert!(map.acceptable_area_decades() > 0.5, "{picture}");
        let spread = map.pre_helmholtz_distribution();
        assert!(
            spread.never_fraction > 0.2 && spread.never_fraction < 0.8,
            "{spread:?}"
        );
        assert!(
            spread.median_ms < 150.0 && spread.p90_ms > spread.median_ms,
            "{spread:?}"
        );
        // Every stroke slips, and the harder it is pressed the later.
        for accel in 0..map.bow_accels.len() {
            let light = map.onset(accel, 1).first_slip_ms;
            let heavy = map.onset(accel, map.bow_forces.len() - 1).first_slip_ms;
            assert!(light.is_finite() && heavy > light, "{picture}");
        }
        // Mean log force of the clean attacks at the gentlest and at the
        // briskest accelerations.
        let centre = |accels: std::ops::Range<usize>| -> f64 {
            let logs: Vec<f64> = accels
                .flat_map(|a| (0..map.bow_forces.len()).map(move |f| (a, f)))
                .filter(|&(a, f)| map.is_acceptable(a, f))
                .map(|(_, f)| map.bow_forces[f].log2())
                .collect();
            assert!(!logs.is_empty(), "{picture}");
            logs.iter().sum::<f64>() / logs.len() as f64
        };
        let (gentle, brisk) = (centre(0..3), centre(4..7));
        assert!(
            brisk > gentle + 0.7,
            "gentle {gentle} brisk {brisk} {picture}"
        );
        // The corners off the band: brisk and light never locks, and neither
        // does the heaviest force at any acceleration within the stroke.
        for accel in 4..7 {
            assert!(!map.is_acceptable(accel, 0), "{picture}");
        }
        for accel in 0..map.bow_accels.len() {
            assert!(
                !map.is_acceptable(accel, map.bow_forces.len() - 1),
                "{picture}"
            );
        }
    }

    #[test]
    fn friction_curves_fall_from_static_toward_dynamic() {
        let hyperbolic = HyperbolicFriction::default();
        let exponential = ExponentialFriction {
            mu_static: 0.8,
            mu_dynamic: 0.3,
            v0_m_s: 0.1,
        };
        for curve in [&hyperbolic as &dyn FrictionCurve, &exponential] {
            assert_eq!(curve.slip_coefficient(0.0), curve.static_coefficient());
            let mut last = curve.static_coefficient();
            for step in 1..200 {
                let mu = curve.slip_coefficient(0.01 * f64::from(step));
                assert!(mu < last && mu > 0.3);
                last = mu;
            }
        }
        // Either curve drives the same string into Helmholtz motion.
        let mut oracle = StiffStringOracle::with_friction(
            StiffStringParams::cello_open_d_bowed(),
            &rigid(16_000.0, 0.135),
            exponential,
        )
        .unwrap();
        let stroke = BowStroke {
            force_n: 0.4,
            speed_m_s: 0.1,
            accel_m_s2: 0.0,
        };
        let force: Vec<f32> = oracle.run_bowed(&stroke, 16_000)[12_800..]
            .iter()
            .map(|f| f.bridge_force_h as f32)
            .collect();
        assert!(oracle.energy_balance().relative_drift < 1e-10);
        let seen = RegimeClassifier::bridge_force(16_000, OPEN_D_HZ, 1e-4).classify(&force);
        assert_eq!(seen.regime, BowRegime::Helmholtz, "{seen:?}");
    }

    #[test]
    fn unphysical_setups_are_rejected() {
        let params = StiffStringParams::cello_open_d();
        let build = |params: StiffStringParams, config: &OracleConfig| {
            StiffStringOracle::new(params, config)
                .map(|_| ())
                .unwrap_err()
        };
        let invalid = OracleError::InvalidParameter;
        assert_eq!(
            build(
                StiffStringParams {
                    tension_n: 0.0,
                    ..params
                },
                &rigid(16_000.0, 0.1)
            ),
            invalid(OracleParam::Tension)
        );
        assert_eq!(
            build(
                StiffStringParams {
                    loss_s1: -1.0,
                    ..params
                },
                &rigid(16_000.0, 0.1)
            ),
            invalid(OracleParam::Loss)
        );
        assert_eq!(
            build(params, &rigid(16_000.0, 1.0)),
            invalid(OracleParam::BowPosition)
        );
        assert_eq!(
            build(params, &rigid(f64::NAN, 0.1)),
            invalid(OracleParam::SampleRate)
        );
        assert_eq!(
            build(params, &rigid(1_000.0, 0.1)),
            OracleError::GridTooCoarse { segments: 3 }
        );
        let limit = StiffStringOracle::new(params, &rigid(16_000.0, 0.1))
            .unwrap()
            .grid_segments();
        let finer = OracleConfig {
            grid_segments: Some(limit + 1),
            ..rigid(16_000.0, 0.1)
        };
        assert_eq!(
            build(params, &finer),
            OracleError::GridBeyondStability {
                segments: limit + 1,
                limit
            }
        );
        // A bridge mode above sample_rate / pi cannot be stepped explicitly.
        let shrill = OracleConfig {
            bridge: Some(ModalBridge {
                modes: vec![BridgeMode {
                    mass_kg: 0.01,
                    frequency_hz: 7_000.0,
                    q: 10.0,
                    angle_rad: 0.0,
                }],
            }),
            ..rigid(16_000.0, 0.1)
        };
        assert_eq!(build(params, &shrill), OracleError::Unstable);
        // A coarser grid than the limit is allowed.
        let coarse = OracleConfig {
            grid_segments: Some(limit / 2),
            ..rigid(16_000.0, 0.1)
        };
        let mut oracle = StiffStringOracle::new(params, &coarse).unwrap();
        assert_eq!(oracle.grid_segments(), limit / 2);
        oracle.pluck(0.3, 0.001, 0.0);
        assert!((oracle.displacement(Polarization::H, 0.7) - 0.001).abs() < 1e-12);
        assert_eq!(oracle.displacement(Polarization::V, 0.7), 0.0);
        assert!(oracle.set_bow_position(0.0).is_err());
        assert!(oracle.set_bow_position(0.2).is_ok());
        assert_eq!(oracle.bow_position(), 0.2);
    }
}
