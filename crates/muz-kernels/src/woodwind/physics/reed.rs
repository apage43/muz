//! Inward-striking valves. Pressure and flow are in units of the closing
//! pressure and the mouthpiece characteristic admittance times that pressure.
//! The sign of the pressure drop is *not* prescribed by the player: the bore
//! can drive air back through an open reed.

use core::f64::consts::PI;

use super::Profile;

state! {
    pub(in crate::woodwind) struct Blade {
        // Displacement towards the lay, and velocity divided by resonance ω.
        // The unloaded position is zero, first contact is at one.
        x: f64,
        v: f64,
    }
}

state! {
    pub(in crate::woodwind) struct Reed {
        blades: [Blade; 2],
        staple_flow: f64,
    }
}

#[derive(Clone, Copy)]
struct Step {
    h: f64,
    inv: f64,
}

impl Step {
    fn new(h: f64, damping: f64) -> Self {
        Self {
            h,
            inv: (1.0 + h * (damping + h)).recip(),
        }
    }

    // Implicit midpoint on x'' + damping ω x' + ω² x = ω² drop.
    // Factor the unknown pressure out *before* solving the flow junction.
    fn predict(self, blade: Blade) -> (f64, f64) {
        let t = self.h * self.inv;
        (1.0 - blade.x - t * (blade.v - self.h * blade.x), t * self.h)
    }

    fn advance(self, blade: &mut Blade, drop: f64) {
        let v = (blade.v + self.h * (drop - blade.x)) * self.inv;
        blade.x += 2.0 * self.h * v;
        blade.v = 2.0 * v - blade.v;
    }
}

pub(super) struct Valve {
    top: Step,
    bottom: Option<Step>,
    closing: f64,
    mouth: f64,
    resistance: f64,
    inertance: f64,
    pub(super) tuning: f64,
}

impl Valve {
    pub(super) fn new(
        profile: &Profile,
        rate: f64,
        hz: f64,
        pressure: f64,
        lip: f64,
        coupling: f64,
        turbulence: f64,
    ) -> Self {
        let double = profile.double();
        let frequency = (profile.reed_hz * (0.82 + 0.36 * lip)).min(0.3 * rate);
        let damping = profile.damping + 0.28 * (0.5 - lip);
        let h = PI * frequency / rate;
        let top = Step::new(h, damping);
        // Each blade has half the gap, its own compliance and its own momentum.
        let bottom = double.then(|| Step::new(0.87 * h, 1.12 * damping));
        let resistance = if double { 0.115 } else { 0.0 };
        let inertance = if double { rate * 0.000_004 } else { 0.0 };

        // The lips relax as the player backs off. The operating point crosses
        // the negative-resistance threshold on the way to a true zero supply.
        let closing = 0.12 + 0.88 * pressure;
        let gamma = (0.515 + 0.18 * pressure + 0.075 * (lip - 0.5)) * pressure / (pressure + 0.012);
        let root = gamma.sqrt();
        let mouth = gamma * (1.0 + turbulence) + resistance * (1.0 - gamma) * root;

        // First-order phase calibration: the imaginary admittance of the
        // moving aperture pulls the coupled peak below the passive bore pole.
        // Use the bilinear frequency at the reed, not a fixed delay in samples.
        let r = (PI * hz / rate).tan() / h;
        let lag = |x: f64, d: f64| {
            let real = 1.0 - x * x;
            let imag = d * x;
            imag / (real * real + imag * imag)
        };
        let mut phase = lag(r, damping);
        if double {
            phase = 0.5 * (phase + lag(r / 0.87, damping * 1.12));
        }
        // Beating contact removes part of the linearized aperture response.
        let tuning = 1.0 + 0.5 * coupling * phase * root * (0.96 - 0.21 * pressure);
        Self {
            top,
            bottom,
            closing,
            mouth,
            resistance,
            inertance,
            tuning,
        }
    }

    pub(super) fn flow(self, reed: &mut Reed, incident: f64, impedance: f64) -> f64 {
        let [a, b] = &mut reed.blades;
        let (mut free, mut compliance) = self.top.predict(*a);
        if let Some(step) = self.bottom {
            let (gap, slope) = step.predict(*b);
            free = 0.5 * (free + gap);
            compliance = 0.5 * (compliance + slope);
        }

        // The bore presents p = incident + impedance * flow this same step.
        // The staple contributes R u + L du/dt (backward Euler). With
        // y = sqrt(|drop|), solve y² + Z gap(s y²) y = |source|. The root
        // lies in [0, sqrt(|source|)]; seed from the exact rigid-gap solution.
        let source = self.mouth + (self.inertance * reed.staple_flow - incident) / self.closing;
        let z = impedance + self.resistance + self.inertance;
        let s = source.signum();
        let magnitude = source.abs();
        let bound = magnitude.sqrt();
        let slope = s * compliance;
        let half_load = 0.5 * z * (free - slope * magnitude).clamp(0.0, 2.0);
        let mut y = (magnitude + half_load * half_load).sqrt() - half_load;
        for _ in 0..3 {
            let change = slope * y * y;
            let aperture = free - change;
            let gap = aperture.clamp(0.0, 2.0);
            let residual = y * (y + z * gap) - magnitude;
            if residual.abs() <= 1e-11 * (1.0 + magnitude) {
                break;
            }
            let tangent = if aperture > 0.0 && aperture < 2.0 {
                gap - 2.0 * change
            } else {
                gap
            };
            let derivative = (2.0 * y + z * tangent).max(bound);
            y = (y - residual / derivative).clamp(0.0, bound);
        }
        let drop = s * y * y;
        let flow = self.closing * s * y * (free - compliance * drop).clamp(0.0, 2.0);
        self.top.advance(a, drop);
        if let Some(step) = self.bottom {
            step.advance(b, drop);
            // Perfectly inelastic contact: project only the common closing
            // displacement and velocity. The blades can still move together
            // sideways, and come apart without a discontinuous state reset.
            let penetration = 0.5 * (a.x + b.x) - 1.0;
            if penetration > 0.0 {
                a.x -= penetration;
                b.x -= penetration;
                let relative = self.top.h * a.v + step.h * b.v;
                let impulse = relative.max(0.0) / (self.top.h * self.top.h + step.h * step.h);
                a.v -= impulse * self.top.h;
                b.v -= impulse * step.h;
            }
            reed.staple_flow = flow;
        } else if a.x > 1.0 {
            a.x = 1.0;
            a.v = a.v.min(0.0);
        }
        flow
    }
}
