//! High-order physically-modeled bowed & plucked orchestral string kernel (`synth.bowed_string`).
//!
//! Architecture per physical string player (2× internal oversampling at 44.1/48 kHz):
//! - Coupled dual-polarization transverse waveguides (bow-parallel H + orthogonal V) with
//!   energy-preserving bridge polarization rotation and 4-point cubic fractional delays.
//! - Coupled torsional waveguide absorbing spurious slip ripples and widening the Schelleng
//!   playability window.
//! - String-stiffness allpass dispersion + analytical round-trip phase-delay compensation
//!   for sub-3-cent pitch accuracy across Contrabass E1 through Violin E7.
//! - Thermal-rosin hysteretic stick-slip bow junction with finite-width force smoothing
//!   and slip-gated horsehair friction noise.
//! - Physical gesture state machine for Legato/Sustain (with continuous `NoteGlide`),
//!   Spiccato, Marcato, Tremolo, Pizzicato, Detaché, Sul Ponticello ↔ Sul Tasto, and
//!   Con Sordino bridge muting.
//! - Built-in multi-player orchestral ensemble (`ensemble_size` 1..16) with per-player
//!   onset timing, vibrato phase/rate, micro-intonation, shifted wooden corpus modes
//!   (`A0`, `B1-`, `B1+`, Bridge Hill), stereo desk arc, and automatic divisi splitting.

use crate::{
    engine::{Engine, Unit},
    processor::db_gain,
    state::{Derived, State},
};
use muz_rt::{SnapshotError, SnapshotReader, SnapshotWriter};
use muz_types::devices::param::synth_bowed_string;
use muz_types::{GestureKind, NodeId};
use std::f64::consts::TAU;

const MAX_STRINGS: usize = 32;
const BRIDGE_LEN: usize = 1024;
const BRIDGE_MASK: usize = BRIDGE_LEN - 1;
const NUT_LEN: usize = 4096;
const NUT_MASK: usize = NUT_LEN - 1;
const TORS_LEN: usize = 1024;
const TORS_MASK: usize = TORS_LEN - 1;
const MAX_ENSEMBLE: usize = 16;
/// Bow force at the centre of the playable window for `beta = 0.125`, per unit `Z0 * v_bow`.
const SCHELLENG_CENTRE: f64 = 3.86;

/// Physical acoustic specification for each orchestral string family.
#[derive(Clone, Copy)]
struct FamilySpec {
    /// Bottom of the family's register: its tone (bow position, loop losses) is shaped
    /// relative to this pitch.
    min_hz: f64,
    /// Characteristic transverse impedance scale (normalized).
    z_trans: f64,
    /// Torsional-to-transverse impedance ratio Z_t / Z_0.
    tors_z_ratio: f64,
    /// Torsional-to-transverse wave speed ratio c_t / c_0.
    tors_speed_ratio: f64,
    /// Torsional round-trip reflection magnitude (heavily damped).
    tors_loss: f64,
    /// String stiffness allpass dispersion coefficient.
    dispersion_c: f64,
    /// Transverse bridge/nut reflection loss (magnitude at DC).
    base_reflect: f64,
    /// Polarization rotation angle (radians) at the bridge.
    pol_coupling: f64,
    /// Orthogonal polarization detune ratio (slight bridge/string anisotropy).
    pol_detune: f64,
    /// Base bow attack time (seconds) for legato.
    attack_s: f64,
    /// Natural release ring time (seconds) when bow lifts.
    release_s: f64,
    /// Corpus low modes `[freq_hz, q, gain]` for A0, B1-, B1+, Bridge Hill.
    corpus_modes: [(f64, f64, f64); 4],
    /// High-pass body radiation rolloff (Hz).
    rad_hp_hz: f64,
    /// Mute (con sordino) lowpass frequency (Hz).
    mute_lp_hz: f64,
    /// Default output trim so all families sit at comparable RMS.
    family_gain: f32,
}

/// Smooth soft-knee safety limiter that stays 100% linear below `0.78`
/// (NEVER squares off a Helmholtz sawtooth into a reed-organ/oboe waveform!).
#[inline(always)]
fn linear_headroom_limit(x: f32) -> f32 {
    let ax = x.abs();
    if ax <= 0.78 {
        x
    } else {
        let excess = ax - 0.78;
        let compressed = 0.78 + 0.22 * (excess / 0.22).tanh();
        x.signum() * compressed
    }
}

const FAMILIES: [FamilySpec; 4] = [
    // 0: Violin (G3 196 Hz .. E7 2637 Hz)
    FamilySpec {
        min_hz: 170.0,
        z_trans: 1.0,
        tors_z_ratio: 2.8,
        tors_speed_ratio: 3.9,
        tors_loss: 0.45,
        dispersion_c: 0.12,
        base_reflect: 0.992,
        pol_coupling: 0.055,
        pol_detune: 1.00045,
        attack_s: 0.082,
        release_s: 0.28,
        corpus_modes: [
            (278.0, 5.0, 0.36),   // A0 Helmholtz air warmth
            (462.0, 5.8, 0.28),   // B1- warm lower wood body (positive — no A4 notch!)
            (538.0, 6.0, 0.36),   // B1+ warm spruce top-plate
            (2650.0, 1.35, 0.46), // Singing Stradivarius Bridge Hill
        ],
        rad_hp_hz: 175.0,
        mute_lp_hz: 1450.0,
        family_gain: 1.05,
    },
    // 1: Viola (C3 130.8 Hz .. A5 880 Hz)
    FamilySpec {
        min_hz: 115.0,
        z_trans: 1.08,
        tors_z_ratio: 2.7,
        tors_speed_ratio: 3.8,
        tors_loss: 0.44,
        dispersion_c: 0.14,
        base_reflect: 0.993,
        pol_coupling: 0.06,
        pol_detune: 1.0005,
        attack_s: 0.090,
        release_s: 0.30,
        corpus_modes: [
            (226.0, 4.8, 0.40),   // A0
            (368.0, 5.5, 0.28),   // B1-
            (442.0, 5.8, 0.38),   // B1+
            (1980.0, 1.35, 0.44), // Warm alto Bridge Hill
        ],
        rad_hp_hz: 115.0,
        mute_lp_hz: 1220.0,
        family_gain: 0.98,
    },
    // 2: Cello (C2 65.4 Hz .. A4 440 Hz)
    FamilySpec {
        min_hz: 55.0,
        z_trans: 1.22,
        tors_z_ratio: 2.6,
        tors_speed_ratio: 3.7,
        tors_loss: 0.43,
        dispersion_c: 0.16,
        base_reflect: 0.994,
        pol_coupling: 0.065,
        pol_detune: 1.00055,
        attack_s: 0.098,
        release_s: 0.36,
        corpus_modes: [
            (98.0, 4.6, 0.42),   // A0 deep wooden chest
            (144.0, 5.4, 0.28),  // B1-
            (196.0, 5.8, 0.36),  // B1+
            (1220.0, 1.4, 0.40), // Singing cello Bridge Hill
        ],
        rad_hp_hz: 54.0,
        mute_lp_hz: 920.0,
        family_gain: 0.92,
    },
    // 3: Contrabass (E1 41.2 Hz / C1 32.7 Hz .. G3 196 Hz)
    FamilySpec {
        min_hz: 28.0,
        z_trans: 1.38,
        tors_z_ratio: 2.5,
        tors_speed_ratio: 3.6,
        tors_loss: 0.42,
        dispersion_c: 0.20,
        base_reflect: 0.995,
        pol_coupling: 0.07,
        pol_detune: 1.0006,
        attack_s: 0.112,
        release_s: 0.44,
        corpus_modes: [
            (64.0, 4.5, 0.46),   // A0 Helmholtz
            (106.0, 5.2, 0.32),  // B1-
            (184.0, 5.6, 0.28),  // B1+
            (660.0, 1.45, 0.36), // Bridge/chest presence
        ],
        rad_hp_hz: 29.0,
        mute_lp_hz: 620.0,
        family_gain: 1.12,
    },
];

/// Deterministic SplitMix64 hash -> `[0, 1)`.
#[inline]
fn hash_f64(seed: u64) -> f64 {
    let mut z = seed.wrapping_add(0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((z ^ (z >> 31)) >> 11) as f64 * (1.0 / 9007199254740992.0)
}

/// Signed approximate Gaussian in `[-2.2, +2.2]` from 3 uniform hashes.
#[inline]
fn hash_gauss(seed: u64) -> f64 {
    let a = hash_f64(seed.wrapping_mul(3).wrapping_add(1));
    let b = hash_f64(seed.wrapping_mul(3).wrapping_add(2));
    let c = hash_f64(seed.wrapping_mul(3).wrapping_add(3));
    (a + b + c - 1.5) * 1.45
}

/// Fast 4-point cubic Lagrange fractional delay read on power-of-two ring buffer.
/// `buf[write_idx]` holds the sample written 1 step ago (lag = 1.0), so we index `delay - 1.0`.
#[inline(always)]
fn read_cubic(buf: &[f32], write_idx: usize, mask: usize, delay: f64) -> f32 {
    let d = (delay - 1.0).clamp(1.0, (mask - 3) as f64);
    let i = d.floor() as usize;
    let t = (d - i as f64) as f32;
    let p0 = (write_idx.wrapping_sub(i).wrapping_add(1)) & mask;
    let p1 = (write_idx.wrapping_sub(i)) & mask;
    let p2 = (write_idx.wrapping_sub(i).wrapping_sub(1)) & mask;
    let p3 = (write_idx.wrapping_sub(i).wrapping_sub(2)) & mask;
    let y0 = buf[p0];
    let y1 = buf[p1];
    let y2 = buf[p2];
    let y3 = buf[p3];
    // 4-point cubic interpolation around y1..y2 (Catmull-Rom / Lagrange form)
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

/// Phase delay (in samples) of one-pole LP `y[n] = (1-a)x[n] + a y[n-1]` at angular freq `w`.
#[inline(always)]
fn one_pole_phase_delay(a: f64, w: f64) -> f64 {
    if w < 1e-7 {
        a / (1.0 - a).max(1e-6)
    } else {
        let num = a * w.sin();
        let den = 1.0 - a * w.cos();
        num.atan2(den) / w
    }
}

/// Phase delay (in samples) of the shelved loss `y = (1 - s) x + s LP(x)` around the one-pole
/// LP of [`one_pole_phase_delay`], at angular freq `w`. It is `s` times the LP's delay only near
/// DC: where the LP has lost level, the dry part dominates and the shelf delays far less.
#[inline(always)]
fn shelved_one_pole_phase_delay(a: f64, s: f64, w: f64) -> f64 {
    if w < 1e-7 {
        return s * a / (1.0 - a).max(1e-6);
    }
    let (sin, cos) = w.sin_cos();
    let den = (1.0 - a * cos).powi(2) + (a * sin).powi(2);
    let re = (1.0 - s) + s * (1.0 - a) * (1.0 - a * cos) / den;
    let im = s * (1.0 - a) * a * sin / den;
    im.atan2(re) / w
}

/// Phase delay (in samples) of 1st-order allpass `H(z) = (c + z^-1)/(1 + c z^-1)` at angular freq `w`.
/// At DC (`w -> 0`), phase delay is `(1 - c) / (1 + c)`.
#[inline(always)]
fn allpass1_phase_delay(c: f64, w: f64) -> f64 {
    if w < 1e-7 {
        (1.0 - c) / (1.0 + c).max(1e-6)
    } else {
        (w - 2.0 * (c * w.sin()).atan2(1.0 + c * w.cos())) / w
    }
}

// Per-voice expression state indexed by `voice_slot % 16`.
state!(
    struct VoiceExpr {
        volume: f32,
        pan: f32,
        expression: f32,
        tuning: f32,
        vibrato: f32,
        brightness: f32,
        pressure: f32,
        has_expr: u32,
        has_vib: u32,
        has_bright: u32,
        has_press: u32,
    }
);

impl VoiceExpr {
    fn reset_defaults(&mut self) {
        self.volume = 1.0;
        self.pan = 0.0;
        self.expression = 0.72;
        self.tuning = 0.0;
        self.vibrato = 0.5;
        self.brightness = 0.5;
        self.pressure = 0.5;
        self.has_expr = 0;
        self.has_vib = 0;
        self.has_bright = 0;
        self.has_press = 0;
    }
}

// Scalar DSP state of one physical bowed string player.
state!(
    struct StringCore {
        active: u32,
        releasing: u32,
        voice_slot: u32,
        player_idx: u32,
        articulation: u32,
        tone_id: u64,
        age_samples: u32,
        delay_countdown: u32,
        release_samples: u32,
        glide_remaining: u32,
        pitch_midi: f64,
        target_midi: f64,
        velocity: f32,
        bow_sign: f32,
        // Write pointers for power-of-two ring buffers.
        wb: u32,
        wn: u32,
        wt: u32,
        // Transverse & torsional loop filter states.
        lp_bh: f32,
        lp_nh: f32,
        lp_bv: f32,
        lp_nv: f32,
        lp_tors: f32,
        ap_h_x: f32,
        ap_h_y: f32,
        ap_v_x: f32,
        ap_v_y: f32,
        // Thermal-rosin bow junction state.
        stuck: f32,
        last_slip: f32,
        rosin_temp: f32,
        bow_force_smooth: f32,
        bow_vel_smooth: f32,
        f_bow_smooth: f32,
        // Rosin noise PRNG & bandpass state.
        rng: u32,
        noise_lp: f32,
        noise_hp: f32,
        // Vibrato & tremolo phases (with organic stochastic rate jitter).
        vib_phase: f64,
        trem_phase: f64,
        trem_stroke_rate: f32,
        // Per-hit round-robin micro-variation (prevents machine-gun uniformity).
        hit_force_var: f32,
        hit_beta_var: f32,
        hit_pitch_pull: f32,
        // Pizzicato pluck excitation countdown & warm finger-pad filter.
        pluck_len: u32,
        pluck_pos: u32,
        pluck_lp: f32,
        // Bridge output DC/radiation HP, mute LP, nasal cavity scoop SVF, bow-air silk filter, and 4-mode corpus.
        rad_hp_x: f32,
        rad_hp_y: f32,
        mute_lp: f32,
        out_lp: f32,
        bright_shelf_lp: f32,
        scoop_s1: f32,
        scoop_s2: f32,
        air_lp: f32,
        air_hp: f32,
        drift_phase: f64,
        // Per-player 4-stage wooden-plate allpass phase disperser (de-coheres Helmholtz sawtooth
        // phases into velvety spruce-radiating silk and kills mono comb-phasing across 14 violins!).
        wood_ap_x: [f32; 4],
        wood_ap_y: [f32; 4],
        wood_ap_c: [f32; 4],
        mode_s1: [f32; 4],
        mode_s2: [f32; 4],
        // Per-player static variances derived from `(seed, player_idx)`.
        detune_cents: f32,
        vib_rate_scale: f32,
        vib_depth_scale: f32,
        trem_rate_hz: f32,
        beta_offset: f32,
        corpus_shift: f32,
        pan_pos: f32,
        // Energy tracker for clean silence shutdown.
        env_energy: f32,
    }
);

// Per-slot waveguide delay/filter coeffs updated at control rate (every 16 samples). They
// are held between updates, so they are state: a checkpoint restored mid-note must resume
// with the values the uninterrupted render holds, not recompute them out of phase.
state!(
    struct LoopCache {
        valid: u32,
        a_bridge: f64,
        a_nut: f64,
        a_tors: f64,
        disp_c: f64,
        d_bridge_h: f64,
        d_nut_h: f64,
        d_bridge_v: f64,
        d_nut_v: f64,
        d_tors: f64,
        high_reg: f64,
        beta: f64,
        force_scale: f64,
    }
);

/// Full physical string slot: scalar core + delay lines.
struct StringSlot {
    core: StringCore,
    bridge_h: Vec<f32>,
    nut_h: Vec<f32>,
    bridge_v: Vec<f32>,
    nut_v: Vec<f32>,
    tors: Vec<f32>,
    /// Cached corpus SVF coefficients (derived from family + corpus_shift + rate).
    corpus_key: Derived<(u32, u32)>,
    corpus_g: Derived<[f32; 4]>,
    corpus_k: Derived<[f32; 4]>,
    corpus_gain: Derived<[f32; 4]>,
    loop_cache: LoopCache,
}

impl StringSlot {
    fn new() -> Self {
        Self {
            core: StringCore::default(),
            bridge_h: vec![0.0; BRIDGE_LEN],
            nut_h: vec![0.0; NUT_LEN],
            bridge_v: vec![0.0; BRIDGE_LEN],
            nut_v: vec![0.0; NUT_LEN],
            tors: vec![0.0; TORS_LEN],
            corpus_key: Derived((u32::MAX, 0)),
            corpus_g: Derived([0.0; 4]),
            corpus_k: Derived([0.0; 4]),
            corpus_gain: Derived([0.0; 4]),
            loop_cache: LoopCache::default(),
        }
    }

    fn clear_lines(&mut self) {
        self.bridge_h.fill(0.0);
        self.nut_h.fill(0.0);
        self.bridge_v.fill(0.0);
        self.nut_v.fill(0.0);
        self.tors.fill(0.0);
        self.core.wb = 0;
        self.core.wn = 0;
        self.core.wt = 0;
        self.core.lp_bh = 0.0;
        self.core.lp_nh = 0.0;
        self.core.lp_bv = 0.0;
        self.core.lp_nv = 0.0;
        self.core.lp_tors = 0.0;
        self.core.ap_h_x = 0.0;
        self.core.ap_h_y = 0.0;
        self.core.ap_v_x = 0.0;
        self.core.ap_v_y = 0.0;
        self.core.stuck = 0.0;
        self.core.last_slip = 0.0;
        self.core.rosin_temp = 0.0;
        self.core.f_bow_smooth = 0.0;
        self.core.rad_hp_x = 0.0;
        self.core.rad_hp_y = 0.0;
        self.core.mute_lp = 0.0;
        self.core.out_lp = 0.0;
        self.core.bright_shelf_lp = 0.0;
        self.core.scoop_s1 = 0.0;
        self.core.scoop_s2 = 0.0;
        self.core.air_lp = 0.0;
        self.core.air_hp = 0.0;
        self.core.wood_ap_x = [0.0; 4];
        self.core.wood_ap_y = [0.0; 4];
        self.core.mode_s1 = [0.0; 4];
        self.core.mode_s2 = [0.0; 4];
        self.core.env_energy = 0.0;
        self.core.pluck_lp = 0.0;
        self.loop_cache.valid = 0;
    }

    fn ensure_corpus(&mut self, family_idx: usize, rate: f32) {
        let key = (family_idx as u32, rate.round() as u32);
        if self.corpus_key.0 == key {
            return;
        }
        self.corpus_key.0 = key;
        let fam = &FAMILIES[family_idx];
        let shift = f64::from(self.core.corpus_shift).clamp(0.88, 1.12);
        for i in 0..4 {
            let (f0, q, gain) = fam.corpus_modes[i];
            // Shift low corpus modes slightly per player; keep bridge hill tighter
            let f_scale = if i < 3 {
                shift
            } else {
                1.0 + (shift - 1.0) * 0.45
            };
            let fc = (f0 * f_scale).clamp(35.0, f64::from(rate) * 0.42);
            let g = (std::f64::consts::PI * fc / f64::from(rate)).tan() as f32;
            self.corpus_g.0[i] = g;
            self.corpus_k.0[i] = (1.0 / q) as f32;
            self.corpus_gain.0[i] = gain as f32;
        }
    }
}

impl State for StringSlot {
    const SIZE: usize = 0;
    fn bytes(&self) -> usize {
        self.core.bytes()
            + self.loop_cache.bytes()
            + self.bridge_h.bytes()
            + self.nut_h.bytes()
            + self.bridge_v.bytes()
            + self.nut_v.bytes()
            + self.tors.bytes()
    }
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        self.core.encode(w)?;
        self.loop_cache.encode(w)?;
        self.bridge_h.encode(w)?;
        self.nut_h.encode(w)?;
        self.bridge_v.encode(w)?;
        self.nut_v.encode(w)?;
        self.tors.encode(w)?;
        Ok(())
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.core.decode(r)?;
        self.loop_cache.decode(r)?;
        self.bridge_h.decode(r)?;
        self.nut_h.decode(r)?;
        self.bridge_v.decode(r)?;
        self.nut_v.decode(r)?;
        self.tors.decode(r)?;
        self.corpus_key.0 = (u32::MAX, 0);
        Ok(())
    }
}

/// Top-level `synth.bowed_string` DSP unit.
pub struct BowedString {
    slots: Vec<StringSlot>,
    expr: [VoiceExpr; 16],
    /// Global MIDI CC & pitch-bend state.
    cc1_mod: f32,
    cc11_expr: f32,
    cc74_bright: f32,
    has_cc1: u32,
    has_cc11: u32,
    has_cc74: u32,
    pitch_bend_st: f32,
    /// Latched keyswitch override from a keyswitch sent on its own (`u32::MAX` = use the
    /// `articulation` param).
    keyswitch_art: u32,
    /// A keyswitch sent at frame `ks_note_at`: it belongs to the notes struck at that frame
    /// and to no later note. Sent with no note at that frame, it latches into `keyswitch_art`.
    ks_note: u32,
    ks_note_at: u64,
    ks_note_used: u32,
    /// Frame at which each voice slot's expression was last set: a note struck at another
    /// frame starts from the default expression instead of inheriting the previous note's.
    expr_at: [u64; 16],
    /// Alternates +1 / -1 on detached notes for authentic up/down bowing.
    next_bow_sign: f32,
    /// Cached params snapshot for NoteOn event handling (set during tick / configure).
    last_ensemble_size: u32,
    last_seed: u32,
    last_timing_ms: f32,
    last_detune_cents: f32,
    last_spread: f32,
    last_articulation: u32,
    last_family: u32,
    last_glide_ms: f32,
    sample_counter: u64,
}

payload!(
    BowedString,
    slots,
    expr,
    cc1_mod,
    cc11_expr,
    cc74_bright,
    has_cc1,
    has_cc11,
    has_cc74,
    pitch_bend_st,
    keyswitch_art,
    ks_note,
    ks_note_at,
    ks_note_used,
    expr_at,
    next_bow_sign,
    last_ensemble_size,
    last_seed,
    last_timing_ms,
    last_detune_cents,
    last_spread,
    last_articulation,
    last_family,
    last_glide_ms,
    sample_counter
);

pub type BowedStringKernel = Engine<BowedString>;

impl BowedStringKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        let mut unit = BowedString::new();
        unit.reset(rate);
        Self::build(
            id,
            rate,
            unit,
            crate::registry::catalogue_defaults("synth.bowed_string"),
        )
    }

    /// Synchronize static configuration parameters into the unit so the very first
    /// `NoteOn` at sample 0 already sees configured `ensemble_size`, `family`, `seed`, etc.
    pub fn sync_initial_params(&mut self, values: &[f32]) {
        self.unit.sync_params(values);
    }
}

impl BowedString {
    fn new() -> Self {
        let mut expr = [VoiceExpr::default(); 16];
        for e in &mut expr {
            e.reset_defaults();
        }
        let slots = (0..MAX_STRINGS).map(|_| StringSlot::new()).collect();
        Self {
            slots,
            expr,
            cc1_mod: 0.72,
            cc11_expr: 1.0,
            cc74_bright: 0.5,
            has_cc1: 0,
            has_cc11: 0,
            has_cc74: 0,
            pitch_bend_st: 0.0,
            keyswitch_art: u32::MAX,
            ks_note: u32::MAX,
            ks_note_at: 0,
            ks_note_used: 0,
            expr_at: [u64::MAX; 16],
            next_bow_sign: 1.0,
            last_ensemble_size: 1,
            last_seed: 1,
            last_timing_ms: 12.0,
            last_detune_cents: 6.5,
            last_spread: 0.55,
            last_articulation: 0,
            last_family: 0,
            last_glide_ms: 55.0,
            sample_counter: 0,
        }
    }

    #[inline]
    fn sync_params(&mut self, p: &[f32]) {
        if p.len() < synth_bowed_string::COUNT {
            return;
        }
        self.last_family = (p[synth_bowed_string::FAMILY].round() as i32).clamp(0, 3) as u32;
        self.last_articulation =
            (p[synth_bowed_string::ARTICULATION].round() as i32).clamp(0, 5) as u32;
        self.last_ensemble_size = (p[synth_bowed_string::ENSEMBLE_SIZE].round() as i32)
            .clamp(1, MAX_ENSEMBLE as i32) as u32;
        self.last_spread = p[synth_bowed_string::ENSEMBLE_SPREAD].clamp(0.0, 1.0);
        self.last_detune_cents = p[synth_bowed_string::ENSEMBLE_DETUNE].clamp(0.0, 30.0);
        self.last_timing_ms = p[synth_bowed_string::ENSEMBLE_TIMING_MS].clamp(0.0, 50.0);
        self.last_seed = p[synth_bowed_string::SEED].round().max(0.0) as u32;
        self.last_glide_ms = p[synth_bowed_string::GLIDE_MS].clamp(0.0, 500.0);
    }

    /// The articulation of a note struck now: its own keyswitch, else the latched one, else
    /// the `articulation` parameter.
    #[inline]
    fn active_articulation(&mut self) -> u32 {
        if self.ks_note != u32::MAX && self.ks_note_at == self.sample_counter {
            self.ks_note_used = 1;
            self.ks_note
        } else if self.keyswitch_art != u32::MAX {
            self.keyswitch_art
        } else {
            self.last_articulation
        }
    }

    /// Ends the frame's per-note keyswitch: latched if no note took it.
    #[inline]
    fn settle_keyswitch(&mut self) {
        if self.ks_note != u32::MAX && self.ks_note_at == self.sample_counter {
            if self.ks_note_used == 0 {
                self.keyswitch_art = self.ks_note;
            }
            self.ks_note = u32::MAX;
        }
    }

    /// Pick an available physical string slot (prefer inactive, then oldest releasing, then oldest active).
    fn alloc_slot(&self) -> usize {
        if let Some(i) = self.slots.iter().position(|s| s.core.active == 0) {
            return i;
        }
        // Prefer oldest releasing slot
        if let Some((i, _)) = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.core.releasing != 0)
            .max_by_key(|(_, s)| s.core.release_samples)
        {
            return i;
        }
        // Fallback: oldest active slot
        self.slots
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.core.age_samples)
            .map_or(0, |(i, _)| i)
    }

    fn init_player_slot(
        slot: &mut StringSlot,
        voice_slot: u16,
        tone_id: u64,
        onset: u64,
        pitch_midi: f64,
        velocity: f32,
        player_idx: usize,
        ensemble_size: usize,
        articulation: u32,
        bow_sign: f32,
        seed: u64,
        timing_ms: f32,
        detune_cents: f32,
        spread: f32,
        rate: u32,
    ) {
        slot.clear_lines();
        let p_seed = seed
            .wrapping_mul(1_000_003)
            .wrapping_add((player_idx as u64 + 1).wrapping_mul(2654435761));
        let note_seed = p_seed ^ onset;

        let is_ens = ensemble_size > 1;
        // Micro-onset spread: tight on spiccato/marcato/pizz, genuinely human & staggered on legato/tremolo!
        let art_timing_scale = match articulation {
            1 => 0.30, // Spiccato: tight bow-bounce pocket
            2 => 0.32, // Marcato: authoritative collective dig-in
            4 => 0.36, // Pizzicato: natural ensemble pluck spread
            5 => 0.50, // Detaché: athletic bow changes
            _ => 1.65, // Legato / Tremolo: staggered human bow catches (breaks organ-chord freeze!)
        };
        let delay_s = if is_ens && player_idx > 0 {
            let jitter = hash_f64(note_seed.wrapping_add(11));
            (f64::from(timing_ms) * 0.001 * art_timing_scale * jitter).clamp(0.0, 0.065)
        } else {
            0.0
        };
        let delay_countdown = (delay_s * f64::from(rate)).round() as u32;

        // Per-player intonation spread (Gaussian cents, player 0 stays close to center)
        let detune = if is_ens {
            (hash_gauss(p_seed.wrapping_add(17)) * f64::from(detune_cents) * 0.60) as f32
                + (hash_gauss(note_seed.wrapping_add(23)) * f64::from(detune_cents) * 0.25) as f32
        } else {
            0.0
        };

        // Per-player vibrato rate/depth/phase decorrelation
        let vib_rate_scale = if is_ens {
            (0.82 + 0.36 * hash_f64(p_seed.wrapping_add(29))) as f32
        } else {
            (0.95 + 0.10 * hash_f64(note_seed.wrapping_add(29))) as f32
        };
        let vib_depth_scale = if is_ens {
            (0.70 + 0.60 * hash_f64(p_seed.wrapping_add(31))) as f32
        } else {
            (0.88 + 0.24 * hash_f64(note_seed.wrapping_add(31))) as f32
        };
        let vib_phase = if is_ens {
            TAU * hash_f64(note_seed.wrapping_add(37))
        } else {
            TAU * 0.25 * hash_f64(note_seed.wrapping_add(37))
        };

        // 100% asynchronous unmeasured tremolo across section players (wide rate spread 8.5..15.2 Hz
        // + full 0..2pi independent phase -> seamless boiling orchestral shimmer, zero synced LFO!)
        let trem_rate_hz = (8.6 + 6.4 * hash_f64(p_seed.wrapping_add(41))) as f32;
        let trem_phase = TAU * hash_f64(note_seed.wrapping_add(43));

        // Unique 4-stage wooden-plate allpass dispersion coefficients per player (spanning ~350 Hz..4.8 kHz):
        // de-coheres raw Helmholtz sawtooth phases into silky acoustic spruce radiation!
        let ap_base_hz = [420.0_f64, 980.0, 2150.0, 4200.0];
        let mut wood_ap_c = [0.0_f32; 4];
        for k in 0..4 {
            let spread_f = 0.72 + 0.58 * hash_f64(p_seed.wrapping_add(81 + k as u64));
            let fc = (ap_base_hz[k] * spread_f).clamp(180.0, f64::from(rate) * 0.40);
            let t = (std::f64::consts::PI * fc / f64::from(rate)).tan();
            wood_ap_c[k] = ((t - 1.0) / (t + 1.0)) as f32;
        }

        // Wider wooden corpus modal variance (±9%) & bow-position variance per player so
        // 14 violins sound like 14 distinct spruce instruments instead of one detuned organ!
        let beta_offset = if is_ens {
            ((hash_f64(p_seed.wrapping_add(47)) - 0.5) * 0.044) as f32
        } else {
            0.0
        };
        let corpus_shift = if is_ens {
            (0.91 + 0.18 * hash_f64(p_seed.wrapping_add(53))) as f32
        } else {
            1.0
        };

        // Per-hit round-robin micro-variation (breaks machine-gun uniformity on 16th ostinatos & re-bowing!)
        let hit_force_var = (0.88 + 0.24 * hash_f64(note_seed.wrapping_add(67))) as f32;
        let hit_beta_var = ((hash_f64(note_seed.wrapping_add(71)) - 0.5) * 0.022) as f32;
        // Subtle human finger-landing pitch settle (-7..+5 cents settling over ~35ms on arco onsets)
        let hit_pitch_pull = if articulation == 0 || articulation == 2 || articulation == 5 {
            (hash_gauss(note_seed.wrapping_add(73)) * if is_ens { 0.06 } else { 0.035 }) as f32
        } else {
            0.0
        };

        // Stereo seating arc across the desk width
        let pan_pos = if is_ens {
            let norm = (player_idx as f32 + 0.5) / (ensemble_size as f32) * 2.0 - 1.0;
            // Deterministic micro-shuffle so adjacent divisi players still span L..R evenly
            let bit_rev = if player_idx % 2 == 0 { norm } else { -norm };
            (bit_rev * spread).clamp(-1.0, 1.0)
        } else {
            0.0
        };

        let c = &mut slot.core;
        c.active = 1;
        c.releasing = 0;
        c.voice_slot = voice_slot as u32;
        c.player_idx = player_idx as u32;
        c.articulation = articulation;
        c.tone_id = tone_id;
        c.age_samples = 0;
        c.delay_countdown = delay_countdown;
        c.release_samples = 0;
        c.glide_remaining = 0;
        c.pitch_midi = pitch_midi;
        c.target_midi = pitch_midi;
        c.velocity = velocity.clamp(0.05, 1.0);
        c.bow_sign = if is_ens && articulation == 3 && player_idx % 2 == 1 {
            -bow_sign
        } else {
            bow_sign
        };
        c.rosin_temp = 0.0;
        c.bow_force_smooth = 0.0;
        c.bow_vel_smooth = 0.0;
        c.rng = ((note_seed as u32) ^ 0xa5a5_1235) | 1;
        c.noise_lp = 0.0;
        c.noise_hp = 0.0;
        c.vib_phase = vib_phase;
        c.trem_phase = trem_phase;
        c.trem_stroke_rate = trem_rate_hz;
        c.hit_force_var = hit_force_var;
        c.hit_beta_var = hit_beta_var;
        c.hit_pitch_pull = hit_pitch_pull;
        c.wood_ap_c = wood_ap_c;
        c.pluck_lp = 0.0;
        c.drift_phase = TAU * hash_f64(note_seed.wrapping_add(59));
        c.detune_cents = detune;
        c.vib_rate_scale = vib_rate_scale;
        c.vib_depth_scale = vib_depth_scale;
        c.trem_rate_hz = trem_rate_hz;
        c.beta_offset = beta_offset;
        c.corpus_shift = corpus_shift;
        c.pan_pos = pan_pos;
        c.env_energy = 1.0;

        // Pizzicato fleshy finger-pad pluck window (~6.5..12.0 ms — warm & meaty, ZERO harpsichord ping!)
        if articulation == 4 {
            let freq = 440.0 * 2.0_f64.powf((pitch_midi - 69.0) / 12.0);
            let period_s = (1.0 / freq.max(28.0)).clamp(0.0018, 0.036);
            let os = if rate <= 50_000 { 2.0 } else { 1.0 };
            let pluck_s = (period_s * 1.15).clamp(0.0065, 0.0125);
            c.pluck_len = (pluck_s * f64::from(rate) * os).round().max(24.0) as u32;
            c.pluck_pos = 0;
        } else {
            c.pluck_len = 0;
            c.pluck_pos = 0;
        }
        slot.corpus_key.0 = (u32::MAX, 0);
    }

    /// `onset` seeds the note's variation (see [`crate::engine::onset_seed`]); `tone_id`
    /// only pairs the note with its release and glides.
    fn handle_note_on(
        &mut self,
        voice_slot: u16,
        tone_id: u64,
        onset: u64,
        pitch_midi: f64,
        velocity: f32,
        rate: u32,
    ) {
        let ens = (self.last_ensemble_size as usize).clamp(1, MAX_ENSEMBLE);
        let art = self.active_articulation();
        let bow_sign = self.next_bow_sign;
        self.next_bow_sign = -self.next_bow_sign;

        // A new note starts from the default expression unless its own lanes were sent
        // before it in this frame.
        let vidx = voice_slot as usize % 16;
        if self.expr_at[vidx] != self.sample_counter {
            self.expr[vidx].reset_defaults();
        }
        // Release any stale held slots on the same voice_slot
        for s in &mut self.slots {
            if s.core.active != 0 && s.core.releasing == 0 && s.core.voice_slot == voice_slot as u32
            {
                s.core.releasing = 1;
                s.core.release_samples = 0;
            }
        }

        if ens == 1 {
            let idx = self.alloc_slot();
            Self::init_player_slot(
                &mut self.slots[idx],
                voice_slot,
                tone_id,
                onset,
                pitch_midi,
                velocity,
                0,
                1,
                art,
                bow_sign,
                u64::from(self.last_seed),
                self.last_timing_ms,
                self.last_detune_cents,
                self.last_spread,
                rate,
            );
            return;
        }

        // Multi-player orchestral divisi handling:
        // Collect distinct currently held voice_slots (excluding this one).
        let mut held_voices = [u32::MAX; 8];
        let mut held_count = 0usize;
        for s in &self.slots {
            if s.core.active != 0 && s.core.releasing == 0 {
                let vs = s.core.voice_slot;
                if !held_voices[..held_count].contains(&vs) && held_count < 8 {
                    held_voices[held_count] = vs;
                    held_count += 1;
                }
            }
        }

        if held_count == 0 {
            // Unison melody / first chord tone: allocate all `ens` players.
            for p in 0..ens {
                let idx = self.alloc_slot();
                Self::init_player_slot(
                    &mut self.slots[idx],
                    voice_slot,
                    tone_id,
                    onset,
                    pitch_midi,
                    velocity,
                    p,
                    ens,
                    art,
                    bow_sign,
                    u64::from(self.last_seed),
                    self.last_timing_ms,
                    self.last_detune_cents,
                    self.last_spread,
                    rate,
                );
            }
        } else {
            // Divisi chord! Redistribute players so total held players stays ≈ `ens`.
            let total_voices = held_count + 1;
            let target_per_voice = (ens / total_voices).max(1);
            let mut reassigned_players = [usize::MAX; MAX_ENSEMBLE];
            let mut n_reassigned = 0usize;

            // Trim excess players from existing held voices evenly across their desk arcs.
            for &hv in &held_voices[..held_count] {
                let mut count_for_hv = 0usize;
                for s in &mut self.slots {
                    if s.core.active != 0 && s.core.releasing == 0 && s.core.voice_slot == hv {
                        count_for_hv += 1;
                        if count_for_hv > target_per_voice {
                            let p = s.core.player_idx as usize;
                            // If triggered within 32 samples (simultaneous chord), hijack silently;
                            // otherwise release smoothly.
                            if s.core.age_samples < 32 {
                                s.core.active = 0;
                            } else {
                                s.core.releasing = 1;
                                s.core.release_samples = 0;
                            }
                            if n_reassigned < MAX_ENSEMBLE {
                                reassigned_players[n_reassigned] = p;
                                n_reassigned += 1;
                            }
                        }
                    }
                }
            }

            let spawn_count = n_reassigned.max(target_per_voice).min(ens);
            for k in 0..spawn_count {
                let p = if k < n_reassigned {
                    reassigned_players[k]
                } else {
                    (k * total_voices + held_count) % ens
                };
                let idx = self.alloc_slot();
                Self::init_player_slot(
                    &mut self.slots[idx],
                    voice_slot,
                    tone_id,
                    onset,
                    pitch_midi,
                    velocity,
                    p,
                    ens,
                    art,
                    bow_sign,
                    u64::from(self.last_seed),
                    self.last_timing_ms,
                    self.last_detune_cents,
                    self.last_spread,
                    rate,
                );
            }
        }
    }

    fn handle_note_glide(
        &mut self,
        voice_slot: u16,
        tone_id: u64,
        onset: u64,
        target_midi: f64,
        glide_frames: u32,
        velocity: f32,
        rate: u32,
    ) {
        let mut found = false;
        let default_frames =
            ((f64::from(self.last_glide_ms) * 0.001) * f64::from(rate)).round() as u32;
        let frames = if glide_frames > 0 {
            glide_frames
        } else {
            default_frames.max(1)
        };
        for s in &mut self.slots {
            if s.core.active != 0 && s.core.voice_slot == voice_slot as u32 && s.core.releasing == 0
            {
                s.core.target_midi = target_midi;
                s.core.glide_remaining = frames;
                s.core.velocity = velocity.clamp(0.05, 1.0);
                s.core.tone_id = tone_id;
                found = true;
            }
        }
        if !found {
            self.handle_note_on(voice_slot, tone_id, onset, target_midi, velocity, rate);
        }
    }
}

/// Solve the thermal-rosin hysteretic Friedlander stick-slip junction against the coupled
/// transverse + torsional driving-point admittance.
#[inline(always)]
fn solve_thermal_bow(
    core: &mut StringCore,
    v_surf_h: f64,
    v_bow: f64,
    force: f64,
    z_eff: f64,
    rosin_noise_amt: f64,
    noise_lp_a: f32,
    noise_hp_a: f32,
    cool_step: f32,
    heat_step: f32,
) -> f64 {
    if force <= 1e-6 {
        core.stuck = 0.0;
        core.last_slip = (v_surf_h - v_bow) as f32;
        core.rosin_temp = (core.rosin_temp - core.rosin_temp * cool_step).max(0.0);
        return 0.0;
    }

    // Thermal rosin softening: cold rosin grips sharper (spiccato/marcato bite),
    // warm rosin sustains silkier (legato warmth).
    let temp = f64::from(core.rosin_temp).clamp(0.0, 1.0);
    let mu_s = 0.96 - 0.14 * temp;
    let mu_d = 0.30 + 0.04 * temp;
    let v0 = 0.032 + 0.022 * temp;

    // Generate slip-gated horsehair rosin noise (1.1..6.2 kHz bandpass).
    core.rng = core.rng.wrapping_mul(1664525).wrapping_add(1013904223);
    let white = (core.rng as i32) as f32 * (1.0 / 2147483648.0);
    core.noise_lp += (white - core.noise_lp) * noise_lp_a;
    core.noise_hp += (core.noise_lp - core.noise_hp) * noise_hp_a;
    let bp_noise = f64::from(core.noise_lp - core.noise_hp);

    let relative = v_surf_h - v_bow;
    let two_z = 2.0 * z_eff.max(1e-4);
    let required = -two_z * relative;
    let limit = mu_s * force;

    let a = relative.abs() - force * mu_d / two_z;
    let b = force * (mu_s - mu_d) / two_z;
    let p = v0 - a;
    let q = v0 * (b - a);
    let disc = p * p - 4.0 * q;

    if (required.abs() <= limit
        && (core.stuck != 0.0 || f64::from(core.last_slip) * relative < 0.0))
        || disc < 0.0
        || (q >= 0.0 && p >= 0.0)
    {
        core.stuck = 1.0;
        core.last_slip = 0.0;
        core.rosin_temp = (core.rosin_temp - core.rosin_temp * cool_step).max(0.0);
        let stick_f = required.clamp(-limit, limit);
        return stick_f * (1.0 + bp_noise * rosin_noise_amt * 0.08);
    }

    let root = if p > 0.0 {
        -2.0 * q / (p + disc.sqrt())
    } else {
        0.5 * (-p + disc.sqrt())
    };
    let v_slip = root.max(0.0);
    let mu = mu_d + (mu_s - mu_d) * v0 / (v0 + v_slip);
    let noise_mod = (bp_noise * rosin_noise_amt * 1.45).clamp(-0.65, 0.65);
    let f = -relative.signum() * (force * mu * (1.0 + noise_mod)).min(required.abs());
    let actual_slip = relative + f / two_z;
    core.last_slip = actual_slip as f32;
    core.stuck = 0.0;

    let power = (f * actual_slip).abs().min(2.0) as f32;
    core.rosin_temp = (core.rosin_temp + power * heat_step * 2.5).min(1.0);

    f
}

impl Unit for BowedString {
    const MAGIC: u32 = 0x424f5735; // "BOW5": the loop cache holds the bow-force scale

    fn reset(&mut self, _rate: u32) {
        for s in &mut self.slots {
            s.core = StringCore::default();
            s.clear_lines();
            s.corpus_key.0 = (u32::MAX, 0);
        }
        for e in &mut self.expr {
            e.reset_defaults();
        }
        self.cc1_mod = 0.72;
        self.cc11_expr = 1.0;
        self.cc74_bright = 0.5;
        self.has_cc1 = 0;
        self.has_cc11 = 0;
        self.has_cc74 = 0;
        self.pitch_bend_st = 0.0;
        self.keyswitch_art = u32::MAX;
        self.ks_note = u32::MAX;
        self.ks_note_at = 0;
        self.ks_note_used = 0;
        self.expr_at = [u64::MAX; 16];
        self.next_bow_sign = 1.0;
        self.sample_counter = 0;
    }

    fn advance_silence(&mut self, audio: &muz_rt::AudioBlock<'_>) -> bool {
        if self.slots.iter().all(|s| s.core.active == 0) {
            self.sample_counter = self.sample_counter.saturating_add(audio.frames as u64);
            return true;
        }
        false
    }

    fn event(&mut self, e: GestureKind, frame: u64, rate: u32) {
        match e {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            } => {
                let onset = crate::engine::onset_seed(pitch_midi, frame);
                self.handle_note_on(voice_slot, tone_id.0, onset, pitch_midi, velocity, rate);
            }
            GestureKind::NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi,
                glide_frames,
                velocity,
                ..
            } => {
                self.handle_note_glide(
                    voice_slot,
                    tone_id.0,
                    crate::engine::onset_seed(target_pitch_midi, frame),
                    target_pitch_midi,
                    glide_frames,
                    velocity,
                    rate,
                );
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                for s in &mut self.slots {
                    if s.core.active != 0
                        && s.core.voice_slot == voice_slot as u32
                        && s.core.tone_id == tone_id.0
                    {
                        s.core.releasing = 1;
                        s.core.release_samples = 0;
                    }
                }
            }
            GestureKind::VoiceExpression {
                voice_slot,
                param,
                value,
            } => {
                if !value.is_finite() {
                    return;
                }
                self.expr_at[voice_slot as usize % 16] = self.sample_counter;
                let ex = &mut self.expr[voice_slot as usize % 16];
                match param.0 {
                    0 | 4 => ex.volume = value.clamp(0.0, 2.0),
                    1 => ex.pan = value.clamp(-1.0, 1.0),
                    2 => {
                        ex.expression = value.clamp(0.0, 1.5);
                        ex.has_expr = 1;
                    }
                    3 => ex.tuning = value.clamp(-24.0, 24.0),
                    5 => {
                        ex.vibrato = value.clamp(0.0, 1.5);
                        ex.has_vib = 1;
                    }
                    6 => {
                        ex.brightness = value.clamp(0.0, 1.0);
                        ex.has_bright = 1;
                    }
                    7 => {
                        ex.pressure = value.clamp(0.0, 1.5);
                        ex.has_press = 1;
                    }
                    _ => {}
                }
            }
            GestureKind::ControlChange { cc, value } => {
                if !value.is_finite() {
                    return;
                }
                let v = if value > 1.0 {
                    (value / 127.0).clamp(0.0, 1.0)
                } else {
                    value.clamp(0.0, 1.0)
                };
                match cc {
                    1 => {
                        self.cc1_mod = v;
                        self.has_cc1 = 1;
                    }
                    11 => {
                        self.cc11_expr = v;
                        self.has_cc11 = 1;
                    }
                    74 => {
                        self.cc74_bright = v;
                        self.has_cc74 = 1;
                    }
                    _ => {}
                }
            }
            GestureKind::PitchBend { semitones } => {
                if semitones.is_finite() {
                    self.pitch_bend_st = semitones.clamp(-24.0, 24.0);
                }
            }
            GestureKind::Keyswitch { key } => {
                // Support both 0..5 and classic C1..F1 (24..29) keyswitch notes.
                let mapped = match key {
                    0 | 24 => Some(0), // Legato / Sustain
                    1 | 25 => Some(1), // Spiccato
                    2 | 26 => Some(2), // Marcato
                    3 | 27 => Some(3), // Tremolo
                    4 | 28 => Some(4), // Pizzicato
                    5 | 29 => Some(5), // Detaché
                    _ => None,
                };
                if let Some(m) = mapped {
                    self.ks_note = m;
                    self.ks_note_at = self.sample_counter;
                    self.ks_note_used = 0;
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, p: &[f32], rate: f32, _input: [f32; 2]) -> [f32; 2] {
        self.sync_params(p);
        self.settle_keyswitch();
        self.sample_counter = self.sample_counter.wrapping_add(1);

        let rate = rate.max(8000.0);
        let os_factor: usize = if rate <= 50_000.0 { 2 } else { 1 };
        let os_rate = f64::from(rate) * os_factor as f64;

        let fam_idx = self.last_family as usize;
        let fam = &FAMILIES[fam_idx];

        let master_gain = db_gain(p[synth_bowed_string::GAIN_DB]) * fam.family_gain;
        let p_force = f64::from(p[synth_bowed_string::BOW_FORCE].clamp(0.0, 2.0));
        let p_speed = f64::from(p[synth_bowed_string::BOW_SPEED].clamp(0.0, 2.0));
        let p_beta = f64::from(p[synth_bowed_string::BOW_POS].clamp(0.04, 0.28));
        let p_rosin = f64::from(p[synth_bowed_string::ROSIN].clamp(0.0, 1.0));
        let p_bright = f64::from(p[synth_bowed_string::BRIGHTNESS].clamp(600.0, 16_000.0));
        let p_vib_depth = f64::from(p[synth_bowed_string::VIBRATO_DEPTH].clamp(0.0, 1.2));
        let p_vib_rate = f64::from(p[synth_bowed_string::VIBRATO_RATE].clamp(2.0, 9.0));
        let p_mute = p[synth_bowed_string::MUTE].clamp(0.0, 1.0);
        let ens_size = self.last_ensemble_size.max(1) as f32;
        let p_body_mix = p[synth_bowed_string::BODY_MIX].clamp(0.0, 1.0);

        // Energy-conserving ensemble gain normalization (`1 / sqrt(N)` with slight fullness boost).
        let ens_norm = 1.0 / ens_size.powf(0.52);

        // Precompute bridge polarization rotation matrix.
        let cos_pol = fam.pol_coupling.cos();
        let sin_pol = fam.pol_coupling.sin();

        // Effective driving-point impedance combining transverse + torsional compliance.
        let z0 = fam.z_trans;
        let zt = z0 * fam.tors_z_ratio;
        let inv_2z0 = 0.5 / z0;
        let inv_2zt = 0.5 / zt;
        let z_eff = 1.0 / (2.0 * (inv_2z0 + inv_2zt));

        let mut out_l = 0.0_f32;
        let mut out_r = 0.0_f32;

        // Precompute tick-invariant filter & bow-junction constants ONCE per tick!
        let rad_hp_a = (-TAU * fam.rad_hp_hz / f64::from(rate)).exp() as f32;
        let mute_lp_a = (1.0 - (-TAU * fam.mute_lp_hz / f64::from(rate)).exp()) as f32;
        // Let natural upper horsehair air (`4..14 kHz`) breathe cleanly!
        let out_lp_hz = (p_bright * 2.8).clamp(6200.0, (f64::from(rate) * 0.45).min(15_500.0));
        let out_lp_a = (1.0 - (-TAU * out_lp_hz / f64::from(rate)).exp()) as f32;
        // High-frequency acoustic bridge radiativity shelf (`> 2.2 kHz` for violin, `> 1.1 kHz` cello)
        let shelf_hz = match fam_idx {
            0 => 2200.0_f64,
            1 => 1700.0,
            2 => 1150.0,
            _ => 650.0,
        };
        let bright_shelf_a = (1.0 - (-TAU * shelf_hz / f64::from(rate)).exp()) as f32;
        // Direct bow-hair rosin air shimmer band (1.9..12.0 kHz)
        let air_lp_a = (1.0 - (-TAU * 12_000.0 / f64::from(rate)).exp()) as f32;
        let air_hp_a = (1.0 - (-TAU * 1900.0 / f64::from(rate)).exp()) as f32;
        // Wooden cavity anti-nasal scoop (stronger cut kills harmonium/oboe/accordion honk!)
        let scoop_hz = match fam_idx {
            0 => 1020.0_f64,
            1 => 760.0,
            2 => 420.0,
            _ => 240.0,
        };
        let scoop_g = (std::f64::consts::PI * scoop_hz / f64::from(rate)).tan() as f32;
        let scoop_k = 0.92_f32;
        let scoop_a1 = 1.0 / (1.0 + scoop_g * (scoop_g + scoop_k));
        let scoop_a2 = scoop_g * scoop_a1;
        let scoop_a3 = scoop_g * scoop_a2;

        let bow_slew = (1.0 - (-1.0 / (0.0014 * f64::from(rate))).exp()) as f32;
        let ribbon_a = 1.0 - (-TAU * 16_500.0 / os_rate).exp();
        let noise_lp_a = (1.0 - (-TAU * 7800.0 / os_rate).exp()) as f32;
        let noise_hp_a = (1.0 - (-TAU * 1200.0 / os_rate).exp()) as f32;
        let cool_step = (28.0 / os_rate) as f32;
        let heat_step = (160.0 / os_rate) as f32;
        let catch_window_samples = (rate * 0.0035) as u32;

        let expr_snapshot = self.expr;
        let cc1 = if self.has_cc1 != 0 {
            f64::from(self.cc1_mod)
        } else {
            -1.0
        };
        let cc11 = if self.has_cc11 != 0 {
            f64::from(self.cc11_expr)
        } else {
            1.0
        };
        let cc74 = if self.has_cc74 != 0 {
            f64::from(self.cc74_bright)
        } else {
            -1.0
        };
        let bend_st = f64::from(self.pitch_bend_st);

        for slot in &mut self.slots {
            if slot.core.active == 0 {
                continue;
            }
            if slot.core.delay_countdown > 0 {
                slot.core.delay_countdown -= 1;
                continue;
            }

            slot.ensure_corpus(fam_idx, rate);

            let v_ex = &expr_snapshot[slot.core.voice_slot as usize % 16];

            // Advance continuous NoteGlide smoothly.
            if slot.core.glide_remaining > 0 {
                slot.core.pitch_midi += (slot.core.target_midi - slot.core.pitch_midi)
                    / f64::from(slot.core.glide_remaining);
                slot.core.glide_remaining -= 1;
                if slot.core.glide_remaining == 0 {
                    slot.core.pitch_midi = slot.core.target_midi;
                }
            }

            let age_s = f64::from(slot.core.age_samples) / f64::from(rate);
            let rel_s = f64::from(slot.core.release_samples) / f64::from(rate);
            slot.core.age_samples = slot.core.age_samples.saturating_add(1);
            if slot.core.releasing != 0 {
                slot.core.release_samples = slot.core.release_samples.saturating_add(1);
            }

            // Resolve per-voice continuous expression + MIDI CC dynamics.
            let dyn_expr = if v_ex.has_expr != 0 {
                f64::from(v_ex.expression)
            } else if cc1 >= 0.0 {
                cc1
            } else {
                0.75
            };
            let dyn_press = if v_ex.has_press != 0 {
                f64::from(v_ex.pressure)
            } else {
                0.55
            };
            let dyn_bright = if v_ex.has_bright != 0 {
                f64::from(v_ex.brightness)
            } else if cc74 >= 0.0 {
                cc74
            } else {
                0.5
            };
            let dyn_vib = if v_ex.has_vib != 0 {
                f64::from(v_ex.vibrato)
            } else {
                1.0
            };

            // Nonlinear macro dynamic curve: warm & restrained at mp/mf, blazing harmonic bloom at ff!
            let vel = f64::from(slot.core.velocity);
            let raw_int = (vel * (0.38 + 0.72 * dyn_expr) * cc11).clamp(0.06, 1.4);
            let intensity = raw_int.powf(1.42);
            let art = slot.core.articulation;

            // Advance organic non-periodic human vibrato & multi-rate bow-arm drift!
            slot.core.drift_phase = (slot.core.drift_phase
                + TAU * (0.85 * f64::from(slot.core.vib_rate_scale)) / f64::from(rate))
                % (TAU * 100.0);
            let dp = slot.core.drift_phase;
            // Slow organic bow-arm phrasing meander (±10% speed & pressure breathing!)
            let bow_arm_drift = 1.0 + 0.065 * dp.sin() + 0.040 * (dp * 1.618).cos();
            // Non-periodic human vibrato rate wander (±11% organic rate inflection — zero LFO/theremin!)
            let vib_rate_wander = 1.0 + 0.08 * (dp * 0.73).sin() + 0.05 * (dp * 1.91).cos();
            let vib_rate = p_vib_rate * f64::from(slot.core.vib_rate_scale) * vib_rate_wander;
            slot.core.vib_phase = (slot.core.vib_phase + TAU * vib_rate / f64::from(rate)) % TAU;

            // Subtle human finger-landing pitch settle decaying exponentially over ~32 ms
            let pitch_pull_st = if age_s < 0.14 && slot.core.hit_pitch_pull.abs() > 1e-4 {
                f64::from(slot.core.hit_pitch_pull) * (-age_s / 0.028).exp()
            } else {
                0.0
            };

            if slot.loop_cache.valid == 0
                || (slot.core.age_samples & 15) == 1
                || slot.core.glide_remaining > 0
            {
                let vib_delay = match fam_idx {
                    0 => 0.22,
                    1 => 0.24,
                    2 => 0.26,
                    _ => 0.30,
                };
                let vib_ramp = ((age_s - vib_delay * 0.45) / (vib_delay * 1.45)).clamp(0.0, 1.0);
                let vib_smooth = vib_ramp * vib_ramp * (3.0 - 2.0 * vib_ramp);
                let vib_art_scale = match art {
                    1 | 4 => 0.0,
                    2 => 0.55,
                    3 => 0.20,
                    5 => 0.32,
                    _ => 1.0,
                };
                // Natural human vibrato: delayed, wandering, expressive (never mechanical sine LFO!)
                let vib_depth_breath = 0.72 + 0.34 * (dp * 0.53).sin() + 0.14 * (dp * 1.37).cos();
                let family_vib_st = match fam_idx {
                    0 => 0.28,
                    1 => 0.24,
                    2 => 0.22,
                    _ => 0.14,
                };
                let vib_wave = slot.core.vib_phase.sin() + 0.14 * (2.0 * slot.core.vib_phase).sin();
                let vib_st = vib_wave
                    * vib_smooth
                    * vib_art_scale
                    * vib_depth_breath
                    * p_vib_depth
                    * f64::from(slot.core.vib_depth_scale)
                    * dyn_vib
                    * (0.55 + 0.45 * dyn_expr)
                    * family_vib_st;

                let total_midi = slot.core.pitch_midi
                    + f64::from(slot.core.detune_cents) / 100.0
                    + f64::from(v_ex.tuning)
                    + bend_st
                    + vib_st
                    + pitch_pull_st;
                // The string plays the pitch asked for up to the shortest loop the waveguide
                // holds (16 oversampled frames), far above any family's written range.
                let freq_hz = (440.0 * 2.0_f64.powf((total_midi - 69.0) / 12.0))
                    .clamp(fam.min_hz, os_rate / 16.0);

                let high_reg = ((freq_hz / fam.min_hz).log2() / 3.5).clamp(0.0, 1.0);
                // Above the top of `high_reg` the string is so short that the playable bow
                // force window keeps sinking: halve the force per octave there, so the top
                // of the register stays in Helmholtz motion at the same bow-force settings.
                let force_scale = 0.5_f64.powf(((freq_hz / fam.min_hz).log2() - 3.5).max(0.0));
                let bright_beta = p_beta + (0.5 - dyn_bright) * 0.14 - high_reg * 0.025
                    + f64::from(slot.core.beta_offset)
                    + f64::from(slot.core.hit_beta_var);
                let beta = bright_beta.clamp(0.045, 0.28);

                // Shelved visco-thermal loop filter cutoff: the loop uses a 22% wet LP shelf
                // (`0.78*raw + 0.22*lp`), preserving razor-sharp Helmholtz sawtooth harmonics up to
                // 12 kHz instead of collapsing into a hollow pipe-organ sine/flute spectrum!
                let loop_lp_hz =
                    (p_bright * (0.65 + 0.70 * dyn_bright) * (0.85 + 0.25 * intensity))
                        .clamp(1200.0, (os_rate * 0.36).min(16_000.0));
                let a_bridge = (-TAU * loop_lp_hz / os_rate).exp();
                let a_nut = (-TAU * (loop_lp_hz * 1.4).min(os_rate * 0.42) / os_rate).exp();
                let a_tors = (-TAU * (loop_lp_hz * 0.50).min(os_rate * 0.35) / os_rate).exp();
                let disp_c = (fam.dispersion_c * (1.0 - 0.35 * high_reg)).clamp(0.02, 0.32);

                let w0 = TAU * freq_hz / os_rate;
                // Phase delay of the shelved losses `(1 - shelf)*1 + shelf*H_lp(w)` at the pitch.
                let shelf_b = if art == 4 { 0.48 } else { 0.24 };
                let shelf_n = if art == 4 { 0.42 } else { 0.18 };
                let tau_filters = shelved_one_pole_phase_delay(a_bridge, shelf_b, w0)
                    + shelved_one_pole_phase_delay(a_nut, shelf_n, w0)
                    + allpass1_phase_delay(disp_c, w0);

                let total_period = os_rate / freq_hz;
                let eff_delay = (total_period - tau_filters).max(6.0);
                let d_bridge_h = (eff_delay * beta).clamp(2.0, (BRIDGE_LEN - 5) as f64);
                let d_nut_h = (eff_delay - d_bridge_h).clamp(2.0, (NUT_LEN - 5) as f64);

                let eff_delay_v = (total_period / fam.pol_detune - tau_filters).max(6.0);
                let d_bridge_v = (eff_delay_v * beta).clamp(2.0, (BRIDGE_LEN - 5) as f64);
                let d_nut_v = (eff_delay_v - d_bridge_v).clamp(2.0, (NUT_LEN - 5) as f64);

                let d_tors = (total_period / fam.tors_speed_ratio
                    - one_pole_phase_delay(a_tors, w0))
                .clamp(2.0, (TORS_LEN - 5) as f64);

                slot.loop_cache = LoopCache {
                    valid: 1,
                    a_bridge,
                    a_nut,
                    a_tors,
                    disp_c,
                    d_bridge_h,
                    d_nut_h,
                    d_bridge_v,
                    d_nut_v,
                    d_tors,
                    high_reg,
                    beta,
                    force_scale,
                };
            }
            let lc = slot.loop_cache;
            let high_reg = lc.high_reg;
            let beta = lc.beta;

            let reg_v_scale = 1.0 - 0.06 * high_reg;
            let hit_var = f64::from(slot.core.hit_force_var);
            // Bow force sits inside Schelleng's playable window: below F_min (which grows as
            // beta^-2) the string slips more than once per period and jumps to its octave, above
            // F_max (beta^-1) it stops oscillating. The window's centre scales as beta^-1.5 and
            // its width shrinks with beta, so the bow-force, pressure-lane and per-hit factors
            // move the force within the window (a fourth root keeps their full range inside it)
            // rather than across its edges.
            let base_v_bow = (0.095 + 0.175 * intensity) * p_speed * reg_v_scale * bow_arm_drift;
            let window_pos = (p_force * (0.76 + 0.48 * dyn_press) * hit_var)
                .max(0.0)
                .powf(0.25);
            let schelleng_f = z0
                * base_v_bow
                * SCHELLENG_CENTRE
                * (beta / 0.125).powf(-1.5)
                * window_pos
                * lc.force_scale;

            // Track transient bow-catch rosin scrape (Guettler bow-hair bite at onset & reversals!)
            let mut trem_damp_pulse = 0.0_f64;
            let mut trem_amp_mod = 1.0_f32;
            let mut catch_scrape = 0.0_f32;
            let (target_v_bow, target_force, extra_rosin) = if art == 4 {
                (0.0, 0.0, 0.0)
            } else if art == 1 {
                // Spiccato: unmistakable DOWN-BOW (heavier frog dig + wood tap) vs UP-BOW (crisp light tip rebound)!
                let is_down = slot.core.bow_sign > 0.0;
                let bow_dir_weight = if is_down { 1.24 } else { 0.78 };
                let bow_dir_len = if is_down { 1.18 } else { 0.82 };
                let contact_s = match fam_idx {
                    0 => 0.030,
                    1 => 0.034,
                    2 => 0.040,
                    _ => 0.048,
                } * (0.82 + 0.34 * vel)
                    * (0.88 + 0.24 * hit_var)
                    * bow_dir_len;
                if age_s < contact_s && slot.core.releasing == 0 {
                    let u = (age_s / contact_s).clamp(0.0, 1.0);
                    let f_env = if u < 0.12 {
                        (u / 0.12).sqrt()
                    } else {
                        ((1.0 - u) / 0.88).powf(0.75)
                    };
                    let v_env = if u < 0.20 {
                        u / 0.20
                    } else {
                        ((1.0 - u) / 0.80).powf(0.55)
                    };
                    catch_scrape =
                        ((if is_down { 2.2 } else { 1.5 }) * (-age_s / 0.012).exp()) as f32;
                    let v = base_v_bow * 1.65 * bow_dir_weight * (0.35 + 0.65 * v_env);
                    let f = schelleng_f * 1.52 * bow_dir_weight * f_env;
                    (v * f64::from(slot.core.bow_sign), f, 0.50 * f_env)
                } else {
                    (0.0, 0.0, 0.0)
                }
            } else if art == 2 {
                // Marcato / Sforzando: fierce pre-loaded static-friction rosin dig -> explosive bloom!
                if slot.core.releasing == 0 {
                    let bite_s = 0.018 + 0.008 * fam_idx as f64;
                    let env_v = if age_s < 0.005 {
                        0.15 + 0.85 * (age_s / 0.005)
                    } else if age_s < bite_s * 3.5 {
                        1.72 - 0.72 * ((age_s - 0.005) / (bite_s * 3.5 - 0.005)).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    let env_f = if age_s < bite_s {
                        1.95
                    } else {
                        1.0 + 0.95 * (-(age_s - bite_s) / 0.040).exp()
                    };
                    let bite_rosin = 0.62 * (-age_s / 0.024).exp();
                    catch_scrape = (2.6 * (-age_s / 0.020).exp()) as f32;
                    (
                        base_v_bow * env_v * f64::from(slot.core.bow_sign),
                        schelleng_f * env_f,
                        bite_rosin,
                    )
                } else {
                    let lift = (-rel_s / 0.032).exp();
                    (
                        base_v_bow * 0.45 * lift * f64::from(slot.core.bow_sign),
                        schelleng_f * lift * lift,
                        0.0,
                    )
                }
            } else if art == 3 {
                // Tremolo: 100% ASYNCHRONOUS boiling unmeasured bow reversals across section players!
                // Softer per-player dip (`0.68..1.16`, zero helicopter AM chopper!) + intense incoherent
                // bow-reversal horsehair friction bursts so 14 violins sum into a continuous boiling shimmer!
                let prev_half = (slot.core.trem_phase / std::f64::consts::PI).floor() as i64;
                let trem_hz = f64::from(slot.core.trem_stroke_rate) * (0.95 + 0.22 * vel);
                slot.core.trem_phase += TAU * trem_hz / f64::from(rate);
                let new_half = (slot.core.trem_phase / std::f64::consts::PI).floor() as i64;
                if new_half != prev_half {
                    slot.core.rng = slot.core.rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    let jitter = ((slot.core.rng >> 16) as f32 / 65535.0) * 0.38 - 0.19;
                    slot.core.trem_stroke_rate =
                        (slot.core.trem_rate_hz * (1.0 + jitter)).clamp(7.5, 16.5);
                }
                if slot.core.trem_phase > TAU * 64.0 {
                    slot.core.trem_phase -= TAU * 64.0;
                }

                let stroke_u = (slot.core.trem_phase / std::f64::consts::PI).fract();
                let dir = if (new_half & 1) == 0 { 1.0 } else { -1.0 };
                let atk = (age_s / 0.022).clamp(0.0, 1.0);
                let (v_prof, f_prof, stop_damp, rip_scrape, stroke_env) = if stroke_u < 0.18 {
                    (0.08, 1.28, 0.14, 1.25, 0.68 + 0.14 * (stroke_u / 0.18))
                } else if stroke_u < 0.45 {
                    let r = (stroke_u - 0.18) / 0.27;
                    (
                        0.55 + 0.95 * r,
                        1.50 - 0.35 * r,
                        0.015 * (1.0 - r),
                        4.6 * (1.0 - 0.55 * r),
                        0.82 + 0.36 * r,
                    )
                } else {
                    let r = (stroke_u - 0.45) / 0.55;
                    (
                        1.38 * (1.0 - 0.40 * r),
                        1.05 * (1.0 - 0.22 * r),
                        0.0,
                        1.15,
                        1.18 * (1.0 - 0.28 * r),
                    )
                };
                trem_damp_pulse = stop_damp;
                trem_amp_mod = stroke_env as f32;
                catch_scrape = (rip_scrape * atk) as f32;
                if slot.core.releasing == 0 {
                    (
                        base_v_bow * 1.24 * v_prof * dir * atk * f64::from(slot.core.bow_sign),
                        schelleng_f * f_prof * atk,
                        0.45 + 0.45 * (rip_scrape / 4.6),
                    )
                } else {
                    let lift = (-rel_s / 0.045).exp();
                    (
                        base_v_bow * v_prof * dir * lift * f64::from(slot.core.bow_sign),
                        schelleng_f * 0.75 * lift,
                        0.0,
                    )
                }
            } else if art == 5 {
                let is_down = slot.core.bow_sign > 0.0;
                let dir_w = if is_down { 1.10 } else { 0.92 };
                let atk_s = fam.attack_s * 0.26;
                if slot.core.releasing == 0 {
                    let atk = (age_s / atk_s).clamp(0.0, 1.0);
                    let f_lead = (age_s / (atk_s * 0.50)).clamp(0.0, 1.0);
                    catch_scrape = (1.45 * dir_w * (-age_s / 0.016).exp()) as f32;
                    (
                        base_v_bow
                            * 1.16
                            * dir_w
                            * (0.15 + 0.85 * atk)
                            * f64::from(slot.core.bow_sign),
                        schelleng_f * 1.18 * dir_w * (0.35 + 0.65 * f_lead),
                        0.34 * (-age_s / 0.018).exp(),
                    )
                } else {
                    let lift = (-rel_s / 0.028).exp();
                    (
                        base_v_bow * 0.5 * lift * f64::from(slot.core.bow_sign),
                        schelleng_f * lift * lift,
                        0.0,
                    )
                }
            } else {
                // 0: Legato / Sustain — Guettler bow-hair catch + living intra-note bow-arm phrasing bloom!
                let atk_s = fam.attack_s * (1.16 - 0.46 * vel);
                if slot.core.releasing == 0 {
                    let v_atk = (age_s / atk_s.max(0.022)).clamp(0.0, 1.0);
                    let v_shaped = v_atk * v_atk * (3.0 - 2.0 * v_atk);
                    let f_atk = (age_s / (atk_s * 0.52).max(0.012)).clamp(0.0, 1.0);
                    let f_shaped = f_atk.sqrt();
                    // Natural intra-note bow-arm bloom: rises gently into the heart of the note instead of
                    // sitting like a frozen organ plateau!
                    let phrase_bloom = 0.84 + 0.24 * (1.0 - (-age_s / 0.36).exp());
                    catch_scrape = ((0.75 + 0.95 * vel) * (-age_s / 0.026).exp()) as f32;
                    let catch_rosin = (0.30 + 0.28 * vel) * (-age_s / 0.030).exp();
                    // Staggered free-bowing reversals on long ensemble holds (> 1.4s)
                    let bow_breath = if ens_size > 1.5 && age_s > 1.2 {
                        let turn_period = 1.9 + 0.7 * f64::from(slot.core.vib_rate_scale);
                        let ph = ((age_s - 1.2) / turn_period).fract();
                        if ph < 0.08 {
                            let u = ph / 0.08;
                            1.0 - 0.36 * (std::f64::consts::PI * u).sin()
                        } else {
                            1.0
                        }
                    } else {
                        1.0
                    };
                    (
                        base_v_bow
                            * (0.06 + 0.94 * v_shaped)
                            * phrase_bloom
                            * bow_breath
                            * f64::from(slot.core.bow_sign),
                        schelleng_f
                            * (0.30 + 0.70 * f_shaped)
                            * phrase_bloom
                            * (0.82 + 0.18 * bow_breath),
                        catch_rosin,
                    )
                } else {
                    let lift = (-rel_s / 0.055).exp();
                    (
                        base_v_bow * 0.38 * lift * f64::from(slot.core.bow_sign),
                        schelleng_f * lift * lift,
                        0.0,
                    )
                }
            };

            // Smooth bow force/velocity lightly to prevent step clicks.
            slot.core.bow_vel_smooth += (target_v_bow as f32 - slot.core.bow_vel_smooth) * bow_slew;
            slot.core.bow_force_smooth +=
                (target_force as f32 - slot.core.bow_force_smooth) * bow_slew;

            let a_bridge = lc.a_bridge;
            let a_nut = lc.a_nut;
            let a_tors = lc.a_tors;
            let disp_c = lc.disp_c;
            let d_bridge_h = lc.d_bridge_h;
            let d_nut_h = lc.d_nut_h;
            let d_bridge_v = lc.d_bridge_v;
            let d_nut_v = lc.d_nut_v;
            let d_tors = lc.d_tors;

            // Reflection damping: slightly faster natural decay after bow lifts on spiccato/release,
            // long ringing decay on pizzicato!
            let base_r = fam.base_reflect;
            let r_bridge = if art == 4 {
                if slot.core.releasing != 0 {
                    (base_r - 0.025 * (rel_s / 0.15).clamp(0.0, 1.0)).max(0.92)
                } else {
                    base_r.min(0.9965)
                }
            } else if slot.core.releasing != 0 {
                let damp = (rel_s / fam.release_s).clamp(0.0, 1.0);
                (base_r - 0.018 * damp).max(0.94)
            } else if art == 1 && (slot.core.bow_force_smooth < 0.012 || slot.core.releasing != 0) {
                // Crisp spiccato bounce lift-off: faster free-string damping keeps 16th-note
                // cello/bass ostinatos razor-clean with air between every stroke!
                let spicc_damp = if fam_idx >= 2 { 0.044 } else { 0.032 };
                (base_r - spicc_damp).max(0.92)
            } else {
                (base_r - trem_damp_pulse).max(0.76)
            };
            let r_nut = (r_bridge + 0.004).min(0.998);

            let rosin_amt = (p_rosin * (0.45 + 0.9 * dyn_bright) + extra_rosin).clamp(0.0, 1.0);

            let v_bow_now = f64::from(slot.core.bow_vel_smooth);
            let force_now = f64::from(slot.core.bow_force_smooth);

            // Run 2× oversampled coupled transverse (H+V) + torsional waveguide loop!
            let mut bridge_accum = 0.0_f32;
            let shelf_b = if art == 4 { 0.48 } else { 0.24 };
            let shelf_n = if art == 4 { 0.42 } else { 0.18 };
            let catch_gain = match art {
                1 | 2 => 0.065, // Spiccato / Marcato: instant crisp rosin catch
                3 => 0.045,     // Tremolo: rapid re-catch
                5 => 0.036,     // Detaché: quick clean catch
                _ => 0.018,     // Legato: smooth warm catch
            };
            for _ in 0..os_factor {
                let wb = slot.core.wb as usize;
                let wn = slot.core.wn as usize;
                let wt = slot.core.wt as usize;

                // 1. Read incoming waves from bridge, nut, and torsional loop
                let bh_raw = f64::from(read_cubic(&slot.bridge_h, wb, BRIDGE_MASK, d_bridge_h));
                let nh_raw = f64::from(read_cubic(&slot.nut_h, wn, NUT_MASK, d_nut_h));
                let bv_raw = f64::from(read_cubic(&slot.bridge_v, wb, BRIDGE_MASK, d_bridge_v));
                let nv_raw = f64::from(read_cubic(&slot.nut_v, wn, NUT_MASK, d_nut_v));
                let tors_raw = f64::from(read_cubic(&slot.tors, wt, TORS_MASK, d_tors));

                // 2. Shelved visco-thermal bridge & nut reflection filtering (keeps Helmholtz corner sharp!)
                let lp_bh_state = (1.0 - a_bridge) * bh_raw + a_bridge * f64::from(slot.core.lp_bh);
                slot.core.lp_bh = lp_bh_state as f32;
                let lp_bh = (1.0 - shelf_b) * bh_raw + shelf_b * lp_bh_state;

                let lp_nh_state = (1.0 - a_nut) * nh_raw + a_nut * f64::from(slot.core.lp_nh);
                slot.core.lp_nh = lp_nh_state as f32;
                let lp_nh = (1.0 - shelf_n) * nh_raw + shelf_n * lp_nh_state;

                let lp_bv_state = (1.0 - a_bridge) * bv_raw + a_bridge * f64::from(slot.core.lp_bv);
                slot.core.lp_bv = lp_bv_state as f32;
                let lp_bv = (1.0 - shelf_b) * bv_raw + shelf_b * lp_bv_state;

                let lp_nv_state = (1.0 - a_nut) * nv_raw + a_nut * f64::from(slot.core.lp_nv);
                slot.core.lp_nv = lp_nv_state as f32;
                let lp_nv = (1.0 - shelf_n) * nv_raw + shelf_n * lp_nv_state;

                let lp_t = (1.0 - a_tors) * tors_raw + a_tors * f64::from(slot.core.lp_tors);
                slot.core.lp_tors = lp_t as f32;

                // 3. Energy-preserving dual-polarization rotation: forward at the bridge and back
                // at the nut. Energy still moves between the planes along the string (the bow
                // drives only one of them), but a round trip does not rotate: a net rotation by
                // `pol_coupling` would split the string's modes by +-pol_coupling / 2pi of a
                // period (about 15 cents for the violin), and the bow locks onto either one.
                let rb_h = -r_bridge * (cos_pol * lp_bh - sin_pol * lp_bv);
                let rb_v = -r_bridge * (sin_pol * lp_bh + cos_pol * lp_bv);
                let (lp_nh, lp_nv) = (
                    cos_pol * lp_nh + sin_pol * lp_nv,
                    -sin_pol * lp_nh + cos_pol * lp_nv,
                );

                // 4. Stiffness allpass dispersion at the nut reflection
                let nut_in_h = -r_nut * lp_nh;
                let ap_h = disp_c * nut_in_h + f64::from(slot.core.ap_h_x)
                    - disp_c * f64::from(slot.core.ap_h_y);
                slot.core.ap_h_x = nut_in_h as f32;
                slot.core.ap_h_y = ap_h as f32;

                let nut_in_v = -r_nut * lp_nv;
                let ap_v = disp_c * nut_in_v + f64::from(slot.core.ap_v_x)
                    - disp_c * f64::from(slot.core.ap_v_y);
                slot.core.ap_v_x = nut_in_v as f32;
                slot.core.ap_v_y = ap_v as f32;

                let v_bh_in = rb_h;
                let v_nh_in = ap_h;
                let v_bv_in = rb_v;
                let v_nv_in = ap_v;
                let v_t_in = -fam.tors_loss * lp_t;

                // 5. Excitation: either fleshy-finger Pizzicato OR Thermal-Rosin Bow Junction
                let (dv_h, dv_v, dv_t) = if art == 4 {
                    if slot.core.pluck_pos < slot.core.pluck_len {
                        let u = f64::from(slot.core.pluck_pos) / f64::from(slot.core.pluck_len);
                        slot.core.pluck_pos += 1;
                        // Fleshy fingertip release: soft rounded pad heavily lowpassed (~750 Hz @ 96 kHz OS)
                        // ZERO metallic harpsichord/banjo ping!
                        let raw_pulse = (std::f64::consts::PI * u).sin().powf(2.0);
                        let drive = (0.28 + 0.48 * vel) * raw_pulse;
                        slot.core.pluck_lp += (drive as f32 - slot.core.pluck_lp) * 0.048;
                        let warm = f64::from(slot.core.pluck_lp);
                        (warm * 0.65, warm * 0.78, 0.0)
                    } else {
                        (0.0, 0.0, 0.0)
                    }
                } else {
                    let catch_seed = if (slot.core.age_samples < catch_window_samples
                        || trem_damp_pulse > 0.05)
                        && force_now > 0.01
                    {
                        slot.core.rng =
                            slot.core.rng.wrapping_mul(1664525).wrapping_add(1013904223);
                        let n = (slot.core.rng as i32) as f64 * (1.0 / 2147483648.0);
                        n * catch_gain * v_bow_now.abs().max(0.08)
                    } else {
                        0.0
                    };

                    let v_surf_h = v_bh_in + v_nh_in + v_t_in + catch_seed;
                    let f_raw = solve_thermal_bow(
                        &mut slot.core,
                        v_surf_h,
                        v_bow_now,
                        force_now,
                        z_eff,
                        rosin_amt,
                        noise_lp_a,
                        noise_hp_a,
                        cool_step,
                        heat_step,
                    );
                    let f_bow = f64::from(slot.core.f_bow_smooth)
                        + ribbon_a * (f_raw - f64::from(slot.core.f_bow_smooth));
                    slot.core.f_bow_smooth = f_bow as f32;

                    let dvh = (f_bow * inv_2z0).clamp(-1.8, 1.8);
                    let dvt = (f_bow * inv_2zt).clamp(-1.0, 1.0);
                    let dvv = dvh * 0.04;
                    (dvh, dvv, dvt)
                };

                // 6. Write outgoing traveling waves into delay lines (with soft stability clamp)
                let next_wb = (wb + 1) & BRIDGE_MASK;
                let next_wn = (wn + 1) & NUT_MASK;
                let next_wt = (wt + 1) & TORS_MASK;

                let out_bh = (v_nh_in + dv_h).clamp(-2.5, 2.5);
                let out_nh = (v_bh_in + dv_h).clamp(-2.5, 2.5);
                let out_bv = (v_nv_in + dv_v).clamp(-2.5, 2.5);
                let out_nv = (v_bv_in + dv_v).clamp(-2.5, 2.5);
                let out_t = (v_t_in + dv_t).clamp(-1.5, 1.5);

                slot.bridge_h[next_wb] = out_bh as f32;
                slot.nut_h[next_wn] = out_nh as f32;
                slot.bridge_v[next_wb] = out_bv as f32;
                slot.nut_v[next_wn] = out_nv as f32;
                slot.tors[next_wt] = out_t as f32;

                slot.core.wb = next_wb as u32;
                slot.core.wn = next_wn as u32;
                slot.core.wt = next_wt as u32;

                // Bridge driving force output = weighted sum of horizontal + vertical bridge waves
                // (plus subtle vertical pizzicato punch).
                let bridge_sig = if art == 4 {
                    (lp_bh * 0.62 + lp_bv * 0.55) as f32
                } else {
                    (lp_bh * 0.78 + lp_bv * 0.28) as f32
                };
                bridge_accum += bridge_sig;
            }

            // Downsample 2× average to base rate.
            let mut y = bridge_accum / os_factor as f32;
            if !y.is_finite() {
                y = 0.0;
                slot.clear_lines();
            }

            // Radiation high-pass (DC removal & body air cutoff).
            let hp = rad_hp_a * (slot.core.rad_hp_y + y - slot.core.rad_hp_x);
            slot.core.rad_hp_x = y;
            slot.core.rad_hp_y = hp;
            y = hp;

            // 4-stage cascaded per-player wooden-plate allpass phase disperser:
            // scrambles raw Helmholtz sawtooth harmonic alignment into velvety spruce radiation
            // AND eliminates mono comb-phasing across 14 violins!
            for k in 0..4 {
                let c = slot.core.wood_ap_c[k];
                let x_in = y;
                let y_out = c * x_in + slot.core.wood_ap_x[k] - c * slot.core.wood_ap_y[k];
                slot.core.wood_ap_x[k] = x_in;
                slot.core.wood_ap_y[k] = y_out;
                y = y_out;
            }

            // Wooden cavity anti-nasal scoop (gentle -28% preserves fundamental body warmth).
            let sv3 = y - slot.core.scoop_s2;
            let sv1 = scoop_a1 * slot.core.scoop_s1 + scoop_a2 * sv3;
            let sv2 = slot.core.scoop_s2 + scoop_a2 * slot.core.scoop_s1 + scoop_a3 * sv3;
            slot.core.scoop_s1 = 2.0 * sv1 - slot.core.scoop_s1;
            slot.core.scoop_s2 = 2.0 * sv2 - slot.core.scoop_s2;
            y -= sv1 * (0.28 * p_body_mix);

            // Per-player 4-mode wooden corpus resonator (`A0`, `B1-`, `B1+`, Bridge Hill)
            // using trapezoidal SVF bandpass filters.
            let mut corpus_sum = 0.0_f32;
            for m in 0..4 {
                let g = slot.corpus_g.0[m];
                let k = slot.corpus_k.0[m];
                let a1 = 1.0 / (1.0 + g * (g + k));
                let a2 = g * a1;
                let a3 = g * a2;
                let s1 = slot.core.mode_s1[m];
                let s2 = slot.core.mode_s2[m];
                let v3 = y - s2;
                let v1 = a1 * s1 + a2 * v3;
                let v2 = s2 + a2 * s1 + a3 * v3;
                slot.core.mode_s1[m] = 2.0 * v1 - s1;
                slot.core.mode_s2[m] = 2.0 * v2 - s2;
                let m_gain = if m == 3 {
                    let pizz_cut = if art == 4 { 0.14 } else { 1.0 };
                    slot.corpus_gain.0[m] * (1.0 - 0.85 * p_mute) * pizz_cut
                } else if art == 4 {
                    slot.corpus_gain.0[m] * 2.8
                } else {
                    slot.corpus_gain.0[m]
                };
                corpus_sum += v1 * m_gain;
            }
            y = y * (1.0 - 0.52 * p_body_mix) + corpus_sum * p_body_mix;

            // Gentle acoustic bridge-radiativity air shelf (golden orchestral balance, zero 3 kHz oboe spike!)
            slot.core.bright_shelf_lp += (y - slot.core.bright_shelf_lp) * bright_shelf_a;
            let hi_part = y - slot.core.bright_shelf_lp;
            let shelf_boost = if art == 4 {
                -0.55 // Pizzicato: warm fleshy finger pad rolls off brittle/plasticky highs!
            } else {
                let ens_air = if ens_size > 1.5 { 0.18 } else { 0.0 };
                (0.18 + ens_air + 0.26 * dyn_bright as f32) * (1.0 - 0.90 * p_mute)
            };
            y += hi_part * shelf_boost;

            // Direct slip-gated horsehair bow-air shimmer & Guettler bow-catch scrape (`1.9..12.0 kHz`):
            if art != 4 && slot.core.bow_force_smooth > 0.008 {
                slot.core.rng = slot.core.rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let w = (slot.core.rng as i32) as f32 * (1.0 / 2147483648.0);
                slot.core.air_lp += (w - slot.core.air_lp) * air_lp_a;
                slot.core.air_hp += (slot.core.air_lp - slot.core.air_hp) * air_hp_a;
                let air_band = slot.core.air_lp - slot.core.air_hp;
                let slip_drive = (slot.core.bow_vel_smooth.abs() * 1.25
                    + slot.core.last_slip.abs() * 0.40
                    + catch_scrape * 0.32)
                    .min(1.8);
                let air_lvl = (0.11
                    * (0.45 + p_rosin as f32 * 0.95)
                    * (0.45 + 0.90 * dyn_bright as f32)
                    * (1.0 - 0.65 * p_mute)
                    * (1.0 + catch_scrape * 2.0))
                    * slip_drive
                    * slot.core.bow_force_smooth.sqrt().min(1.5);
                y += air_band * air_lvl;
            } else if art == 4 && age_s < 0.022 {
                // Deep fleshy fingertip + hollow wooden box resonance thump right at pizzicato release!
                let thump = (-(age_s as f32) / 0.0075).exp() * (slot.core.velocity * 0.36);
                let body_hit = slot.core.mode_s1[0] * 0.85 + thump * (age_s as f32 * 380.0).sin();
                y += body_hit * 0.72;
            }

            // Con Sordino bridge-mute lowpass & smooth high-frequency air polish.
            slot.core.mute_lp += (y - slot.core.mute_lp) * mute_lp_a;
            y = y * (1.0 - p_mute) + slot.core.mute_lp * p_mute;

            slot.core.out_lp += (y - slot.core.out_lp) * out_lp_a;
            y = slot.core.out_lp;

            // Subtle natural amplitude vibrato shimmer & physical tremolo stroke modulation
            let vib_amp_mod = if art == 0 && p_vib_depth > 0.05 {
                1.0 + 0.055 * (slot.core.vib_phase.sin() as f32) * (p_vib_depth as f32)
            } else if art == 3 {
                trem_amp_mod
            } else {
                1.0
            };

            // LINEAR headroom protection (zero square-wave clipping of the Helmholtz sawtooth!)
            let voiced = linear_headroom_limit(y * 1.45) * vib_amp_mod * v_ex.volume * ens_norm;

            // Track energy for automatic voice retirement after release/spiccato/pizzicato decay.
            slot.core.env_energy = slot.core.env_energy * 0.996 + voiced.abs() * 0.004;
            let max_ring_s = if art == 4 { 3.2 } else { fam.release_s * 3.8 };
            let can_retire = (slot.core.releasing != 0 && rel_s > 0.06)
                || (art == 1 && age_s > 0.14)
                || (art == 4 && age_s > 0.18);
            if can_retire && (slot.core.env_energy < 1.5e-5 || rel_s > max_ring_s) {
                slot.core.active = 0;
                continue;
            }

            // Equal-power stereo desk pan (per-player arc + per-voice pan).
            let pan = (slot.core.pan_pos + v_ex.pan).clamp(-1.0, 1.0);
            let angle = (pan + 1.0) * std::f32::consts::FRAC_PI_4;
            out_l += voiced * angle.cos();
            out_r += voiced * angle.sin();
        }

        [out_l * master_gain, out_r * master_gain]
    }
}
