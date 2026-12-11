//! The bow: four friction laws behind one contact solver, the rosin's
//! micro-roughness, and the bouncing stick.
//!
//! A contact sees midpoint velocity `v = v_free + k f`: `v_free` is the
//! surface velocity the string would have without the bow, `f` the friction
//! force on the string and `k` the string's point admittance (transverse plus
//! torsional). The law gives `f` from the sliding velocity `v - v_bow`, the
//! normal force and its own state. A bristle can return stored elastic
//! energy, so its force need not oppose instantaneous slip. Passivity is a
//! work-plus-storage bound, including work supplied by changes of normal load.

use super::Diagnostics;
use super::calibration::SeedStream;

/// The friction law of the bow hair on the string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrictionLawKind {
    /// Static friction with a hyperbolic falling curve and the stick-slip
    /// hysteresis rule. Solved in closed form.
    Hyperbolic,
    /// Friction set by the temperature of the rosin at the contact: sliding
    /// heats it on two time scales, incoming hair cools it.
    ThermalRateState,
    /// A bristle that deflects elastically before it slides.
    ElastoPlastic,
    /// The bristle with its friction levels softened by contact temperature.
    ElastoPlasticThermal,
}

impl FrictionLawKind {
    pub const ALL: [Self; 4] = [
        Self::Hyperbolic,
        Self::ThermalRateState,
        Self::ElastoPlastic,
        Self::ElastoPlasticThermal,
    ];

    pub(crate) fn index(self) -> u32 {
        match self {
            Self::Hyperbolic => 0,
            Self::ThermalRateState => 1,
            Self::ElastoPlastic => 2,
            Self::ElastoPlasticThermal => 3,
        }
    }
}

/// What touches the string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum HairMode {
    /// Rosined hair.
    #[default]
    Hair,
    /// The wood of the stick: harder, and it barely grips.
    ColLegno,
}

/// Constants of the friction laws. Provenance: prior, except the two
/// friction levels, which follow published rosin measurements.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrictionParams {
    pub mu_static: f64,
    pub mu_dynamic: f64,
    /// Sliding speed at which the hyperbolic curve has fallen half way, m/s.
    pub hyperbolic_v0: f64,
    /// Sliding speed under which the thermal law is viscous, m/s.
    pub viscous_speed: f64,
    /// Heating of the fast and slow layers per metre slid under unit
    /// friction coefficient, in units of the softening temperature.
    pub heat_gain: [f64; 2],
    /// Cooling time of the two layers at rest, s.
    pub cool_time_s: [f64; 2],
    /// Length of hair in contact, m: incoming hair renews it.
    pub contact_length_m: f64,
    /// Bristle stiffness per unit normal load, 1/m.
    pub bristle_stiffness: f64,
    /// Damping of bristle deflection per unit normal load, s/m.
    pub bristle_damping: f64,
    /// Sliding speed at which the bristle's friction level has fallen half
    /// way from the static to the sliding one, m/s. Past it the level falls
    /// as the speed to the power 3/2.
    pub stribeck_speed: f64,
    /// Share of the steady deflection the bristle reaches before it yields.
    pub breakaway: f64,
    /// Depth of the rosin's micro-roughness: relative deviation of the
    /// friction coefficient along the hair.
    pub roughness: f64,
    /// Correlation length of the roughness along the hair, m.
    pub roughness_length_m: f64,
}

payload!(
    FrictionParams,
    mu_static,
    mu_dynamic,
    hyperbolic_v0,
    viscous_speed,
    heat_gain,
    cool_time_s,
    contact_length_m,
    bristle_stiffness,
    bristle_damping,
    stribeck_speed,
    breakaway,
    roughness,
    roughness_length_m
);

impl FrictionParams {
    pub fn rosin(mu_static: f64, mu_dynamic: f64) -> Self {
        Self {
            mu_static,
            mu_dynamic,
            hyperbolic_v0: 0.05,
            viscous_speed: 1.0e-2,
            heat_gain: [4.0e5, 1.0e3],
            cool_time_s: [1.5e-5, 5.0e-4],
            contact_length_m: 5.0e-4,
            bristle_stiffness: 2.0e4,
            bristle_damping: 0.3,
            stribeck_speed: 0.1,
            breakaway: 0.2,
            roughness: 0.07,
            roughness_length_m: 6.0e-5,
        }
    }

    /// The same contact with the wood of the stick.
    pub fn wood(&self) -> Self {
        Self {
            mu_static: 0.45 * self.mu_static,
            mu_dynamic: 0.8 * self.mu_dynamic,
            roughness: 2.0 * self.roughness,
            ..*self
        }
    }
}

/// State of one contact site.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ContactState {
    /// 0 sticking, 1 sliding (hyperbolic law).
    pub sliding: u32,
    /// Midpoint sliding velocity of the previous sample, m/s.
    pub rel_velocity: f64,
    /// Bristle deflection, m.
    pub bristle: f64,
    /// Temperatures of the fast and slow layers over ambient.
    pub heat: [f64; 2],
    /// Distance the string has slid along the hair, m.
    pub slide_m: f64,
}

/// One sample of one contact site.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactInput {
    /// Surface velocity of the string without the friction force, m/s.
    pub v_free: f64,
    /// Midpoint admittance of the string footprint, m/(N s).
    pub admittance: f64,
    pub v_bow: f64,
    /// Normal force on the site, N.
    pub normal_force: f64,
    pub dt: f64,
    /// Seed of the roughness along the hair.
    pub roughness_seed: u64,
}

/// Residual of the contact equation a solve may leave, relative to the scale
/// of its terms.
pub const RESIDUAL_TOLERANCE: f64 = 1.0e-9;
const NEWTON_CAP: usize = 16;
const SOLVE_CAP: usize = 60;

fn lattice(seed: u64, cell: i64) -> f64 {
    let mut z = seed ^ (cell as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 52) as f64 - 1.0
}

/// Relative deviation of the friction coefficient at a place on the hair.
/// The hair's surface is a smooth random relief over the distance slid, and
/// what the string feels of it is its slope: climbing an asperity costs
/// force and coming down it gives the force back. The noise this makes is
/// made only while the string slides, has no steady part, and is brighter
/// the faster the string slides.
fn roughness_at(params: &FrictionParams, seed: u64, slide_m: f64) -> f64 {
    if params.roughness == 0.0 {
        return 0.0;
    }
    let at = slide_m / params.roughness_length_m;
    // The whole part, rounded down, without a call into the maths library.
    let mut cell = at as i64;
    if cell as f64 > at {
        cell -= 1;
    }
    let t = at - cell as f64;
    let (a, b) = (lattice(seed, cell), lattice(seed, cell.wrapping_add(1)));
    // Slope of the cubic that joins the two heights.
    params.roughness * (b - a) * 6.0 * t * (1.0 - t)
}

/// Solves one contact site for the friction force on the string, N, and
/// advances the site's state. The work-conjugate midpoint velocity is
/// `v_free + admittance * force`, not the post-injection wave read.
pub fn solve_contact(
    law: FrictionLawKind,
    params: &FrictionParams,
    state: &mut ContactState,
    input: &ContactInput,
    diagnostics: &mut Diagnostics,
) -> f64 {
    let fn_ = input.normal_force;
    if fn_ <= 0.0 {
        // Off the string: the bristle relaxes and the rosin cools.
        state.sliding = 1;
        state.rel_velocity = input.v_free - input.v_bow;
        state.bristle = 0.0;
        cool(params, state, input, 0.0);
        return 0.0;
    }
    // A friction coefficient is never negative, however rough the hair.
    let rough = (1.0 + roughness_at(params, input.roughness_seed, state.slide_m)).max(0.0);
    let (mu_s, mu_d) = (params.mu_static * rough, params.mu_dynamic * rough);
    // Sliding velocity without friction, and the reach of the normal force.
    let d = input.v_free - input.v_bow;
    let a = input.admittance * fn_;
    let held = state.bristle;
    let rel = match law {
        FrictionLawKind::Hyperbolic => hyperbolic(params, state, d, a, mu_s, mu_d),
        FrictionLawKind::ThermalRateState => {
            let soft = 1.0 / (1.0 + state.heat[0] + state.heat[1]);
            let mu = mu_d + (mu_s - mu_d) * soft;
            let rel = viscous_plastic(params, d, a, mu, diagnostics);
            let coefficient = (d - rel) / a;
            cool(params, state, input, coefficient.abs() * rel.abs());
            rel
        }
        FrictionLawKind::ElastoPlastic => {
            bristle(params, state, input, d, a, mu_s, mu_d, diagnostics)
        }
        FrictionLawKind::ElastoPlasticThermal => {
            let soft = 1.0 / (1.0 + state.heat[0] + state.heat[1]);
            let level = mu_d + (mu_s - mu_d) * soft;
            let before = state.bristle;
            let rel = bristle(params, state, input, d, a, level, mu_d, diagnostics);
            // Only the plastic part of the motion heats the rosin.
            let plastic = rel - (state.bristle - before) / input.dt;
            let coefficient = (d - rel) / a;
            cool(params, state, input, coefficient.abs() * plastic.abs());
            rel
        }
    };
    state.rel_velocity = rel;
    // Only what the bristle does not take up moves the string along the
    // hair.
    state.slide_m += rel * input.dt - (state.bristle - held);
    // v = v_free + k f, and v - v_bow = rel.
    (rel - d) / input.admittance
}

/// Advances the two contact temperatures with `power` of heating (friction
/// coefficient times sliding speed).
fn cool(params: &FrictionParams, state: &mut ContactState, input: &ContactInput, power: f64) {
    let renew = input.v_bow.abs() / params.contact_length_m;
    for layer in 0..2 {
        let rate = 1.0 / params.cool_time_s[layer] + renew;
        // Backward Euler: unconditionally stable for any cooling rate.
        state.heat[layer] = (state.heat[layer] + input.dt * params.heat_gain[layer] * power)
            / (1.0 + input.dt * rate);
    }
}

/// The hyperbolic curve: `mu = mu_d + (mu_s - mu_d) v0 / (v0 + |rel|)` while
/// sliding, anything up to `mu_s` while stuck. Returns the sliding velocity.
fn hyperbolic(
    params: &FrictionParams,
    state: &mut ContactState,
    d: f64,
    a: f64,
    mu_s: f64,
    mu_d: f64,
) -> f64 {
    let v0 = params.hyperbolic_v0;
    let sign = if d >= 0.0 { 1.0 } else { -1.0 };
    let reach = d.abs();
    // Sliding the way the free string would: |rel| = x solves
    // x^2 + x (v0 - reach + a mu_d) + v0 (a mu_s - reach) = 0.
    let b = v0 - reach + a * mu_d;
    let c = v0 * (a * mu_s - reach);
    let can_stick = reach <= a * mu_s;
    let disc = b * b - 4.0 * c;
    let slide = if disc >= 0.0 {
        // The larger root is the stable sliding branch.
        let x = 0.5 * (-b + disc.sqrt());
        (x > 0.0).then_some(x)
    } else {
        None
    };
    let rel = match (can_stick, slide) {
        (false, Some(x)) => sign * x,
        // No root can only be rounding at the edge of the stick range.
        (false, None) => 0.0,
        (true, None) => 0.0,
        // Both are solutions: the hysteresis rule keeps the branch it is on.
        (true, Some(x)) => {
            if state.sliding == 1 && state.rel_velocity * sign > 0.0 {
                sign * x
            } else {
                0.0
            }
        }
    };
    state.sliding = u32::from(rel != 0.0);
    rel
}

/// `rel + a mu rel / sqrt(rel^2 + ve^2) = d`: monotone, so it has one root.
/// Newton from the far side of the knee lands short of the root and then
/// climbs to it without overshooting.
fn viscous_plastic(
    params: &FrictionParams,
    d: f64,
    a: f64,
    mu: f64,
    diagnostics: &mut Diagnostics,
) -> f64 {
    let ve = params.viscous_speed;
    let reach = d.abs();
    let grip = a * mu;
    let residual = |x: f64| x + grip * x / (x * x + ve * ve).sqrt() - reach;
    let ratio = reach / grip;
    let mut x = if ratio < 0.999 {
        (ve * ratio / (1.0 - ratio * ratio).sqrt()).min(reach)
    } else {
        reach
    };
    let scale = reach + grip + 1e-12;
    let mut settled = false;
    let mut low = (reach - grip).max(0.0);
    for _ in 0..NEWTON_CAP {
        let g = residual(x);
        if g.abs() <= RESIDUAL_TOLERANCE * scale {
            settled = true;
            break;
        }
        if g < 0.0 {
            low = low.max(x);
        }
        let h = x * x + ve * ve;
        let slope = 1.0 + grip * ve * ve / (h * h.sqrt());
        x = (x - g / slope).max(low).min(reach);
    }
    if !settled && residual(x).abs() > RESIDUAL_TOLERANCE * scale {
        // Short of the root the force is smaller than the law's and still
        // opposes the sliding: dissipative.
        diagnostics.residual_violations += 1;
        diagnostics.fallback_activations += 1;
        x = low;
    }
    x.copysign(d)
}

/// Kelvin–Voigt bristle in series with dissipative plastic slip:
/// `c = s0 z1 + s1 zdot`, `rel = zdot + mobility c`, `mobility >= 0`.
/// At fixed normal load N, backward Euler gives
///
/// `h N c rel - N s0 (z1²-z0²)/2
///    = N [s0 (z1-z0)²/2 + h s1 zdot² + h mobility c²] >= 0`.
///
/// Yield mobility is `alpha |rel| / mu(rel)`. Fully yielded steady sliding
/// has `c = sign(rel) mu(rel)`, without a viscous tail. Damping only the
/// deflection while making plastic slip proportional to z instead of c
/// would introduce an indefinite damping/plastic cross term.
/// For changing load, first hold z0 fixed and change N0 to N1: the normal
/// actuator supplies `W_N = s0 (N1-N0) z0²/2`. Then apply the fixed-N1 step.
/// Thus `-h force rel + W_N >= E1-E0`, with `E = N s0 z²/2`.
/// Lift sets N1=0 (removing E0 through W_N), then forgets the unloaded z.
/// Thermal softening and roughness change yielding, not this storage.
/// A nonzero solve residual g adds `-h N rel g/a` to the bound.
#[allow(clippy::too_many_arguments)]
fn bristle(
    params: &FrictionParams,
    state: &mut ContactState,
    input: &ContactInput,
    d: f64,
    a: f64,
    mu_top: f64,
    mu_d: f64,
    diagnostics: &mut Diagnostics,
) -> f64 {
    let (s0, s1, dt) = (params.bristle_stiffness, params.bristle_damping, input.dt);
    let z0 = state.bristle;
    let inv_speed = 1.0 / params.stribeck_speed;
    let (lift, reach_z0) = (mu_top - mu_d, z0.abs());
    let kv = dt * s0 + s1;
    // Return deflection and coefficient together. Scaling by `level`
    // avoids dividing by a vanishing friction level; level=0 is the
    // zero-force limit, with the unloaded spring relaxing through s1.
    let constitutive = |rel: f64| -> (f64, f64) {
        let free = z0 + dt * rel;
        let elastic_coefficient = s0 * z0 + kv * rel;
        if z0 * rel <= 0.0 {
            return (free, elastic_coefficient);
        }
        let x = (rel * inv_speed).abs();
        let fall = 1.0 + x * x.sqrt();
        let level = mu_d * fall + lift;
        let held = reach_z0 * s0 * fall;
        if held <= params.breakaway * level {
            return (free, elastic_coefficient);
        }
        let yielding = if held >= level {
            1.0
        } else {
            let t = (held - params.breakaway * level) / ((1.0 - params.breakaway) * level);
            t * t * (3.0 - 2.0 * t)
        };
        let plastic = yielding * rel.abs() * fall;
        let denominator = level + plastic * kv;
        let z = (z0 * (level + plastic * s1) + dt * rel * level) / denominator;
        let coefficient = elastic_coefficient * level / denominator;
        (z, coefficient)
    };
    // The residual at `rel`, and the deflection it leaves.
    let residual = |rel: f64| {
        let (z, coefficient) = constitutive(rel);
        ((rel - d) + a * coefficient, z)
    };
    let scale = d.abs() + a * mu_top + 1e-12;
    let tolerance = RESIDUAL_TOLERANCE * scale;

    // The elastic answer is exact unless the old bristle and slip have the
    // same sign and yield. Yielding then only reduces the magnitude of the
    // same-signed elastic coefficient. At the zero-force answer rel=d,
    // that coefficient has the same sign. These answers bracket a root
    // even when Stribeck weakening makes the residual nonmonotone.
    let stiff = a * (s0 * dt + s1);
    let elastic = (d - a * s0 * z0) / (1.0 + stiff);
    let mut found = None;
    let (g0, z) = residual(elastic);
    if g0.abs() <= tolerance {
        found = Some((elastic, z));
    } else {
        let free = d;
        let (mut low, mut high) = (elastic.min(free), elastic.max(free));
        let (mut g_low, mut g_high) = (residual(low).0, residual(high).0);
        if g_low <= 0.0 && g_high >= 0.0 {
            let mut side = 0;
            for iteration in 0..SOLVE_CAP {
                // Illinois usually converges in a few steps. Reserve the
                // last 48 iterations for bisection, independent of slope
                // or uniqueness of the root.
                let x = if iteration < 12 {
                    let secant = (low * g_high - high * g_low) / (g_high - g_low);
                    if secant > low && secant < high {
                        secant
                    } else {
                        low + 0.5 * (high - low)
                    }
                } else {
                    low + 0.5 * (high - low)
                };
                let (g, z) = residual(x);
                if g.abs() <= tolerance {
                    found = Some((x, z));
                    break;
                }
                if g > 0.0 {
                    (high, g_high) = (x, g);
                    if side == 1 {
                        g_low *= 0.5;
                    }
                    side = 1;
                } else {
                    (low, g_low) = (x, g);
                    if side == -1 {
                        g_high *= 0.5;
                    }
                    side = -1;
                }
            }
        }
    }
    let rel = match found {
        Some((x, z)) => {
            state.bristle = z;
            x
        }
        None => {
            // A spring and a damper: passive whatever the step.
            diagnostics.residual_violations += 1;
            diagnostics.fallback_activations += 1;
            state.bristle = z0 + dt * elastic;
            elastic
        }
    };
    state.sliding = u32::from((state.bristle - z0).abs() < 0.5 * (dt * rel).abs());
    rel
}

/// Mechanical constants of a bow. Provenance: prior, except the hair tension
/// of the cello bow, which is measured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BowStickParams {
    /// Moment of inertia about the hand, kg m^2.
    pub inertia: f64,
    pub hair_length_m: f64,
    pub hair_tension_n: f64,
    /// Distance from the hand to the frog end of the hair, m.
    pub frog_offset_m: f64,
    /// First bending mode of the stick: modal mass, kg, and stiffness, N/m.
    pub stick_mass: f64,
    pub stick_stiffness: f64,
    /// Stiffness a firm grip adds between hand and stick, N/m.
    pub grip_stiffness: f64,
    /// Width of the ribbon of hair, m.
    pub hair_width_m: f64,
}

impl BowStickParams {
    pub fn violin() -> Self {
        Self {
            inertia: 0.0111,
            hair_length_m: 0.65,
            hair_tension_n: 60.0,
            frog_offset_m: 0.05,
            stick_mass: 0.012,
            stick_stiffness: 2500.0,
            grip_stiffness: 4000.0,
            hair_width_m: 0.009,
        }
    }

    pub fn viola() -> Self {
        Self {
            inertia: 0.0125,
            ..Self::violin()
        }
    }

    pub fn cello() -> Self {
        Self {
            inertia: 0.0138,
            hair_length_m: 0.60,
            hair_tension_n: 70.0,
            stick_mass: 0.016,
            stick_stiffness: 3200.0,
            hair_width_m: 0.011,
            ..Self::violin()
        }
    }

    pub fn contrabass() -> Self {
        Self {
            inertia: 0.022,
            hair_length_m: 0.55,
            hair_tension_n: 80.0,
            stick_mass: 0.024,
            stick_stiffness: 4200.0,
            hair_width_m: 0.016,
            ..Self::violin()
        }
    }

    /// Stiffness of the hair against a point load at `bow_point` (0 frog,
    /// 1 tip), N/m, and the mass the string sees there, kg.
    pub fn at(&self, bow_point: f64) -> (f64, f64) {
        let x = bow_point.clamp(0.04, 0.96) * self.hair_length_m;
        let stiffness = self.hair_tension_n * self.hair_length_m / (x * (self.hair_length_m - x));
        let arm = self.frog_offset_m + x;
        (stiffness, self.inertia / (arm * arm))
    }

    /// Series stiffness of hair and stick at `bow_point`, N/m, and the
    /// effective mass the string sees there, kg.
    pub fn series_and_mass(&self, bow_point: f64) -> (f64, f64) {
        let (hair, mass) = self.at(bow_point);
        let series = hair * self.stick_stiffness / (hair + self.stick_stiffness);
        (series, mass)
    }

    /// Rate at which the bow bounces on a string at `bow_point`, Hz.
    pub fn bounce_hz(&self, bow_point: f64) -> f64 {
        let (series, mass) = self.series_and_mass(bow_point);
        (series / mass).sqrt() / std::f64::consts::TAU
    }
}

/// The bow across the string: the stick turning about the hand and bending
/// in its first mode, the hair a one-sided spring between stick and string.
/// It turns the arm's force into the normal force on the string, and bounces
/// when the hand lets it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BowStickDynamics {
    /// Travel of the stick at the contact point toward the string, m; the
    /// hair touches the string at zero.
    pub position: f64,
    pub velocity: f64,
    /// Bending of the stick away from the string, m.
    pub flex: f64,
    pub flex_velocity: f64,
}

impl BowStickDynamics {
    /// The bow resting on the string under `force` (or held off it by a
    /// negative force), everything still.
    pub fn resting(params: &BowStickParams, bow_point: f64, force: f64) -> Self {
        let (hair, _) = params.at(bow_point);
        if force > 0.0 {
            Self {
                position: force / hair + force / params.stick_stiffness,
                velocity: 0.0,
                flex: force / params.stick_stiffness,
                flex_velocity: 0.0,
            }
        } else {
            Self {
                position: force / hair,
                ..Self::default()
            }
        }
    }

    /// One step under the arm's `arm_force` (negative lifts), held with
    /// `grip` (0 loose, 1 firm). `hard` is true for the wood of the stick.
    /// When `max_normal` is `Some(limit)` and `!hard`, a smooth wrist-compliance
    /// ceiling caps the transient hair force on the string below `limit` while
    /// preserving the stick's natural rebound. Returns the normal force on the
    /// string, never negative.
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        params: &BowStickParams,
        bow_point: f64,
        arm_force: f64,
        grip: f64,
        hard: bool,
        max_normal: Option<f64>,
        dt: f64,
    ) -> f64 {
        let (mut hair, mass) = params.at(bow_point);
        if hard {
            hair *= 20.0;
        }
        let series = hair * params.stick_stiffness / (hair + params.stick_stiffness);
        let hand = grip.max(0.0) * params.grip_stiffness;
        let hair_damping = 0.1 * (hair * mass).sqrt();
        let hand_damping =
            2.0 * (0.12 + 0.88 * grip.clamp(0.0, 1.0)) * ((series + hand) * mass).sqrt();
        let stick_damping = 0.06 * (params.stick_stiffness * params.stick_mass).sqrt();

        let squeeze = self.position - self.flex;
        let closing = self.velocity - self.flex_velocity;
        let raw_normal = if squeeze > 0.0 {
            (hair * squeeze + hair_damping * closing).max(0.0)
        } else {
            0.0
        };
        let normal = match max_normal {
            Some(limit) if !hard && limit > 0.0 && raw_normal > 0.80 * limit => {
                let knee = 0.80 * limit;
                let span = limit - knee;
                knee + span * ((raw_normal - knee) / span).tanh()
            }
            _ => raw_normal,
        };
        // The hand aims where the commanded force would hold the bow still.
        let target = arm_force / series;
        let push =
            arm_force.max(0.0) + hand * (target - self.position) - hand_damping * self.velocity;
        self.velocity += dt * (push - raw_normal) / mass;
        self.position += dt * self.velocity;
        let bend = normal - params.stick_stiffness * self.flex - stick_damping * self.flex_velocity;
        self.flex_velocity += dt * bend / params.stick_mass;
        self.flex += dt * self.flex_velocity;
        normal
    }
}

/// Shares of the normal force carried by `sites` places across the hair,
/// the first nearest the bridge. Flat hair loads them alike; tilting the
/// stick (`tilt` toward 1) rolls the load onto the edge away from the
/// bridge. The shares always sum to one.
pub fn ribbon_shares(sites: usize, tilt: f64) -> [f64; 3] {
    let mut shares = [0.0; 3];
    let sites = sites.clamp(1, 3);
    let lean = 4.0 * tilt.clamp(0.0, 1.0);
    let mut total = 0.0;
    for (k, share) in shares.iter_mut().enumerate().take(sites) {
        *share = (-lean * (sites - 1 - k) as f64).exp();
        total += *share;
    }
    for share in &mut shares {
        *share /= total;
    }
    shares
}

/// Seed of the roughness of the hair on one string of one player.
pub(crate) fn roughness_seed(player_seed: u64, string: usize) -> u64 {
    SeedStream::new(player_seed, 64 + string as u64).next_u64()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(v_free: f64, v_bow: f64, normal_force: f64) -> ContactInput {
        ContactInput {
            v_free,
            admittance: 0.9,
            v_bow,
            normal_force,
            dt: 1.0 / 192_000.0,
            roughness_seed: 7,
        }
    }

    #[test]
    fn every_law_solves_its_equation_and_dissipates() {
        let params = FrictionParams::rosin(0.8, 0.3);
        for law in FrictionLawKind::ALL {
            let mut diagnostics = Diagnostics::default();
            let mut state = ContactState::default();
            let mut rng = SeedStream::new(11, law.index().into());
            for step in 0..200_000 {
                let v_free = 1.5 * rng.bipolar() * rng.unit();
                let v_bow = if step % 3 == 0 {
                    0.2
                } else {
                    0.4 * rng.bipolar()
                };
                let normal = 3.0 * rng.unit() * rng.unit();
                let i = input(v_free, v_bow, normal);
                let force = solve_contact(law, &params, &mut state, &i, &mut diagnostics);
                let rel = v_free + i.admittance * force - v_bow;
                assert!(force.is_finite() && state.bristle.is_finite());
                // Friction opposes the sliding, up to the bristle's stored spring.
                if matches!(
                    law,
                    FrictionLawKind::Hyperbolic | FrictionLawKind::ThermalRateState
                ) {
                    assert!(force * rel <= 1e-12, "{law:?}: f {force} rel {rel}");
                    // The static limit, at the steepest the relief gets.
                    let top = params.mu_static * (1.0 + 3.0 * params.roughness);
                    assert!(force.abs() <= normal * top + 1e-12, "{law:?}");
                }
            }
            assert_eq!(diagnostics, Diagnostics::default(), "{law:?}");
        }
    }

    #[test]
    fn stuck_string_follows_the_bow() {
        let params = FrictionParams::rosin(0.8, 0.3);
        let mut state = ContactState::default();
        let mut diagnostics = Diagnostics::default();
        let i = input(0.05, 0.2, 1.0);
        let force = solve_contact(
            FrictionLawKind::Hyperbolic,
            &params,
            &mut state,
            &i,
            &mut diagnostics,
        );
        assert!((i.v_free + i.admittance * force - i.v_bow).abs() < 1e-15);
        assert_eq!(state.sliding, 0);
    }

    // Positive work is work removed from string/bow relative motion.
    fn check_bristle_work(
        params: &FrictionParams,
        before: ContactState,
        after: ContactState,
        input: &ContactInput,
        force: f64,
        previous_load: f64,
    ) -> f64 {
        let n = input.normal_force;
        let s0 = params.bristle_stiffness;
        let rel = input.v_free + input.admittance * force - input.v_bow;
        let e0 = 0.5 * previous_load * s0 * before.bristle.powi(2);
        let e1 = 0.5 * n * s0 * after.bristle.powi(2);
        let normal_work = 0.5 * (n - previous_load) * s0 * before.bristle.powi(2);
        let work = -input.dt * force * rel;
        let mut roundoff =
            128.0 * f64::EPSILON * (work.abs() + e0 + e1 + normal_work.abs() + f64::MIN_POSITIVE);
        if n == 0.0 {
            assert_eq!(force, 0.0);
            assert_eq!(after.bristle, 0.0);
            assert!((work + normal_work - (e1 - e0)).abs() <= roundoff);
            return 0.0;
        }
        let a = n * input.admittance;
        let d = input.v_free - input.v_bow;
        let zdot = (after.bristle - before.bristle) / input.dt;
        let coefficient = s0 * after.bristle + params.bristle_damping * zdot;
        let residual = (rel - d) + a * coefficient;
        let scale = d.abs() + a * params.mu_static * (1.0 + 3.0 * params.roughness) + 1e-12;
        let residual_bound = RESIDUAL_TOLERANCE * scale
            + 32.0 * f64::EPSILON * (rel.abs() + (a * coefficient).abs() + d.abs());
        // Reconstructing the injected port velocity and residual can lose
        // ulps of the free velocity when the normal load is very small.
        roundoff += input.dt * rel.abs() / input.admittance
            * 32.0
            * f64::EPSILON
            * (rel.abs() + (a * coefficient).abs() + d.abs());
        assert!(residual.abs() <= residual_bound, "{residual} / {scale}");
        let dz = after.bristle - before.bristle;
        let plastic = rel - zdot;
        let dissipation = n
            * (0.5 * s0 * dz * dz
                + input.dt * coefficient * plastic
                + input.dt * params.bristle_damping * zdot * zdot);
        let residual_work = input.dt * rel * residual / input.admittance;
        assert!(dissipation >= -roundoff, "{dissipation}");
        assert!(
            (work + normal_work - (e1 - e0) - dissipation + residual_work).abs() <= roundoff,
            "work {work}, normal {normal_work}, storage {}, dissipation {dissipation}",
            e1 - e0
        );
        assert!(work + normal_work - (e1 - e0) >= -roundoff - residual_work.abs());
        work
    }

    #[test]
    fn yielded_bristle_analytic_counterexample_is_work_bounded() {
        let mut params = FrictionParams::rosin(0.8, 0.3);
        params.roughness = 0.0;
        let z0 = 37e-6;
        let rel: f64 = 10.0;
        let mut i = input(0.0, 0.0, 1.0);
        i.admittance = 0.5;
        let mu = params.mu_dynamic
            + (params.mu_static - params.mu_dynamic)
                / (1.0 + (rel / params.stribeck_speed).powf(1.5));
        let z1 = (z0 + i.dt * rel) / (1.0 + i.dt * rel * params.bristle_stiffness / mu);
        assert!(z0 * params.bristle_stiffness > mu);
        let old_c = params.bristle_stiffness * z1 + params.bristle_damping * (z1 - z0) / i.dt;
        let storage_change = 0.5 * params.bristle_stiffness * (z1 * z1 - z0 * z0);
        // The old yielded step generated energy even after allowing all of
        // the spring energy it released.
        assert!(i.dt * old_c * rel - storage_change < -1e-5);
        let mobility = rel / mu;
        let denominator =
            1.0 + mobility * (params.bristle_damping + i.dt * params.bristle_stiffness);
        let z1 = (z0 * (1.0 + mobility * params.bristle_damping) + i.dt * rel) / denominator;
        let c = (params.bristle_stiffness * z0
            + (i.dt * params.bristle_stiffness + params.bristle_damping) * rel)
            / denominator;
        i.v_free = rel + i.admittance * c;
        let mut state = ContactState {
            bristle: z0,
            ..ContactState::default()
        };
        let before = state;
        let mut diagnostics = Diagnostics::default();
        let force = solve_contact(
            FrictionLawKind::ElastoPlastic,
            &params,
            &mut state,
            &i,
            &mut diagnostics,
        );
        assert!((state.rel_velocity - rel).abs() < 2e-8);
        assert!((state.bristle - z1).abs() < 1e-12);
        assert!((force + c).abs() < 4e-8);
        check_bristle_work(&params, before, state, &i, force, 1.0);
        assert_eq!(diagnostics, Diagnostics::default());
        // Also solve the exact drive that caused the old analytic failure,
        // rather than only the drive chosen for the new known root.
        i.v_free = rel + i.admittance * old_c;
        state = before;
        let force = solve_contact(
            FrictionLawKind::ElastoPlastic,
            &params,
            &mut state,
            &i,
            &mut diagnostics,
        );
        check_bristle_work(&params, before, state, &i, force, 1.0);
        assert_eq!(diagnostics, Diagnostics::default());
    }

    #[test]
    fn yielded_bristle_steady_sliding_keeps_friction_plateau_without_viscous_tail() {
        for damping in [0.0, 0.3, 1.0] {
            let mut params = FrictionParams::rosin(0.8, 0.3);
            params.roughness = 0.0;
            params.bristle_damping = damping;
            for rel in [-10.0_f64, -2.0, -0.2, 0.2, 2.0, 10.0] {
                let mu = params.mu_dynamic
                    + (params.mu_static - params.mu_dynamic)
                        / (1.0 + (rel.abs() / params.stribeck_speed).powf(1.5));
                let coefficient = mu.copysign(rel);
                let mut i = input(0.0, 0.0, 1.5);
                i.v_free = rel + i.admittance * i.normal_force * coefficient;
                let mut state = ContactState {
                    bristle: coefficient / params.bristle_stiffness,
                    rel_velocity: rel,
                    ..ContactState::default()
                };
                let before = state;
                let mut diagnostics = Diagnostics::default();
                let force = solve_contact(
                    FrictionLawKind::ElastoPlastic,
                    &params,
                    &mut state,
                    &i,
                    &mut diagnostics,
                );
                let force_error = 4.0
                    * RESIDUAL_TOLERANCE
                    * (i.v_free.abs() + i.admittance * i.normal_force * params.mu_static)
                    / i.admittance;
                assert!((force + i.normal_force * coefficient).abs() <= force_error);
                assert!((state.bristle - before.bristle).abs() < 1e-12);
                check_bristle_work(&params, before, state, &i, force, i.normal_force);
                assert_eq!(diagnostics, Diagnostics::default());
            }
        }
    }

    #[test]
    fn reachable_bristle_reversal_load_lift_and_reengagement_keep_work_account() {
        for law in [
            FrictionLawKind::ElastoPlastic,
            FrictionLawKind::ElastoPlasticThermal,
        ] {
            for roughness in [0.0, 0.07] {
                let mut params = FrictionParams::rosin(0.8, 0.3);
                params.roughness = roughness;
                let mut state = ContactState::default();
                let mut diagnostics = Diagnostics::default();
                let mut previous_load = 0.0;
                let mut returned_energy = false;
                // Reach storage from rest before reversal, load changes,
                // lift, and re-engagement; no injected initial bristle.
                for (velocity, normal, steps) in [
                    (0.04, 1.0, 32),
                    (-0.01, 1.0, 4),
                    (10.0, 0.15, 32),
                    (0.3, 3.0, 32),
                    (-10.0, 0.4, 32),
                    (0.0, 0.0, 8),
                    (-0.2, 1.2, 32),
                    (0.2, 0.05, 32),
                ] {
                    for _ in 0..steps {
                        let i = input(velocity, 0.0, normal);
                        let before = state;
                        let force = solve_contact(law, &params, &mut state, &i, &mut diagnostics);
                        let work =
                            check_bristle_work(&params, before, state, &i, force, previous_load);
                        returned_energy |= work < 0.0;
                        previous_load = normal;
                        assert!(state.heat.iter().all(|t| t.is_finite() && *t >= 0.0));
                    }
                }
                assert!(
                    returned_energy,
                    "elastic reversal must be allowed to return energy"
                );
                assert!(state.bristle != 0.0);
                assert_eq!(diagnostics, Diagnostics::default(), "{law:?}");
            }
        }
    }

    #[test]
    fn bristle_work_and_residual_cover_small_and_large_steps() {
        for rate in [8_000.0, 48_000.0, 192_000.0, 768_000.0] {
            for damping in [0.0, 0.3] {
                let mut params = FrictionParams::rosin(0.8, 0.3);
                params.bristle_damping = damping;
                params.roughness = 0.0;
                for z0 in [-37e-6, 0.0, 37e-6] {
                    for velocity in [-10.0, -0.01, 0.0, 0.01, 10.0] {
                        for normal in [1e-6, 0.1, 3.0] {
                            let mut i = input(velocity, 0.0, normal);
                            i.dt = 1.0 / rate;
                            let mut state = ContactState {
                                bristle: z0,
                                ..ContactState::default()
                            };
                            let before = state;
                            let mut diagnostics = Diagnostics::default();
                            let force = solve_contact(
                                FrictionLawKind::ElastoPlastic,
                                &params,
                                &mut state,
                                &i,
                                &mut diagnostics,
                            );
                            check_bristle_work(&params, before, state, &i, force, normal);
                            assert_eq!(diagnostics, Diagnostics::default());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bow_settles_on_the_commanded_force_and_bounces_when_loose() {
        let params = BowStickParams::violin();
        let dt = 1.0 / 192_000.0;
        let mut bow = BowStickDynamics::resting(&params, 0.5, -0.05);
        let mut force = 0.0;
        for _ in 0..(0.1 / dt) as usize {
            force = bow.step(&params, 0.5, 0.6, 1.0, false, None, dt);
        }
        assert!((force - 0.6).abs() < 0.01, "{force}");
        let rate = params.bounce_hz(0.6);
        assert!((9.0..=18.0).contains(&rate), "{rate}");
        // Thrown at the string with a loose hand, it leaves it again.
        let mut bow = BowStickDynamics {
            position: -0.004,
            velocity: 0.6,
            ..BowStickDynamics::default()
        };
        let (mut touched, mut left) = (false, false);
        for _ in 0..(0.2 / dt) as usize {
            let force = bow.step(&params, 0.6, 0.0, 0.0, false, None, dt);
            touched |= force > 0.0;
            left |= touched && force == 0.0 && bow.velocity < 0.0;
        }
        assert!(touched && left);
    }

    #[test]
    fn ribbon_shares_keep_the_load() {
        for sites in 1..=3 {
            for tilt in [0.0, 0.3, 1.0] {
                let shares = ribbon_shares(sites, tilt);
                assert!((shares.iter().sum::<f64>() - 1.0).abs() < 1e-12);
            }
        }
        assert!(ribbon_shares(3, 1.0)[2] > 0.9);
    }
}
