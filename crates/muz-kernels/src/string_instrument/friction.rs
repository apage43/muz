//! The bow: four friction laws behind one contact solver, the rosin's
//! micro-roughness, and the bouncing stick.
//!
//! A contact site sees the string as `v = v_free + k f`: `v_free` is the
//! surface velocity the string would have without the bow, `f` the friction
//! force on the string and `k` the string's point admittance (transverse plus
//! torsional). The law gives `f` from the sliding velocity `v - v_bow`, the
//! normal force and its own state. Every law is dissipative: the force never
//! pushes the string the way it is already sliding.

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
    /// Bristle damping per unit normal load, s/m.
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
    /// Sliding velocity of the previous sample, m/s.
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
    /// Point admittance of the string at the site, m/(N s).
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
const BRACKET_CAP: usize = 8;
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
/// advances the site's state. The string then moves at
/// `v_free + admittance * force`.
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
        FrictionLawKind::ElastoPlastic => bristle(params, state, input, d, a, mu_s, mu_d, diagnostics),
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
        state.heat[layer] =
            (state.heat[layer] + input.dt * params.heat_gain[layer] * power) / (1.0 + input.dt * rate);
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

/// The elasto-plastic bristle. Friction coefficient `s0 z + s1 dz/dt`, with
/// the deflection `z` following the sliding elastically until it nears its
/// steady value and yields. Returns the sliding velocity.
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
    let (inv_speed, inv_dt) = (1.0 / params.stribeck_speed, 1.0 / dt);
    let (lift, reach_z0) = (mu_top - mu_d, z0.abs());
    // Deflection after one implicit step at sliding velocity `rel`. The
    // steady deflection is `level / (s0 fall)`; nothing here divides by it
    // until the bristle is known to be yielding.
    let deflect = |rel: f64| -> f64 {
        let free = z0 + dt * rel;
        if z0 * rel <= 0.0 {
            return free;
        }
        let x = (rel * inv_speed).abs();
        let fall = 1.0 + x * x.sqrt();
        let level = mu_d * fall + lift;
        let held = reach_z0 * s0 * fall;
        if held <= params.breakaway * level {
            return free;
        }
        let yielding = if held >= level {
            1.0
        } else {
            let t = (held - params.breakaway * level) / ((1.0 - params.breakaway) * level);
            t * t * (3.0 - 2.0 * t)
        };
        free * level / (level + dt * yielding * rel.abs() * s0 * fall)
    };
    let coefficient = |z: f64| s0 * z + s1 * (z - z0) * inv_dt;
    // The residual at `rel`, and the deflection it leaves.
    let residual = |rel: f64| {
        let z = deflect(rel);
        (rel + a * coefficient(z) - d, z)
    };
    let scale = d.abs() + a * mu_top + 1e-12;
    let tolerance = RESIDUAL_TOLERANCE * scale;

    // The residual rises with the sliding velocity, and never slower than
    // the sliding velocity itself: a root lies within the residual's own
    // size of the purely elastic answer, on the side it points to. It is
    // closed in on without ever leaving that bracket (regula falsi,
    // Illinois variant).
    let stiff = a * (s0 * dt + s1);
    let elastic = (d - a * s0 * z0) / (1.0 + stiff);
    let mut found = None;
    let (g0, z) = residual(elastic);
    if g0.abs() <= tolerance {
        found = Some((elastic, z));
    } else {
        let mut reach = g0.abs();
        let (mut low, mut high) = (elastic, elastic);
        let (mut g_low, mut g_high) = (g0, g0);
        for _ in 0..BRACKET_CAP {
            if g0 > 0.0 {
                low = elastic - reach;
                g_low = residual(low).0;
            } else {
                high = elastic + reach;
                g_high = residual(high).0;
            }
            if g_low <= 0.0 && g_high >= 0.0 {
                break;
            }
            reach = 4.0 * reach + scale;
        }
        if g_low <= 0.0 && g_high >= 0.0 {
            let mut side = 0;
            for _ in 0..SOLVE_CAP {
                let x = if g_high != g_low {
                    (low * g_high - high * g_low) / (g_high - g_low)
                } else {
                    0.5 * (low + high)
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

    /// Rate at which the bow bounces on a string at `bow_point`, Hz.
    pub fn bounce_hz(&self, bow_point: f64) -> f64 {
        let (hair, mass) = self.at(bow_point);
        let series = hair * self.stick_stiffness / (hair + self.stick_stiffness);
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
    /// Returns the normal force on the string, never negative.
    pub fn step(
        &mut self,
        params: &BowStickParams,
        bow_point: f64,
        arm_force: f64,
        grip: f64,
        hard: bool,
        dt: f64,
    ) -> f64 {
        let (mut hair, mass) = params.at(bow_point);
        if hard {
            hair *= 20.0;
        }
        let series = hair * params.stick_stiffness / (hair + params.stick_stiffness);
        let hand = grip.max(0.0) * params.grip_stiffness;
        let hair_damping = 0.1 * (hair * mass).sqrt();
        let hand_damping = 2.0 * (0.12 + 0.88 * grip.clamp(0.0, 1.0)) * ((series + hand) * mass).sqrt();
        let stick_damping = 0.06 * (params.stick_stiffness * params.stick_mass).sqrt();

        let squeeze = self.position - self.flex;
        let closing = self.velocity - self.flex_velocity;
        let normal = if squeeze > 0.0 {
            (hair * squeeze + hair_damping * closing).max(0.0)
        } else {
            0.0
        };
        // The hand aims where the commanded force would hold the bow still.
        let target = arm_force / series;
        let push = arm_force.max(0.0) + hand * (target - self.position) - hand_damping * self.velocity;
        self.velocity += dt * (push - normal) / mass;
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
                let v_bow = if step % 3 == 0 { 0.2 } else { 0.4 * rng.bipolar() };
                let normal = 3.0 * rng.unit() * rng.unit();
                let i = input(v_free, v_bow, normal);
                let force = solve_contact(law, &params, &mut state, &i, &mut diagnostics);
                let rel = v_free + i.admittance * force - v_bow;
                assert!(force.is_finite() && state.bristle.is_finite());
                // Friction opposes the sliding, up to the bristle's stored spring.
                if matches!(law, FrictionLawKind::Hyperbolic | FrictionLawKind::ThermalRateState) {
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

    #[test]
    fn bow_settles_on_the_commanded_force_and_bounces_when_loose() {
        let params = BowStickParams::violin();
        let dt = 1.0 / 192_000.0;
        let mut bow = BowStickDynamics::resting(&params, 0.5, -0.05);
        let mut force = 0.0;
        for _ in 0..(0.1 / dt) as usize {
            force = bow.step(&params, 0.5, 0.6, 1.0, false, dt);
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
            let force = bow.step(&params, 0.6, 0.0, 0.0, false, dt);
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
