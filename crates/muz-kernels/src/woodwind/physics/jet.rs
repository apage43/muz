//! Jet-drive flute mouth. The travelling quantity is transverse jet
//! displacement, not the reflected bore wave. The two edges of the labium
//! sample different launch times; their difference is a spatially averaged
//! time derivative of the intercepted volume flux (a dipole source).

use core::f64::consts::{FRAC_PI_2, TAU};

state! {
    pub(in crate::woodwind) struct Jet {
        // A single-pass transport line, including its write position.
        history: [[f32; 32]; 32],
        head: u32,
    }
}

pub(super) struct Transit {
    delay: f64,
    pub(super) tuning: f64,
}

impl Transit {
    pub(super) fn new(rate: f64, hz: f64, pressure: f64, lip: f64, loss: f64) -> Self {
        // The player shortens the lip-to-edge path in the high register.
        // At reference supply, convection at 0.4 U takes about 1/4 period.
        // Actual jet speed follows sqrt(2 Δp / ρ), independently of bore loss.
        let distance = (0.011 * (300.0 / hz).sqrt()).clamp(0.003, 0.014);
        let reference_speed = 4.0 * hz * distance / 0.4;
        let supply = pressure * (0.84 + 0.33 * pressure) / (pressure + 0.015);
        let speed = reference_speed * supply.sqrt();
        let path = distance * (1.05 - 0.10 * lip);
        // A stalled jet carries no source. Limit the memory horizon at very
        // low speeds; even the leading tap must address a previous sample.
        let delay = (rate * path / (0.4 * speed).max(1.0)).clamp(1.4, 816.0);
        let phase = FRAC_PI_2 - TAU * hz * delay / rate;
        // At lock the real part of the jet admittance balances the losses.
        // Its quadrature part shifts the pole by loss * tan(phase).
        let tuning = 1.0 - 0.85 * loss * phase.clamp(-0.6, 0.6).tan();
        Self { delay, tuning }
    }
}

impl Jet {
    fn at(&self, delay: f64) -> f64 {
        let n = delay as usize;
        let frac = delay - n as f64;
        let i = (self.head as usize).wrapping_sub(n) & 1023;
        let line = self.history.as_flattened();
        let a = line[i] as f64;
        let b = line[i.wrapping_sub(1) & 1023] as f64;
        a + frac * (b - a)
    }

    pub(super) fn pressure(
        &mut self,
        transit: Transit,
        velocity: f64,
        supply: f64,
        lip: f64,
        turbulence: f64,
    ) -> f64 {
        // Keep the lip jet narrow at piano: its small-signal slope must
        // still overcome the bore loss before the edge starts saturating.
        let width = 0.008 + (0.165 - 0.055 * lip) * supply;
        let offset = 0.27 + 0.45 * lip;
        let displacement = velocity / width + offset + turbulence;
        self.history.as_flattened_mut()[self.head as usize] = displacement as f32;
        // Integrate a rounded jet profile to obtain the fraction above the
        // edge. The intercept saturates *inside* the feedback junction.
        let intercept = |d: f64| d / (1.0 + d * d).sqrt();
        let near = intercept(self.at(0.76 * transit.delay));
        let far = intercept(self.at(1.24 * transit.delay));
        self.head = (self.head + 1) & 1023;
        0.155 * supply * (near - far)
    }
}
