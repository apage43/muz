//! Where a bowed note speaks.
//!
//! For a string, a sounding length and a bow position there is a wedge of
//! bow forces inside which the string keeps one slip per period (Schelleng),
//! and for a bow force a band of bow accelerations from which the first
//! periods are already regular (Guettler). The player aims inside both.

/// The playable region of one sounding string.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayabilityMap {
    /// Wave impedance of the string, kg/s.
    pub impedance: f64,
    /// First partial of the sounding length, Hz.
    pub fundamental_hz: f64,
    pub mu_static: f64,
    pub mu_dynamic: f64,
    /// Share of a wave's amplitude one round trip loses at the fundamental.
    pub round_trip_loss: f64,
}

/// Where the edges of the force wedge of this model sit against
/// Schelleng's: fitted to scans over force and dynamic on three octaves of
/// each family, open strings and stopped notes. The string lets go once per
/// period up to a little over half of Schelleng's largest force. At the
/// light end it needs what his smallest force would be on a string that
/// lost `FITTED_LOSS_FLOOR` more of its amplitude each round trip than it
/// does: an open string needs several times his smallest force before its
/// sticking is clean of secondary slips, and a stopped one, which loses far
/// more to the finger, hardly more than his.
const FITTED_MAX_SHARE: f64 = 0.55;
const FITTED_LOSS_FLOOR: f64 = 0.04;

impl PlayabilityMap {
    fn grip(&self) -> f64 {
        self.mu_static - self.mu_dynamic
    }

    /// Schelleng's largest bow force, N: what the friction levels and the
    /// string's impedance alone allow. `beta` is the bow's distance from
    /// the bridge over the sounding length.
    pub fn schelleng_max_force(&self, beta: f64, speed: f64) -> f64 {
        2.0 * self.impedance * speed.abs() / (beta * self.grip())
    }

    /// Schelleng's smallest bow force, N: what the string's loss alone
    /// asks for.
    pub fn schelleng_min_force(&self, beta: f64, speed: f64) -> f64 {
        self.impedance * speed.abs() * self.round_trip_loss / (4.0 * beta * beta * self.grip())
    }

    /// Largest bow force that still lets the string go once per period, N.
    pub fn max_force(&self, beta: f64, speed: f64) -> f64 {
        FITTED_MAX_SHARE * self.schelleng_max_force(beta, speed)
    }

    /// Smallest bow force that holds the string through the sticking part
    /// of the period, N.
    pub fn min_force(&self, beta: f64, speed: f64) -> f64 {
        self.schelleng_min_force(beta, speed) * (self.round_trip_loss + FITTED_LOSS_FLOOR)
            / self.round_trip_loss
    }

    /// Bow force at `depth` of the way from the smallest to the largest, on
    /// the logarithmic scale the wedge is straight on.
    pub fn force(&self, beta: f64, speed: f64, depth: f64) -> f64 {
        let (low, high) = (self.min_force(beta, speed), self.max_force(beta, speed));
        // Next to the bridge the wedge closes; its tip is all there is.
        let low = low.min(high);
        low * (high / low).powf(depth.clamp(0.0, 1.0))
    }

    /// Bow acceleration from rest under `force` after which the first slip
    /// comes about `periods` periods in and the next ones follow at one per
    /// period, m/s^2.
    pub fn attack_acceleration(&self, beta: f64, force: f64, periods: f64) -> f64 {
        // The string under the bow is stuck until the hair's pull reaches
        // the static limit; a slip then launches a step of
        // `grip force / 2Z`, which matches the bow one period later when the
        // bow has reached `beta` times it.
        let kappa = (2.0 * self.mu_static / (self.grip() * periods.max(0.25))).powi(2);
        kappa * force * beta * self.grip() * self.grip() * self.fundamental_hz
            / (4.0 * self.impedance * self.mu_static)
    }

    /// The acceleration band around [`Self::attack_acceleration`] from which
    /// an attack comes out regular: lowest and highest, m/s^2.
    pub fn attack_band(&self, beta: f64, force: f64) -> (f64, f64) {
        (
            self.attack_acceleration(beta, force, 4.0),
            self.attack_acceleration(beta, force, 1.0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wedge_closes_toward_the_bridge_and_opens_with_speed() {
        let map = PlayabilityMap {
            impedance: 0.67,
            fundamental_hz: 146.83,
            mu_static: 0.8,
            mu_dynamic: 0.3,
            round_trip_loss: 0.01,
        };
        let wide = map.max_force(0.1, 0.2) / map.min_force(0.1, 0.2);
        let narrow = map.max_force(0.03, 0.2) / map.min_force(0.03, 0.2);
        assert!(wide > narrow && narrow > 1.0, "{wide} {narrow}");
        assert!((map.max_force(0.1, 0.4) / map.max_force(0.1, 0.2) - 2.0).abs() < 1e-12);
        let mid = map.force(0.1, 0.2, 0.5);
        assert!(map.min_force(0.1, 0.2) < mid && mid < map.max_force(0.1, 0.2));
        let (slow, fast) = map.attack_band(0.1, 1.0);
        assert!(slow < fast && slow > 0.0);
    }
}
