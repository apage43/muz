//! Reduced acoustic network, in pressure / characteristic-impedance units.
//!
//! Each bore mode stores two energy-normalized quadratures. Free propagation
//! is a rotation and a contraction, including during a change of fingering.
//! The first open hole and the register vent draw flow from the *same modes*
//! as the mouth; their conductances are passive even at a partially open key.
//! At the mouth the read and write weights are reciprocal. With incident p,
//! modal drive w and step k, the work of a flow u is exactly
//! k u (p + k w.w u / 2). The valve solves against this midpoint pressure.
//! For a flute the dual port reads acoustic velocity and injects pressure.

mod jet;
mod reed;

use core::f64::consts::TAU;

use super::Drive;
use jet::{Jet, Transit};
use reed::{Reed, Valve};

const MODES: usize = 20;

#[derive(PartialEq)]
enum Family {
    Open,
    Cylinder,
    Cone,
}

// Reduced acoustic profiles. The two note numbers are the bottom sounding
// key and first register vent. The residual trim centres the dry low/mid/high
// register pitch errors at neutral lip after dynamic source phase correction.
// Loss sets the threshold, lattice the upper-mode losses, and the last three
// fields describe bell/hole radiation, not the internal feedback gain.
struct Profile {
    family: Family,
    bottom: u32,
    vent_note: u32,
    reed_hz: f64,
    damping: f64,
    trim: f64,
    loss: f64,
    lattice: f64,
    formant: f64,
    prominence: f64,
    radiation_hz: f64,
    gain: f64,
}

impl Profile {
    fn double(&self) -> bool {
        self.family == Family::Cone
    }
}

const PROFILES: [Profile; 5] = [
    // Open flute
    Profile {
        family: Family::Open,
        bottom: 60,
        vent_note: 72,
        reed_hz: 0.0,
        damping: 0.0,
        trim: 1.0,
        loss: 0.071,
        lattice: 2850.0,
        formant: 2650.0,
        prominence: 0.28,
        radiation_hz: 365.0,
        gain: 0.40,
    },
    // Oboe
    Profile {
        family: Family::Cone,
        bottom: 58,
        vent_note: 75,
        reed_hz: 5150.0,
        damping: 1.06,
        trim: 0.99745,
        loss: 0.055,
        lattice: 3200.0,
        formant: 1450.0,
        prominence: 1.65,
        radiation_hz: 390.0,
        gain: 0.43,
    },
    // Clarinet
    Profile {
        family: Family::Cylinder,
        bottom: 50,
        vent_note: 69,
        reed_hz: 3450.0,
        damping: 1.20,
        trim: 0.9987,
        loss: 0.062,
        lattice: 2050.0,
        formant: 1800.0,
        prominence: 0.68,
        radiation_hz: 205.0,
        gain: 0.50,
    },
    // Bass clarinet
    Profile {
        family: Family::Cylinder,
        bottom: 38,
        vent_note: 57,
        reed_hz: 2280.0,
        damping: 1.28,
        trim: 0.9996,
        loss: 0.064,
        lattice: 1360.0,
        formant: 1120.0,
        prominence: 0.80,
        radiation_hz: 105.0,
        gain: 0.52,
    },
    // Bassoon
    Profile {
        family: Family::Cone,
        bottom: 34,
        vent_note: 53,
        reed_hz: 2090.0,
        damping: 1.11,
        trim: 0.9970,
        loss: 0.058,
        lattice: 1540.0,
        formant: 520.0,
        prominence: 1.15,
        radiation_hz: 116.0,
        gain: 0.48,
    },
];

state! {
    pub(super) struct Keys {
        fingering: u32,
        hole_target: f64,
        vent_target: f64,
        hole: f64,
        vent: f64,
    }
}

impl Keys {
    fn move_to(&mut self, d: &Drive, p: &Profile, rate: f64) {
        let note = d.midi.round() as u32;
        let fingering = 1 + (d.profile << 8) + note;
        if self.fingering != fingering {
            // Equivalent first-open-hole chart, not a map of literal pads.
            // The cylindrical tube overblows a twelfth; the open and conical
            // tubes an octave. Bends do not operate the register mechanism.
            let interval = if p.family == Family::Cylinder { 19 } else { 12 };
            let mut key = note.saturating_sub(p.bottom);
            self.vent_target = if note >= p.vent_note {
                key = key.saturating_sub(interval);
                if key >= interval {
                    key -= interval;
                }
                1.0
            } else {
                0.0
            };
            let length = (-(key as f64) / 12.0).exp2();
            self.hole_target = if key == 0 {
                0.0
            } else {
                (0.32 + 0.94 * (1.0 - length)).min(1.0)
            };
            if self.fingering == 0 {
                self.hole = self.hole_target;
                self.vent = self.vent_target;
            }
            self.fingering = fingering;
        }
        // A light register pad travels faster than a stack of main keys.
        self.hole += (self.hole_target - self.hole) / (1.0 + 0.0026 * rate);
        self.vent += (self.vent_target - self.vent) / (1.0 + 0.0014 * rate);
    }
}

state! {
    pub(super) struct Mode {
        a: f64,
        b: f64,
    }
}

impl Mode {
    fn propagate(&mut self, (s, c): (f64, f64), loss: f64) {
        let g = (1.0 + loss).recip();
        *self = Self {
            a: g * (c * self.a + s * self.b),
            b: g * (c * self.b - s * self.a),
        };
    }

    fn pressure(&mut self, flute: bool) -> &mut f64 {
        if flute { &mut self.b } else { &mut self.a }
    }
}

#[derive(Clone, Copy, Default)]
struct Ports {
    mouth: f64,
    hole: f64,
    vent: f64,
}

// Backward-Euler shunt: Δp = -w g (w.p) / (1 + g w.w). Only the projection
// parallel to w changes, by a factor in (0, 1]. Return the loaded pressure
// so the same physical outflow can be used for the radiation path.
fn shunt(
    modes: &mut [Mode; MODES + 1],
    ports: &[Ports; MODES + 1],
    flute: bool,
    weight: impl Fn(&Ports) -> f64,
    conductance: f64,
) -> f64 {
    let mut pressure = 0.0;
    let mut norm = 0.0;
    for (m, w) in modes.iter_mut().zip(ports) {
        let a = weight(w);
        pressure += a * *m.pressure(flute);
        norm += a * a;
    }
    let loaded = pressure / (1.0 + conductance * norm);
    let flow = conductance * loaded;
    for (m, w) in modes.iter_mut().zip(ports) {
        *m.pressure(flute) -= weight(w) * flow;
    }
    loaded
}

// Add two angles using their (sin, cos) pairs. Only harmonic increments
// are shared; no free-running phase is stored or used as an excitation.
fn advance((s, c): (f64, f64), (v, u): (f64, f64)) -> (f64, f64) {
    (s * u + c * v, c * u - s * v)
}

state! {
    pub(super) struct Bore {
        rate: f64,
        keys: Keys,
        modes: [Mode; MODES + 1],
        reed: Reed,
        jet: Jet,
        air_fast: f64,
        air_slow: f64,
        radiation_dc: f64,
        mouth_dc: f64,
    }
}

impl Bore {
    pub(super) fn new(rate: u32) -> Self {
        Self {
            rate: rate as f64,
            ..Self::default()
        }
    }

    pub(super) fn reset(&mut self, rate: u32) {
        *self = Self::new(rate);
    }

    pub(super) fn tick(&mut self, d: Drive) -> f32 {
        let profile = &PROFILES[d.profile as usize];
        let flute = profile.family == Family::Open;
        let cylinder = profile.family == Family::Cylinder;
        let rate = self.rate;
        let hz = (d.frequency as f64).clamp(20.0, 0.20 * rate);
        let supply = d.pressure as f64;
        let lip = d.embouchure as f64;
        let air = d.air as f64;
        let tongue = d.tongue as f64;
        let warmth = d.warmth as f64;
        self.keys.move_to(&d, profile, rate);
        let Keys {
            hole,
            vent,
            hole_target,
            ..
        } = self.keys;
        let movement = hole_target - hole;

        let pole = |cutoff: f64| TAU * cutoff / (rate + TAU * cutoff);
        self.air_fast += pole(7700.0) * (d.noise as f64 - self.air_fast);
        self.air_slow += pole(0.48 * profile.lattice) * (self.air_fast - self.air_slow);
        let eddies = self.air_fast - self.air_slow;
        // Normalized modal admittance. Wider low-note coupling keeps attack
        // and extinction times in seconds, rather than a fixed cycle count.
        let coupling = (0.058 + 53.0 / hz).clamp(0.09, 0.65);
        let step = TAU * hz / rate * coupling;
        let loss = profile.loss + 0.01 * (0.5 - lip) + 0.12 * (1.0 - 18.0 * supply).max(0.0);
        let jet = flute.then(|| Transit::new(rate, hz, supply, lip, coupling * loss));
        let valve = (!flute).then(|| {
            let turbulence = eddies * (0.009 + 0.11 * air + 0.16 * tongue);
            Valve::new(profile, rate, hz, supply, lip, coupling, turbulence)
        });
        let tuning = match (&jet, &valve) {
            (Some(j), _) => j.tuning,
            (_, Some(v)) => v.tuning,
            _ => unreachable!(),
        };
        // Moving keys modulate the open-end correction. The player supplies
        // concert pitch including any intentional glide, bend or vibrato.
        let theta = TAU * hz / rate * tuning * profile.trim * (1.0 - 0.022 * movement);
        let angle = theta.sin_cos();
        let increment = if cylinder {
            advance(angle, angle)
        } else {
            angle
        };
        let mut phase = angle;
        let hole_angle = (0.063 + 0.072 * hole).sin_cos();
        let hole_step = if cylinder {
            advance(hole_angle, hole_angle)
        } else {
            hole_angle
        };
        let mut location = hole_angle;
        let mut ports = [Ports::default(); MODES + 1];

        // Keep the lower, unvented resonance as a real additional mode. Its
        // pressure is large at the vent, unlike the selected standing wave.
        let register = if cylinder { 3.0 } else { 2.0 };
        self.modes[0].propagate(
            (theta / register).sin_cos(),
            step * (loss + 0.22 * (1.0 - vent)),
        );
        ports[0] = Ports {
            mouth: 0.83 * vent,
            hole: 0.09 * hole,
            vent: 1.0,
        };
        let mut bell = 0.36
            * vent
            * if flute {
                self.modes[0].a
            } else {
                self.modes[0].b
            };
        let formant = if d.formant > 0.0 {
            d.formant as f64
        } else {
            profile.formant
        };
        let bandwidth = formant * if profile.double() { 0.27 } else { 0.42 };
        let prominence = profile.prominence * (0.72 + 0.56 * warmth);
        let lattice = profile.lattice * (0.76 + 0.58 * lip - 0.17 * warmth + 0.12 * hole);
        let mut bell_sign = 1.0;
        for (i, (m, port)) in self.modes[1..].iter_mut().zip(&mut ports[1..]).enumerate() {
            let k = 1.0 + (if cylinder { 2 * i } else { i }) as f64;
            let freq = k * hz;
            let band = ((0.45 - freq / rate) * 10.0).clamp(0.0, 1.0);
            let ratio = freq / lattice;
            // Wall and open-hole radiation losses rise with mode number and
            // frequency. Above the lattice cutoff outgoing energy dominates.
            let spread = if i == 0 {
                0.0
            } else {
                (0.017 + 0.009 * (1.0 - lip)) * (k - 1.0) + 0.060 * ratio * ratio
            };
            m.propagate(phase, step * (loss + spread) + (1.0 - band) * 0.1);
            let participation = if i == 0 {
                1.0
            } else {
                (0.70 + 0.11 * (lip - 0.5)) / (1.0 + 0.080 * (k - 2.0))
            };
            let end = if cylinder {
                bell_sign
            } else {
                bell_sign + vent * (1.0 - bell_sign)
            };
            *port = Ports {
                mouth: participation * band,
                hole: end * location.0 * band,
                // Small offset from the pressure node of the upper register.
                vent: bell_sign * (0.018 * k).min(0.55) * band,
            };
            let detune = (freq - formant) / bandwidth;
            let peak = prominence / (1.0 + detune * detune);
            let radiation = 1.0 + if i == 0 { 0.18 * peak } else { peak };
            bell += end * band * radiation * if flute { m.a } else { m.b };
            bell_sign = -bell_sign;
            phase = advance(phase, increment);
            location = advance(location, hole_step);
        }

        let hole_pressure = shunt(
            &mut self.modes,
            &ports,
            flute,
            |w| w.hole,
            step * 0.15 * hole,
        );
        let vent_pressure = shunt(
            &mut self.modes,
            &ports,
            flute,
            |w| w.vent,
            step * 0.65 * vent,
        );
        let mut incident = 0.0;
        let mut norm = 0.0;
        for (m, w) in self.modes.iter().zip(&ports) {
            incident += w.mouth * m.a;
            norm += w.mouth * w.mouth;
        }
        let source = if let Some(transit) = jet {
            let turbulence = eddies * (0.038 + 0.44 * air + 0.8 * tongue);
            self.jet
                .pressure(transit, incident, supply, lip, turbulence)
        } else {
            valve
                .unwrap()
                .flow(&mut self.reed, incident, 0.5 * step * norm)
        };
        let key = d.key as f64;
        for (m, w) in self.modes.iter_mut().zip(&ports) {
            m.a += step * w.mouth * source;
            *m.pressure(flute) += step * 0.08 * w.hole * key;
        }

        // Distinct projections for bell velocity, key-shunt flow and mouth.
        // Finite-aperture radiation tends to a differentiator at low frequency.
        let outlet =
            (1.0 - 0.25 * hole) * bell + 1.2 * hole * hole_pressure + 0.12 * vent * vent_pressure;
        self.radiation_dc += pole(profile.radiation_hz) * (outlet - self.radiation_dc);
        self.mouth_dc += pole(0.63 * profile.lattice) * (source - self.mouth_dc);
        let mouth = (source - self.mouth_dc) * if flute { 0.25 } else { 0.13 };
        let hiss = if flute {
            supply * 0.19
        } else {
            source.abs() * 0.14
        };
        let breath = eddies * (air * hiss + 0.07 * tongue * supply);
        (profile.gain * (outlet - self.radiation_dc + mouth + breath + 0.009 * key)) as f32
    }
}
