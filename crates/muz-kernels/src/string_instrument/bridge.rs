//! The bridge: where every string meets the modes of the body.
//!
//! The bridge is one point moving in the plane across the strings. Each
//! string pulls on it through its notch, turned to that string's bowing
//! plane; the body answers through a sum of modes, each a rank-one, positive
//! semidefinite term of the admittance matrix; a mute is a mass on the same
//! point. All of it is solved together at every sample by the implicit
//! midpoint rule, which keeps an exact energy for every mode, spring and
//! mass, so the bridge is passive by construction and the strings feed each
//! other only what the body really passes on.
//!
//! One point stands for every notch, yet two notches do not share the whole
//! of the bridge's motion: each string meets the point through a lossless
//! lever, whole for a string the player is on and shorter
//! ([`CoupledBridge::set_coupling`]) for one that only listens. A lever
//! hands on exactly the power it takes, so the bridge is as passive with
//! them as without.
//!
//! The strings' own losses live here too, as small lossy pads in series with
//! each string end: a conductance for the loss every partial shares and a
//! spring with a dashpot for the loss that grows with frequency squared.

use std::f64::consts::TAU;

use rustfft::num_complex::Complex64;

use super::calibration::{BridgeModeSpec, StringSpec};

#[derive(Clone, Copy, Debug)]
struct Mode {
    /// Shape at the string notches: the residue matrix is `n n'`.
    n: [f64; 2],
    stiffness: f64,
    damping: f64,
    /// Midpoint velocity per unit force along the shape.
    gain: f64,
    inv_den: f64,
    /// `dt stiffness / 2` over the denominator: what a unit of stretch
    /// takes off the midpoint velocity.
    pull: f64,
    /// Radiation of each channel per unit velocity and per unit
    /// displacement of the mode.
    radiate_v: [f64; 2],
    radiate_x: [f64; 2],
}

#[derive(Clone, Copy, Debug)]
struct Port {
    z: f64,
    inv_z: f64,
    cos: f64,
    sin: f64,
    /// At the open length.
    conductance: f64,
    pad_stiffness: f64,
    pad_resistance: f64,
    // For the length now sounding.
    alpha: f64,
    loaded: f64,
    inv_held: f64,
    root: f64,
    /// What a unit of the pad's spring state presses with: `loaded root /
    /// held`.
    spring: f64,
    /// `root dt / held`.
    creep: f64,
    /// The lever between the string and the bridge: the share of the
    /// bridge's motion the string end follows, and of the string's pull the
    /// bridge feels.
    coupling: f64,
}

impl Port {
    fn set_alpha(&mut self, alpha: f64, dt: f64) {
        // A string's own loss per second does not depend on its length, so
        // what its end must absorb per reflection grows with the length.
        self.alpha = alpha;
        let stiffness = self.pad_stiffness / alpha;
        let held = self.pad_resistance / alpha + 0.5 * stiffness * dt;
        self.inv_held = 1.0 / held;
        self.root = stiffness.sqrt();
        self.loaded = 1.0 / (1.0 / self.z + self.conductance * alpha + self.inv_held);
        self.spring = self.loaded * self.root * self.inv_held;
        self.creep = self.root * dt * self.inv_held;
    }
}

/// Two modes side by side, as [`CoupledBridge::step`] takes them.
#[derive(Clone, Copy, Debug, Default)]
struct ModePair {
    n_h: [f64; 2],
    n_v: [f64; 2],
    gain: [f64; 2],
    inv_den: [f64; 2],
    pull: [f64; 2],
    radiate_v: [[f64; 2]; 2],
    radiate_x: [[f64; 2]; 2],
}

// Of two modes side by side.
state! {
    pub(crate) struct ModeState {
        momentum: [f64; 2],
        stretch: [f64; 2],
    }
}

opaque_debug!(ModeState);

/// What the bridge gives the body in one sample.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BridgeOutput {
    /// What the modes in the string loop radiate, left and right.
    pub radiated: [f64; 2],
    /// Force on the bridge feet behind the mute, N.
    pub foot_force: [f64; 2],
}

/// The bridge with the body modes that load the strings.
#[derive(Clone, Debug)]
pub struct CoupledBridge {
    dt: f64,
    modes: Vec<Mode>,
    /// `modes` again, two by two; an odd one out is paired with a mode that
    /// never moves.
    pairs: Vec<ModePair>,
    ports: Vec<Port>,
    /// `sum gain n n'`: hh, hv, vv.
    gain: [f64; 3],
    loaded_total: f64,
    /// Inverse of `1 + G load` for the strings and the mute now on the
    /// bridge: hh, hv, vv.
    solve: [f64; 3],
    mute_kg: f64,
    /// Resonant frequency of the compliant mute clip, Hz (scaled to the
    /// family's Bridge Hill).
    mute_hz: f64,
    /// Family-calibrated reference mute mass, kg, for smooth waist-clamping
    /// radiation isolation.
    mute_ref_kg: f64,
    mute_stiffness: f64,
    mute_dc: f64,
    mute_inv_delta: f64,
    mute_load: f64,
    /// Passive viscoelastic damping of the mute clip on the bridge waist, N s/m.
    mute_waist_damp: f64,
    /// Bridge-to-soundboard radiation transmissibility under mute clamping (1.0 unmuted).
    mute_transmission: f64,
    mode_state: Vec<ModeState>,
    /// Spring of each string's pad, along and across its bowing plane, as
    /// the square root of twice its energy.
    pad_state: Vec<[f64; 2]>,
    mute_momentum: [f64; 2],
    /// Relative compression of the compliant mute clip, m.
    mute_stretch: [f64; 2],
    /// Share of its length each string sounds over.
    sounding: Vec<f64>,
    /// The lever each string meets the bridge through.
    coupling: Vec<f64>,
    /// The lever of a string nobody plays, as the string being tuned or
    /// fingered counts its neighbours.
    listening: f64,
}

payload!(
    CoupledBridge,
    mode_state,
    pad_state,
    mute_momentum,
    mute_stretch,
    sounding,
    coupling
);

/// Ratio of the compliant mute-clip resonance frequency to the body's Bridge Hill.
const MUTE_CLIP_RATIO: f64 = 1.75;
/// Viscous damping ratio of the rubber/ebony mute clip.
const MUTE_CLIP_ZETA: f64 = 0.65;
/// Viscoelastic bridge-waist damping share (relative to `omega_m * mute_kg`).
const MUTE_WAIST_DAMP_SHARE: f64 = 0.12;
/// Bridge-waist radiation isolation coefficient at nominal family mute mass.
const MUTE_WAIST_ISOLATION: f64 = 0.45;

/// Resistance of a string's loss pad over its wave impedance: what the end
/// of the open string looks like far above the audio band.
const PAD_RESISTANCE: f64 = 2.0;
/// Most strings and most modes one bridge carries.
const MAX_PORTS: usize = 8;
const MAX_MODES: usize = 16;

impl CoupledBridge {
    /// The bridge of `modes` carrying `strings` at their `notch_angles`, in
    /// a loop running at `rate` Hz.
    pub fn new(
        modes: &[BridgeModeSpec],
        strings: &[StringSpec],
        notch_angles: &[f64],
        rate: f64,
    ) -> Self {
        let dt = 1.0 / rate;
        assert!(modes.len() <= MAX_MODES && strings.len() <= MAX_PORTS);
        let hill_hz = modes
            .iter()
            .max_by(|a, b| a.residue_total().total_cmp(&b.residue_total()))
            .map_or(2000.0, |m| m.freq_hz);
        let mute_hz = (MUTE_CLIP_RATIO * hill_hz).clamp(600.0, 0.25 * rate);
        let mute_ref_kg = (0.0085 * (1200.0 / hill_hz.max(300.0)).powf(1.8)).clamp(0.0015, 0.018);
        let mut gain = [0.0; 3];
        let modes: Vec<Mode> = modes
            .iter()
            .map(|m| {
                // Warped so that the discrete mode rings where the table says.
                let w = 2.0 / dt * (0.5 * TAU * m.freq_hz * dt).tan();
                let (stiffness, damping) = (w * w, w / m.q);
                let den = 1.0 + 0.5 * damping * dt + 0.25 * stiffness * dt * dt;
                let n = [m.residue_h.sqrt(), m.residue_v.sqrt().copysign(m.cross_hv)];
                let g = 0.5 * dt / den;
                gain[0] += g * n[0] * n[0];
                gain[1] += g * n[0] * n[1];
                gain[2] += g * n[1] * n[1];
                // The table's gains are per unit speed of the bridge along
                // the mode's direction.
                let reach = m.residue_total().sqrt();
                Mode {
                    n,
                    stiffness,
                    damping,
                    gain: g,
                    inv_den: 1.0 / den,
                    pull: 0.5 * dt * stiffness / den,
                    radiate_v: [
                        reach * m.rad_gain_l * m.rad_phase_l.cos(),
                        reach * m.rad_gain_r * m.rad_phase_r.cos(),
                    ],
                    radiate_x: [
                        reach * m.rad_gain_l * m.rad_phase_l.sin() * w,
                        reach * m.rad_gain_r * m.rad_phase_r.sin() * w,
                    ],
                }
            })
            .collect();
        let mut ports: Vec<Port> = strings
            .iter()
            .zip(notch_angles)
            .map(|(s, angle)| {
                // A decay rate of `s1 w^2` asks for a spring `k` with a
                // dashpot `c` where `c / k^2 = s1 / (2 Z f)`. The dashpot is
                // what the pad comes to at the top, where the string's loss
                // stops growing; a few times the wave impedance puts that
                // above the audio band on every string.
                let reach = 2.0 * s.z0 * s.f0_hz;
                let pad_resistance = PAD_RESISTANCE * s.z0;
                let pad_stiffness = (reach * pad_resistance / s.loss_s1).sqrt();
                Port {
                    z: s.z0,
                    inv_z: 1.0 / s.z0,
                    cos: angle.cos(),
                    sin: angle.sin(),
                    conductance: s.loss_s0 / reach,
                    pad_stiffness,
                    pad_resistance,
                    alpha: 1.0,
                    loaded: 0.0,
                    inv_held: 0.0,
                    root: 0.0,
                    spring: 0.0,
                    creep: 0.0,
                    coupling: 1.0,
                }
            })
            .collect();
        for port in &mut ports {
            port.set_alpha(1.0, dt);
        }
        let mut pairs = vec![ModePair::default(); modes.len().div_ceil(2)];
        for (i, m) in modes.iter().enumerate() {
            let (pair, k) = (&mut pairs[i / 2], i % 2);
            pair.n_h[k] = m.n[0];
            pair.n_v[k] = m.n[1];
            pair.gain[k] = m.gain;
            pair.inv_den[k] = m.inv_den;
            pair.pull[k] = m.pull;
            for channel in 0..2 {
                pair.radiate_v[channel][k] = m.radiate_v[channel];
                pair.radiate_x[channel][k] = m.radiate_x[channel];
            }
        }
        let mut bridge = Self {
            dt,
            mode_state: vec![ModeState::default(); pairs.len()],
            pad_state: vec![[0.0; 2]; ports.len()],
            sounding: vec![1.0; ports.len()],
            coupling: vec![1.0; ports.len()],
            listening: 1.0,
            pairs,
            modes,
            ports,
            gain,
            loaded_total: 0.0,
            solve: [1.0, 0.0, 1.0],
            mute_kg: 0.0,
            mute_hz,
            mute_ref_kg,
            mute_stiffness: 0.0,
            mute_dc: 0.0,
            mute_inv_delta: 0.0,
            mute_load: 0.0,
            mute_waist_damp: 0.0,
            mute_transmission: 1.0,
            mute_momentum: [0.0; 2],
            mute_stretch: [0.0; 2],
        };
        bridge.refresh();
        bridge
    }

    fn mute_warped_omega(&self) -> f64 {
        2.0 / self.dt * (0.5 * TAU * self.mute_hz * self.dt).tan()
    }

    fn refresh(&mut self) {
        self.loaded_total = self
            .ports
            .iter()
            .map(|p| p.coupling * p.coupling * p.loaded)
            .sum();
        if self.mute_kg > 0.0 {
            let wm = self.mute_warped_omega();
            let k = self.mute_kg * wm * wm;
            let c = 2.0 * MUTE_CLIP_ZETA * self.mute_kg * wm;
            let dc = c + 0.5 * self.dt * k;
            let delta = 1.0 + 0.5 * self.dt * dc / self.mute_kg;
            self.mute_stiffness = k;
            self.mute_dc = dc;
            self.mute_inv_delta = 1.0 / delta;
            self.mute_load = dc * self.mute_inv_delta;
            self.mute_waist_damp = MUTE_WAIST_DAMP_SHARE * wm * self.mute_kg;
            let ratio = (self.mute_kg / self.mute_ref_kg).clamp(0.0, 2.5);
            self.mute_transmission = 1.0 / (1.0 + MUTE_WAIST_ISOLATION * ratio.sqrt());
        } else {
            self.mute_stiffness = 0.0;
            self.mute_dc = 0.0;
            self.mute_inv_delta = 0.0;
            self.mute_load = 0.0;
            self.mute_waist_damp = 0.0;
            self.mute_transmission = 1.0;
        }
        let [ghh, ghv, gvv] = self.gain;
        let load = self.loaded_total + self.mute_load + self.mute_waist_damp;
        // (1 + G load) w = G push + free
        let (a, b, d) = (1.0 + ghh * load, ghv * load, 1.0 + gvv * load);
        let det = a * d - b * b;
        self.solve = [d / det, -b / det, a / det];
    }

    pub fn clear(&mut self) {
        self.mode_state.fill(ModeState::default());
        self.pad_state.fill([0.0; 2]);
        self.mute_momentum = [0.0; 2];
        self.mute_stretch = [0.0; 2];
    }

    /// String `port` now sounds over `alpha` of its length.
    #[inline]
    pub fn set_sounding(&mut self, port: usize, alpha: f64) {
        if self.sounding[port] != alpha {
            self.sounding[port] = alpha;
            self.ports[port].set_alpha(alpha, self.dt);
            self.refresh();
        }
    }

    /// String `port` meets the bridge through a lever of `coupling`: 1 for
    /// the whole of the bridge's motion, less for a share of it.
    #[inline]
    pub fn set_coupling(&mut self, port: usize, coupling: f64) {
        if self.coupling[port] != coupling {
            self.coupling[port] = coupling;
            self.ports[port].coupling = coupling;
            self.refresh();
        }
    }

    /// The lever of a string nobody plays: what [`Self::reflection`] and
    /// [`Self::mobility`] take the strings around the one asked about to be
    /// on, whatever levers they are on at the moment.
    pub fn set_listening(&mut self, coupling: f64) {
        self.listening = coupling;
    }

    /// Clips a mute of `kg` on the bridge; zero takes it off. The bridge
    /// keeps its velocity.
    pub fn set_mute(&mut self, kg: f64) {
        let kg = kg.max(0.0);
        if kg == 0.0 {
            self.mute_momentum = [0.0; 2];
            self.mute_stretch = [0.0; 2];
        } else {
            let keep = if self.mute_kg > 0.0 {
                kg / self.mute_kg
            } else {
                0.0
            };
            self.mute_momentum = [self.mute_momentum[0] * keep, self.mute_momentum[1] * keep];
        }
        self.mute_kg = kg;
        self.refresh();
    }

    /// After a snapshot has been read: the strings sound over the lengths
    /// it was taken with, and the mute it was taken with is on, its momentum
    /// untouched.
    pub(crate) fn restore(&mut self, mute_kg: f64) {
        for ((port, alpha), coupling) in self
            .ports
            .iter_mut()
            .zip(&self.sounding)
            .zip(&self.coupling)
        {
            port.set_alpha(*alpha, self.dt);
            port.coupling = *coupling;
        }
        self.mute_kg = mute_kg.max(0.0);
        self.refresh();
    }

    pub fn mute(&self) -> f64 {
        self.mute_kg
    }

    /// One sample: `arriving[i]` are the waves string `i` brings, along and
    /// across its bowing plane; `leaving[i]` are those it takes back.
    #[inline]
    pub fn step(&mut self, arriving: &[[f64; 2]], leaving: &mut [[f64; 2]]) -> BridgeOutput {
        let dt = self.dt;
        // What the strings would press with on a bridge held still.
        let mut pressed = [[0.0; 2]; MAX_PORTS];
        let mut held = [0.0; 2];
        for (((port, pad), wave), pressed) in self
            .ports
            .iter()
            .zip(&self.pad_state)
            .zip(arriving)
            .zip(&mut pressed)
        {
            let along = 2.0 * port.loaded * wave[0] + port.spring * pad[0];
            let across = 2.0 * port.loaded * wave[1] + port.spring * pad[1];
            *pressed = [along, across];
            held[0] += port.coupling * (port.cos * along - port.sin * across);
            held[1] += port.coupling * (port.sin * along + port.cos * across);
        }
        // What the modes would do left alone.
        let mut alone = [[0.0; 2]; MAX_MODES / 2];
        let (mut free_h, mut free_v) = ([0.0; 2], [0.0; 2]);
        for ((pair, state), alone) in self.pairs.iter().zip(&self.mode_state).zip(&mut alone) {
            for k in 0..2 {
                let h = state.momentum[k] * pair.inv_den[k] - pair.pull[k] * state.stretch[k];
                alone[k] = h;
                free_h[k] += pair.n_h[k] * h;
                free_v[k] += pair.n_v[k] * h;
            }
        }
        let free = [free_h[0] + free_h[1], free_v[0] + free_v[1]];
        let mute_free = if self.mute_kg > 0.0 {
            let inv_m = 1.0 / self.mute_kg;
            [
                (self.mute_stiffness * self.mute_stretch[0]
                    - self.mute_dc * (self.mute_momentum[0] * inv_m))
                    * self.mute_inv_delta,
                (self.mute_stiffness * self.mute_stretch[1]
                    - self.mute_dc * (self.mute_momentum[1] * inv_m))
                    * self.mute_inv_delta,
            ]
        } else {
            [0.0; 2]
        };
        let push = [held[0] - mute_free[0], held[1] - mute_free[1]];
        let [ghh, ghv, gvv] = self.gain;
        let rhs = [
            ghh * push[0] + ghv * push[1] + free[0],
            ghv * push[0] + gvv * push[1] + free[1],
        ];
        let [shh, shv, svv] = self.solve;
        let w = [shh * rhs[0] + shv * rhs[1], shv * rhs[0] + svv * rhs[1]];
        let clip_force = [
            self.mute_load * w[0] + mute_free[0],
            self.mute_load * w[1] + mute_free[1],
        ];
        if self.mute_kg > 0.0 {
            let inv_m = 1.0 / self.mute_kg;
            for a in 0..2 {
                let v_mid = self.mute_momentum[a] * inv_m + 0.5 * dt * inv_m * clip_force[a];
                self.mute_momentum[a] += dt * clip_force[a];
                self.mute_stretch[a] += dt * (w[a] - v_mid);
            }
        }
        let foot_force = [
            held[0] - self.loaded_total * w[0] - clip_force[0] - self.mute_waist_damp * w[0],
            held[1] - self.loaded_total * w[1] - clip_force[1] - self.mute_waist_damp * w[1],
        ];
        let (mut left, mut right) = ([0.0; 2], [0.0; 2]);
        for ((pair, state), h) in self.pairs.iter().zip(&mut self.mode_state).zip(&alone) {
            for k in 0..2 {
                let drive = pair.n_h[k] * foot_force[0] + pair.n_v[k] * foot_force[1];
                let v = pair.gain[k] * drive + h[k];
                let stretch = state.stretch[k] + dt * v;
                state.stretch[k] = stretch;
                state.momentum[k] = 2.0 * v - state.momentum[k];
                left[k] += pair.radiate_v[0][k] * v + pair.radiate_x[0][k] * stretch;
                right[k] += pair.radiate_v[1][k] * v + pair.radiate_x[1][k] * stretch;
            }
        }
        let radiated = [left[0] + left[1], right[0] + right[1]];
        for ((((port, pad), wave), back), pressed) in self
            .ports
            .iter()
            .zip(&mut self.pad_state)
            .zip(arriving)
            .zip(leaving)
            .zip(&pressed)
        {
            let at = [
                port.coupling * (port.cos * w[0] + port.sin * w[1]),
                port.coupling * (-port.sin * w[0] + port.cos * w[1]),
            ];
            for pol in 0..2 {
                let force = pressed[pol] - port.loaded * at[pol];
                back[pol] = wave[pol] - force * port.inv_z;
                pad[pol] += port.creep * (force - port.root * pad[pol]);
            }
        }
        let t = self.mute_transmission;
        BridgeOutput {
            radiated: [radiated[0] * t, radiated[1] * t],
            foot_force: [foot_force[0] * t, foot_force[1] * t],
        }
    }

    /// Energy held by the modes, the pads and the mute, J.
    pub fn stored_energy(&self) -> f64 {
        let modes: f64 = self
            .modes
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let (state, k) = (&self.mode_state[i / 2], i % 2);
                0.5 * state.momentum[k].powi(2) + 0.5 * m.stiffness * state.stretch[k].powi(2)
            })
            .sum();
        let pads: f64 = self.pad_state.iter().flatten().map(|y| 0.5 * y * y).sum();
        let mute = if self.mute_kg > 0.0 {
            (self.mute_momentum[0].powi(2) + self.mute_momentum[1].powi(2)) / (2.0 * self.mute_kg)
                + 0.5
                    * self.mute_stiffness
                    * (self.mute_stretch[0].powi(2) + self.mute_stretch[1].powi(2))
        } else {
            0.0
        };
        modes + pads + mute
    }

    /// Admittance of the body at the bridge, s/kg, at `theta` radians per
    /// sample: hh, hv, vv. Exactly what [`Self::step`] realizes.
    pub fn body_admittance(&self, theta: f64) -> [Complex64; 3] {
        let s = Complex64::new(0.0, 2.0 / self.dt * (0.5 * theta).tan());
        let mut y = [Complex64::new(0.0, 0.0); 3];
        for m in &self.modes {
            let t = s / (s * s + s * m.damping + m.stiffness);
            y[0] += t * m.n[0] * m.n[0];
            y[1] += t * m.n[0] * m.n[1];
            y[2] += t * m.n[1] * m.n[1];
        }
        y
    }

    /// Impedance of a string end that only absorbs: the string behind its
    /// pad, sounding over `alpha` of its length.
    fn absorbing(port: &Port, alpha: f64, s: Complex64) -> Complex64 {
        let pad = port.conductance * alpha
            + 1.0 / (port.pad_resistance / alpha + port.pad_stiffness / alpha / s);
        1.0 / (1.0 / port.z + pad)
    }

    /// The body's admittance as loaded by `load` (hh, hv, vv), projected on
    /// the direction `e`.
    fn loaded_mobility(&self, theta: f64, load: [Complex64; 3], e: [f64; 2]) -> Complex64 {
        let [yhh, yhv, yvv] = self.body_admittance(theta);
        // Yb = (1 + Y L)^-1 Y
        let m = [
            1.0 + yhh * load[0] + yhv * load[1],
            yhh * load[1] + yhv * load[2],
            yhv * load[0] + yvv * load[1],
            1.0 + yhv * load[1] + yvv * load[2],
        ];
        let det = m[0] * m[3] - m[1] * m[2];
        let yb = [
            (m[3] * yhh - m[1] * yhv) / det,
            (m[3] * yhv - m[1] * yvv) / det,
            (m[0] * yhv - m[2] * yhh) / det,
            (m[0] * yvv - m[2] * yhv) / det,
        ];
        yb[0] * e[0] * e[0] + (yb[1] + yb[2]) * e[0] * e[1] + yb[3] * e[1] * e[1]
    }

    /// Mechanical impedance of the compliant mute clip and bridge-waist damper at `s`.
    fn mute_impedance(&self, s: Complex64) -> Complex64 {
        if self.mute_kg <= 0.0 {
            return Complex64::new(0.0, 0.0);
        }
        let wm = self.mute_warped_omega();
        let k = self.mute_kg * wm * wm;
        let c = 2.0 * MUTE_CLIP_ZETA * self.mute_kg * wm;
        let clip = (s * self.mute_kg * (s * c + k)) / (s * s * self.mute_kg + s * c + k);
        clip + Complex64::new(MUTE_WAIST_DAMP_SHARE * wm * self.mute_kg, 0.0)
    }

    /// Mobility of the bridge along `angle` with every string and the mute
    /// on it, s/kg, at `theta` radians per sample: the strings all on the
    /// lever of one nobody plays.
    pub fn mobility(&self, angle: f64, theta: f64) -> Complex64 {
        let s = Complex64::new(0.0, 2.0 / self.dt * (0.5 * theta).tan());
        let strings: Complex64 = self
            .ports
            .iter()
            .map(|p| self.listening * self.listening * Self::absorbing(p, p.alpha, s))
            .sum();
        let around = strings + self.mute_impedance(s);
        let none = Complex64::new(0.0, 0.0);
        self.loaded_mobility(theta, [around, none, around], [angle.cos(), angle.sin()])
    }

    /// Reflection of string `port`'s wave along its bowing plane at `theta`
    /// radians per sample, were it sounding over `alpha` of its length and
    /// the string the player is on, with the other strings taking what the
    /// bridge passes to strings nobody plays.
    pub fn reflection(&self, port: usize, alpha: f64, theta: f64) -> Complex64 {
        let s = Complex64::new(0.0, 2.0 / self.dt * (0.5 * theta).tan());
        let me = self.ports[port];
        // Everything else on the bridge: the other strings, this string's
        // other polarization, the mute.
        let others: Complex64 = self
            .ports
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != port)
            .map(|(_, p)| self.listening * self.listening * Self::absorbing(p, p.alpha, s))
            .sum();
        let around = others + self.mute_impedance(s);
        let cross = [-me.sin, me.cos];
        let across = Self::absorbing(&me, alpha, s);
        let load = [
            around + across * cross[0] * cross[0],
            across * cross[0] * cross[1],
            around + across * cross[1] * cross[1],
        ];
        let seen = self.loaded_mobility(theta, load, [me.cos, me.sin]);
        let pad = me.conductance * alpha
            + 1.0 / (me.pad_resistance / alpha + me.pad_stiffness / alpha / s);
        let total = me.z * (pad + seen);
        -(1.0 - total) / (1.0 + total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::string_instrument::calibration::{InstrumentCalibration, QualityTier, StringFamily};

    fn cello(rate: f64) -> CoupledBridge {
        let cal =
            InstrumentCalibration::build(StringFamily::Cello, QualityTier::Standard, 0, false);
        CoupledBridge::new(&cal.in_loop, &cal.strings, &cal.notch_angles, rate)
    }

    #[test]
    fn bridge_never_gives_back_more_than_it_took() {
        for mute in [0.0, 0.0015] {
            let mut bridge = cello(192_000.0);
            bridge.set_mute(mute);
            bridge.set_sounding(1, 0.6);
            let z: Vec<f64> = bridge.ports.iter().map(|p| p.z).collect();
            let mut leaving = [[0.0; 2]; 4];
            let mut taken = 0.0;
            let mut rng = crate::string_instrument::calibration::SeedStream::new(5, 0);
            for step in 0..40_000 {
                let mut arriving = [[0.0; 2]; 4];
                if step < 20_000 {
                    for wave in arriving.iter_mut().flatten() {
                        *wave = rng.bipolar();
                    }
                }
                bridge.step(&arriving, &mut leaving);
                for i in 0..4 {
                    for pol in 0..2 {
                        taken +=
                            z[i] * bridge.dt * (arriving[i][pol].powi(2) - leaving[i][pol].powi(2));
                    }
                }
                let stored = bridge.stored_energy();
                assert!(
                    stored <= taken * (1.0 + 1e-9) + 1e-18,
                    "{step}: {stored} > {taken}"
                );
            }
            assert!(bridge.stored_energy() < 1e-3 * taken);
        }
    }

    #[test]
    fn reflection_predicts_the_step() {
        let mut bridge = cello(192_000.0);
        for hz in [98.0, 146.83, 440.0, 1200.0, 3000.0] {
            bridge.clear();
            let theta = TAU * hz / 192_000.0;
            let wanted = bridge.reflection(2, 1.0, theta);
            let mut leaving = [[0.0; 2]; 4];
            let (mut re, mut im) = (0.0, 0.0);
            let total = 192_000 * 2;
            for n in 0..total {
                let phase = theta * n as f64;
                let mut arriving = [[0.0; 2]; 4];
                arriving[2][0] = phase.cos();
                bridge.step(&arriving, &mut leaving);
                if n >= total / 2 {
                    re += leaving[2][0] * phase.cos();
                    im += -leaving[2][0] * phase.sin();
                }
            }
            let got = Complex64::new(re, im) / (total / 4) as f64;
            assert!((got - wanted).norm() < 2e-3, "{hz}: {got} vs {wanted}");
            assert!(wanted.norm() <= 1.0);
        }
    }

    #[test]
    fn a_mute_brings_the_bridge_hill_down() {
        // Where the bridge moves most in the hill's band, and how much it
        // still moves above it.
        let hill = |mute: f64| {
            let mut bridge = cello(192_000.0);
            bridge.set_mute(mute);
            let at = |hz: f64| bridge.mobility(0.0, TAU * hz / 192_000.0).norm();
            let peak = (0..300)
                .map(|i| 800.0 + 3.0 * i as f64)
                .map(|hz| (hz, at(hz)))
                .fold((0.0, 0.0), |best, x| if x.1 > best.1 { x } else { best })
                .0;
            (peak, at(1900.0))
        };
        let (open, open_above) = hill(0.0);
        let (muted, muted_above) = hill(0.005);
        assert!(muted < 0.97 * open, "{open} -> {muted}");
        assert!(
            muted_above < 0.7 * open_above,
            "{open_above} -> {muted_above}"
        );
    }
}
