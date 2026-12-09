//! Scoring-stage orchestral acoustics kernel (`fx.stage`).
//!
//! Models a large timber-and-stone orchestral scoring stage with:
//! - Physical 2D stage seating `(stage_x, stage_y)` scaled by `room_size`
//! - Pre-TOA sub-145 Hz Linkwitz-Riley mono coherence so off-center low
//!   instruments remain phase-locked with zero stereo bass cancellation
//! - Time-aligned coherent direct placement (Spot + Decca Tree direct with
//!   head-scale ITD/ILD) paired with allpass-decorrelated Decca Tree and
//!   Wide Outrigger room pickup
//! - 8 image-source early reflections with 2-pole HF absorption, progressive
//!   damping above 40 ms, and stereo 2-stage allpass diffusion
//! - Room-scaled pre-delayed, LFO-modulated 8-channel Householder FDN late hall
//!   with dual-band RT60 damping

use crate::{
    engine::{Engine, Unit},
    processor::db_gain,
    state::{Derived, State},
};
use muz_rt::{SnapshotError, SnapshotReader, SnapshotWriter};
use muz_types::NodeId;
use muz_types::devices::param::fx_stage;
use std::f64::consts::{PI, TAU};

/// 8192-sample ring buffers for hi-band direct arrival & image-source ERs (~170 ms @ 48 kHz).
const STAGE_BUF_LEN: usize = 8192;
const STAGE_BUF_MASK: usize = STAGE_BUF_LEN - 1;

/// Mutually prime FDN delay lengths (samples at 48 kHz) tuned for a grand scoring stage.
const FDN_BASE_DELAYS: [f32; 8] = [
    1559.0, 1789.0, 2027.0, 2293.0, 2579.0, 2879.0, 3191.0, 3539.0,
];
const DIFF_BASE_DELAYS: [f32; 4] = [137.0, 193.0, 257.0, 331.0];

/// Mutually prime 2-stage allpass diffuser lengths (samples at 48 kHz) for
/// Decca Tree room pickup, Wide Outriggers, and Early Reflections.
/// Tuned to avoid tubular 500 Hz–1.5 kHz coloration on dry percussive plucks.
const TREE_DIFF_L: [f32; 2] = [163.0, 293.0];
const TREE_DIFF_R: [f32; 2] = [191.0, 331.0];
const OUT_DIFF_L: [f32; 2] = [227.0, 401.0];
const OUT_DIFF_R: [f32; 2] = [257.0, 443.0];
const ER_DIFF_L: [f32; 2] = [191.0, 313.0];
const ER_DIFF_R: [f32; 2] = [223.0, 353.0];

/// 8 quadrature/coprime slow LFO rates (0.18..0.53 Hz) and modulation depths
/// (±6..14 samples at 48 kHz) to break stationary metallic FDN eigenmodes
/// without audible pitch shimmer.
const FDN_LFO_HZ: [f64; 8] = [0.18, 0.23, 0.29, 0.34, 0.39, 0.43, 0.48, 0.53];
const FDN_LFO_INIT_PHASE: [f64; 8] = [0.0, 0.125, 0.25, 0.375, 0.5, 0.625, 0.75, 0.875];
const FDN_LFO_DEPTH_48K: [f32; 8] = [6.5, 8.0, 9.5, 11.0, 12.0, 13.0, 13.5, 14.0];

#[derive(Default)]
struct DelayLine {
    samples: Vec<f32>,
    cursor: u32,
}

impl DelayLine {
    fn reset(&mut self, len: usize) {
        self.samples.resize(len.max(4), 0.0);
        self.samples.fill(0.0);
        self.cursor = 0;
    }

    #[inline(always)]
    fn read(&self, back: usize) -> f32 {
        let len = self.samples.len();
        self.samples[(self.cursor as usize + len - back.min(len - 1)) % len]
    }

    #[inline(always)]
    fn read_frac(&self, back: f32) -> f32 {
        let len = self.samples.len();
        let max_d = (len.saturating_sub(2)).max(1) as f32;
        let d = back.clamp(1.0, max_d);
        let i = d.floor() as usize;
        let frac = d - i as f32;
        let cur = self.cursor as usize;
        let a = self.samples[(cur + len - i) % len];
        let b = self.samples[(cur + len - i - 1) % len];
        a + frac * (b - a)
    }

    #[inline(always)]
    fn push(&mut self, v: f32) {
        let len = self.samples.len();
        self.samples[self.cursor as usize % len] = v;
        self.cursor = ((self.cursor as usize + 1) % len) as u32;
    }
}

impl State for DelayLine {
    const SIZE: usize = 0;
    fn bytes(&self) -> usize {
        self.samples.bytes() + self.cursor.bytes()
    }
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        self.samples.encode(w)?;
        self.cursor.encode(w)?;
        Ok(())
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.samples.decode(r)?;
        self.cursor.decode(r)?;
        Ok(())
    }
}

#[inline(always)]
fn read_linear_pow2(buf: &[f32], cursor: usize, delay: f32) -> f32 {
    let d = delay.clamp(1.0, (STAGE_BUF_LEN - 3) as f32);
    let i = d.floor() as usize;
    let frac = d - i as f32;
    let a = buf[(cursor.wrapping_sub(i)) & STAGE_BUF_MASK];
    let b = buf[(cursor.wrapping_sub(i + 1)) & STAGE_BUF_MASK];
    a + frac * (b - a)
}

#[inline(always)]
fn allpass_tick(line: &mut DelayLine, x: f32, g: f32) -> f32 {
    let delayed = line.read(line.samples.len() - 1);
    let y = delayed - g * x;
    line.push(x + g * y);
    y
}

/// 2-pole Linkwitz-Riley TPT crossover split: returns `(lp2, -hp2)` so that
/// `lp2 + (-hp2)` is an exact unit-magnitude 1st-order allpass everywhere.
#[inline(always)]
fn lr2_split(state: &mut [f32; 3], x: f32, g_coeff: f32) -> (f32, f32) {
    let v1 = (x - state[0]) * g_coeff;
    let lp1 = v1 + state[0];
    state[0] = lp1 + v1;
    let hp1 = x - lp1;

    let v2_lp = (lp1 - state[1]) * g_coeff;
    let lp2 = v2_lp + state[1];
    state[1] = lp2 + v2_lp;

    let v2_hp = (hp1 - state[2]) * g_coeff;
    let hp_lp = v2_hp + state[2];
    state[2] = hp_lp + v2_hp;
    let hp2 = hp1 - hp_lp;

    (lp2, -hp2)
}

#[inline]
fn dist3(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

#[derive(Default, Clone, Copy)]
struct StageGeom {
    key: [u32; 6],
    /// Common scalar direct arrival delay (samples) shared by sub-145 Hz, Spot, and Direct Tree.
    direct_delay: f32,
    /// Head-scale ITD offsets (<= 0.45 ms) applied only to L/R hi-band direct arrival.
    itd_l: f32,
    itd_r: f32,
    /// Room-pickup acoustic offsets (samples) for diffused Tree and Wide Outriggers.
    tree_diff_delay: f32,
    out_diff_delay: f32,
    /// Inverse-distance scalar gains for Decca Tree and Wide Outriggers.
    tree_gain: f32,
    out_gain: f32,
    /// Distance air-absorption 1-pole LP coefficients for Tree & Outriggers.
    tree_air_a: f32,
    out_air_a: f32,
    /// Image-source early reflections: 8 taps -> (delay_l, delay_r, gain_l, gain_r).
    early_delay_l: [f32; 8],
    early_delay_r: [f32; 8],
    early_gain_l: [f32; 8],
    early_gain_r: [f32; 8],
    early_lp_a: f32,
    /// Room-scaled hall pre-delay (samples) before FDN input diffusion.
    hall_predelay: f32,
    /// FDN scoring-stage late hall parameters.
    fdn_delays: [f32; 8],
    fdn_lfo_depth: [f32; 8],
    fdn_g_mid: [f32; 8],
    fdn_g_low: [f32; 8],
    fdn_damp_a: f32,
    fdn_low_split_a: f32,
    hp_a: f32,
    /// TPT 1-pole coefficient `g / (1 + g)` for pre-TOA LR2 sub-145 Hz crossover.
    xover_g: f32,
}

pub struct Stage {
    /// Stereo hi-band (> 145 Hz) ring buffers for coherent direct & image-source ERs.
    in_hi_l: Vec<f32>,
    in_hi_r: Vec<f32>,
    in_cursor: u32,
    /// Pre-TOA sub-145 Hz mono delay line (common scalar distance delay only).
    sub_delay: DelayLine,
    /// Room-scaled pre-delay lines feeding the late FDN hall.
    hall_pre_l: DelayLine,
    hall_pre_r: DelayLine,
    /// Pre-TOA 2-pole LR2 crossover states per input channel (`[s1, s2_lp, s2_hp]`).
    xover_l: [f32; 3],
    xover_r: [f32; 3],
    /// Distance air-absorption filter states for Tree (direct L/R, diffuse L/R) & Outriggers (L/R).
    air_tree_dir: [f32; 2],
    air_tree_diff: [f32; 2],
    air_out: [f32; 2],
    /// Stereo 2-stage allpass decorrelators for Tree room pickup, Outriggers, and ERs.
    tree_diff_l: [DelayLine; 2],
    tree_diff_r: [DelayLine; 2],
    out_diff_l: [DelayLine; 2],
    out_diff_r: [DelayLine; 2],
    early_lp1: [f32; 2],
    early_lp2: [f32; 2],
    er_diff_l: [DelayLine; 2],
    er_diff_r: [DelayLine; 2],
    /// Scoring-stage late FDN state.
    diff_l: [DelayLine; 4],
    diff_r: [DelayLine; 4],
    fdn: [DelayLine; 8],
    fdn_lp: [f32; 8],
    fdn_low: [f32; 8],
    fdn_lfo_phase: [f64; 8],
    hall_hp: [f32; 2],
    /// Energy tracker for fast silence bypass.
    tail_energy: f32,
    geom: Derived<StageGeom>,
}

payload!(
    Stage,
    in_hi_l,
    in_hi_r,
    in_cursor,
    sub_delay,
    hall_pre_l,
    hall_pre_r,
    xover_l,
    xover_r,
    air_tree_dir,
    air_tree_diff,
    air_out,
    tree_diff_l,
    tree_diff_r,
    out_diff_l,
    out_diff_r,
    early_lp1,
    early_lp2,
    er_diff_l,
    er_diff_r,
    diff_l,
    diff_r,
    fdn,
    fdn_lp,
    fdn_low,
    fdn_lfo_phase,
    hall_hp,
    tail_energy
);

pub type StageKernel = Engine<Stage>;

impl StageKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        let mut unit = Stage::new();
        unit.reset(rate);
        Self::build(
            id,
            rate,
            unit,
            crate::registry::catalogue_defaults("fx.stage"),
        )
    }
}

impl Stage {
    fn new() -> Self {
        Self {
            in_hi_l: vec![0.0; STAGE_BUF_LEN],
            in_hi_r: vec![0.0; STAGE_BUF_LEN],
            in_cursor: 0,
            sub_delay: DelayLine::default(),
            hall_pre_l: DelayLine::default(),
            hall_pre_r: DelayLine::default(),
            xover_l: [0.0; 3],
            xover_r: [0.0; 3],
            air_tree_dir: [0.0; 2],
            air_tree_diff: [0.0; 2],
            air_out: [0.0; 2],
            tree_diff_l: Default::default(),
            tree_diff_r: Default::default(),
            out_diff_l: Default::default(),
            out_diff_r: Default::default(),
            early_lp1: [0.0; 2],
            early_lp2: [0.0; 2],
            er_diff_l: Default::default(),
            er_diff_r: Default::default(),
            diff_l: Default::default(),
            diff_r: Default::default(),
            fdn: Default::default(),
            fdn_lp: [0.0; 8],
            fdn_low: [0.0; 8],
            fdn_lfo_phase: FDN_LFO_INIT_PHASE,
            hall_hp: [0.0; 2],
            tail_energy: 0.0,
            geom: Derived(StageGeom::default()),
        }
    }

    fn ensure_geom(&mut self, p: &[f32], rate: f32) {
        let sx = p[fx_stage::STAGE_X].clamp(-1.0, 1.0);
        let sy = p[fx_stage::STAGE_Y].clamp(0.0, 1.0);
        let size = p[fx_stage::ROOM_SIZE].clamp(0.5, 2.0);
        let rt60 = p[fx_stage::RT60_S].clamp(0.4, 6.0);
        let damp = p[fx_stage::DAMPING].clamp(0.0, 1.0);
        let key = [
            (sx * 1000.0).round() as i32 as u32,
            (sy * 1000.0).round() as i32 as u32,
            (size * 1000.0).round() as i32 as u32,
            (rt60 * 1000.0).round() as i32 as u32,
            (damp * 1000.0).round() as i32 as u32,
            rate.round() as u32,
        ];
        if self.geom.0.key == key {
            return;
        }
        let g = &mut self.geom.0;
        g.key = key;

        let s = f64::from(size);
        let r = f64::from(rate);
        let c_sound = 343.0_f64;

        // Scoring stage room dimensions (meters): 22m wide, 16m deep, 12m high * room_size
        let half_w = 11.0 * s;
        let depth = 16.0 * s;
        let height = 12.0 * s;

        // Source physical position on stage
        let xs = f64::from(sx) * 7.2 * s;
        let ys = (2.1 + f64::from(sy) * 8.2) * s;
        let zs = 1.25 + f64::from(sy) * 0.55;
        let src = [xs, ys, zs];

        // Virtual scoring-stage mic array coordinates (meters):
        // Decca Tree L/C/R above conductor podium + Wide Outriggers L/R
        let mics: [[f64; 3]; 5] = [
            [-1.15, 0.25, 3.15], // Tree L
            [0.00, 1.35, 3.25],  // Tree C
            [1.15, 0.25, 3.15],  // Tree R
            [-4.65, 0.45, 3.35], // Outrigger L
            [4.65, 0.45, 3.35],  // Outrigger R
        ];

        // Reference distance = 3.8 m so front desks sit ~unity and rear desks attenuate naturally.
        let d_ref = 3.8_f64;
        let mut avg_tree_d = 0.0;
        let mut avg_out_d = 0.0;
        for (i, &mic) in mics.iter().enumerate() {
            let d = dist3(src, mic).max(1.2);
            if i < 3 {
                avg_tree_d += d / 3.0;
            } else {
                avg_out_d += d * 0.5;
            }
        }

        // Common scalar direct arrival time (aligned across sub, Spot, and Direct Tree)
        let direct_s = ((avg_tree_d - 1.2) / c_sound).clamp(1.0 / r, 0.065);
        let max_sub_d = self.sub_delay.samples.len().saturating_sub(3).max(1) as f32;
        g.direct_delay = ((direct_s * r) as f32).clamp(1.0, max_sub_d.min((STAGE_BUF_LEN - 64) as f32));

        // Direct arrival stays strictly phase-coherent (zero broadband L/R ITD):
        // applying sub-ms inter-channel delays to broadband Spot+Tree direct signals
        // creates 180-degree Mid comb notches and S>M phase inversion in 1.5–7 kHz
        // (e.g. 0.09 ms at sx=-0.20 nulls Mid dead at 5.5 kHz!). Localization comes
        // cleanly from constant-power ILD panning + distance air LP + diffused room pickup.
        g.itd_l = 0.0;
        g.itd_r = 0.0;

        // Gentle acoustic rolloff (power 0.72) for orchestral front-to-back balance
        g.tree_gain = (d_ref / avg_tree_d).powf(0.72).clamp(0.28, 1.35) as f32;
        g.out_gain = (d_ref / avg_out_d).powf(0.72).clamp(0.28, 1.35) as f32;

        // Diffused room-pickup arrival offsets beyond direct (allpass-scattered, never raw comb)
        g.tree_diff_delay = (g.direct_delay + (0.0038 * s * r) as f32)
            .clamp(2.0, (STAGE_BUF_LEN - 4) as f32);
        g.out_diff_delay = (g.direct_delay + (0.0065 * s * r) as f32)
            .clamp(2.0, (STAGE_BUF_LEN - 4) as f32);

        // Physical distance-proportional air absorption LP cutoff
        let tree_cut =
            (17_500.0 - avg_tree_d * 720.0 - f64::from(damp) * 2800.0).clamp(3800.0, r * 0.44);
        let out_cut =
            (15_500.0 - avg_out_d * 680.0 - f64::from(damp) * 3000.0).clamp(3200.0, r * 0.44);
        g.tree_air_a = (1.0 - (-TAU * tree_cut / r).exp()) as f32;
        g.out_air_a = (1.0 - (-TAU * out_cut / r).exp()) as f32;

        // 8 deterministic 1st/2nd-order image-source reflections (floor, canopy, walls, corners)
        // with progressive damping above 40 ms so discrete slaps never form flutter echoes.
        let images: [([f64; 3], f64); 8] = [
            ([xs, ys, -zs], 0.52),                               // Stage timber floor
            ([xs, ys, 2.0 * height - zs], 0.44),                 // Acoustic canopy / ceiling
            ([-2.0 * half_w - xs, ys, zs], 0.46),                // Left stone/wood wall
            ([2.0 * half_w - xs, ys, zs], 0.46),                 // Right stone/wood wall
            ([xs, 2.0 * depth - ys, zs], 0.42),                  // Rear stage wall
            ([xs, -2.5 - ys, zs], 0.36),                         // Podium/front wall
            ([-2.0 * half_w - xs, ys, 2.0 * height - zs], 0.32), // Left-canopy 2nd order
            ([2.0 * half_w - xs, ys, 2.0 * height - zs], 0.32),  // Right-canopy 2nd order
        ];
        let ear_l = [-2.2, 0.35, 3.2];
        let ear_r = [2.2, 0.35, 3.2];
        for (i, &(img, refl)) in images.iter().enumerate() {
            let dl = dist3(img, ear_l).max(2.0);
            let dr = dist3(img, ear_r).max(2.0);
            let t_l_s = (dl - 1.2) / c_sound;
            let t_r_s = (dr - 1.2) / c_sound;
            g.early_delay_l[i] =
                (t_l_s * r).clamp(4.0, (STAGE_BUF_LEN - 4) as f64) as f32;
            g.early_delay_r[i] =
                (t_r_s * r).clamp(4.0, (STAGE_BUF_LEN - 4) as f64) as f32;
            // Progressively damp taps arriving past 40 ms
            let damp_l = if t_l_s > 0.040 {
                (-(t_l_s - 0.040) / 0.018).exp()
            } else {
                1.0
            };
            let damp_r = if t_r_s > 0.040 {
                (-(t_r_s - 0.040) / 0.018).exp()
            } else {
                1.0
            };
            let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
            g.early_gain_l[i] = (sign * refl * (d_ref / dl).powf(0.95) * damp_l) as f32;
            g.early_gain_r[i] = (sign * refl * (d_ref / dr).powf(0.95) * damp_r) as f32;
        }
        // 2-pole HF air/wall absorption cutoff for early reflections (warm timber wall decay)
        let early_cut = (5200.0 - f64::from(damp) * 3000.0).clamp(1600.0, r * 0.42);
        g.early_lp_a = (1.0 - (-TAU * early_cut / r).exp()) as f32;

        // Room-scaled late hall pre-delay: 22 ms * room_size (clamped 16..70 ms)
        // so direct attacks separate cleanly before hall bloom.
        let predelay_s = (0.022 * s).clamp(0.016, 0.070);
        let max_pre = self.hall_pre_l.samples.len().saturating_sub(3).max(1) as f32;
        g.hall_predelay = ((predelay_s * r) as f32).clamp(1.0, max_pre);

        // 8-channel Householder FDN scoring-stage late hall with warm low-mid RT60 boost
        // and slow LFO delay modulation.
        let sr_ratio = r / 48_000.0;
        let scale = sr_ratio * (0.65 + 0.55 * s);
        for (i, &base) in FDN_BASE_DELAYS.iter().enumerate() {
            let depth = (f64::from(FDN_LFO_DEPTH_48K[i]) * sr_ratio) as f32;
            let cap = self.fdn[i].samples.len().saturating_sub(3) as f32;
            let max_center = (cap - depth - 2.0).max(16.0);
            let min_center = (depth + 4.0).min(max_center);
            let d = ((f64::from(base) * scale) as f32).clamp(min_center, max_center);
            g.fdn_delays[i] = d;
            g.fdn_lfo_depth[i] = depth.min((d - 2.0).max(0.0));
            let t_loop = f64::from(d) / r;
            // Midband RT60 gain: 10^(-3 * t_loop / rt60)
            g.fdn_g_mid[i] = (10.0_f64.powf(-3.0 * t_loop / f64::from(rt60))).min(0.996) as f32;
            // Warm timber hall low-band RT60 is ~1.18x midband RT60
            g.fdn_g_low[i] =
                (10.0_f64.powf(-3.0 * t_loop / (f64::from(rt60) * 1.18))).min(0.997) as f32;
        }
        let hall_damp_hz = (8200.0 - f64::from(damp) * 5200.0).clamp(1800.0, r * 0.42);
        g.fdn_damp_a = (1.0 - (-TAU * hall_damp_hz / r).exp()) as f32;
        g.fdn_low_split_a = (1.0 - (-TAU * 360.0 / r).exp()) as f32;
        g.hp_a = (1.0 - (-TAU * 85.0 / r).exp()) as f32;

        // Pre-TOA LR2 sub-mono crossover at 180 Hz: keeps <150 Hz > +0.97 L/R correlated
        // and tightens low-mid cello/bass Side weight with <0.3 dB mono loss at off-center seats.
        let wc = (PI * 180.0 / r).clamp(1e-5, 1.4).tan();
        g.xover_g = (wc / (1.0 + wc)) as f32;
    }
}

impl Unit for Stage {
    const MAGIC: u32 = 0x53544733; // "STG3"
    const STATIC_SILENCE: bool = true;

    fn reset(&mut self, rate: u32) {
        let r = rate.max(8000) as f32;
        let sr_ratio = r / 48_000.0;

        self.in_hi_l.resize(STAGE_BUF_LEN, 0.0);
        self.in_hi_r.resize(STAGE_BUF_LEN, 0.0);
        self.in_hi_l.fill(0.0);
        self.in_hi_r.fill(0.0);
        self.in_cursor = 0;

        let sub_cap = (0.075 * r).ceil() as usize + 8;
        self.sub_delay.reset(sub_cap);
        let pre_cap = (0.080 * r).ceil() as usize + 8;
        self.hall_pre_l.reset(pre_cap);
        self.hall_pre_r.reset(pre_cap);

        self.xover_l = [0.0; 3];
        self.xover_r = [0.0; 3];
        self.air_tree_dir = [0.0; 2];
        self.air_tree_diff = [0.0; 2];
        self.air_out = [0.0; 2];
        self.early_lp1 = [0.0; 2];
        self.early_lp2 = [0.0; 2];

        for i in 0..2 {
            self.tree_diff_l[i].reset((TREE_DIFF_L[i] * sr_ratio).round().max(8.0) as usize);
            self.tree_diff_r[i].reset((TREE_DIFF_R[i] * sr_ratio).round().max(8.0) as usize);
            self.out_diff_l[i].reset((OUT_DIFF_L[i] * sr_ratio).round().max(8.0) as usize);
            self.out_diff_r[i].reset((OUT_DIFF_R[i] * sr_ratio).round().max(8.0) as usize);
            self.er_diff_l[i].reset((ER_DIFF_L[i] * sr_ratio).round().max(8.0) as usize);
            self.er_diff_r[i].reset((ER_DIFF_R[i] * sr_ratio).round().max(8.0) as usize);
        }

        let max_scale = sr_ratio * 1.9;
        let mod_margin = (20.0 * sr_ratio).ceil() as usize + 12;
        for (line, &base) in self.fdn.iter_mut().zip(&FDN_BASE_DELAYS) {
            line.reset((base * max_scale).ceil() as usize + mod_margin);
        }
        for (i, &base) in DIFF_BASE_DELAYS.iter().enumerate() {
            let n = (base * sr_ratio).round().max(8.0) as usize;
            self.diff_l[i].reset(n);
            self.diff_r[i].reset(n + 11); // slight L/R prime offset for stereo decorrelation
        }
        self.fdn_lp = [0.0; 8];
        self.fdn_low = [0.0; 8];
        self.fdn_lfo_phase = FDN_LFO_INIT_PHASE;
        self.hall_hp = [0.0; 2];
        self.tail_energy = 0.0;
        self.geom.0 = StageGeom::default();
    }

    fn advance_silence(&mut self, audio: &muz_rt::AudioBlock<'_>) -> bool {
        if self.tail_energy < 1e-6
            && audio
                .inputs
                .iter()
                .all(|ch| ch[..audio.frames].iter().all(|&v| v == 0.0))
        {
            return true;
        }
        false
    }

    fn tick(&mut self, p: &[f32], rate: f32, input: [f32; 2]) -> [f32; 2] {
        let rate = rate.max(8000.0);
        self.ensure_geom(p, rate);

        let sx = p[fx_stage::STAGE_X].clamp(-1.0, 1.0);
        let spot_mix = p[fx_stage::SPOT_MIX].clamp(0.0, 1.0);
        let tree_mix = p[fx_stage::TREE_MIX].clamp(0.0, 1.0);
        let out_mix = p[fx_stage::OUTRIGGER_MIX].clamp(0.0, 1.0);
        let early_mix = p[fx_stage::EARLY_MIX].clamp(0.0, 1.0);
        let hall_mix = p[fx_stage::HALL_MIX].clamp(0.0, 1.0);
        let width = p[fx_stage::WIDTH].clamp(0.0, 1.5);
        let gain = db_gain(p[fx_stage::GAIN_DB]);

        let g = self.geom.0;

        // 0. Pre-TOA sub-145 Hz Linkwitz-Riley split BEFORE any stereo TOA delays.
        // Low frequencies remain omnidirectional and receive only the common scalar
        // distance delay & attenuation, curing stereo bass phase cancellation.
        let (sub_l, hi_in_l) = lr2_split(&mut self.xover_l, input[0], g.xover_g);
        let (sub_r, hi_in_r) = lr2_split(&mut self.xover_r, input[1], g.xover_g);
        let sub_in_m = 0.5 * (sub_l + sub_r);

        // Push sub-mono into scalar distance delay and hi-band into stereo ring buffer.
        self.sub_delay.push(sub_in_m);
        let sub_dir = self.sub_delay.read_frac(g.direct_delay);

        // Push full-band input into room-scaled hall pre-delay line.
        self.hall_pre_l.push(input[0]);
        self.hall_pre_r.push(input[1]);

        let cur = self.in_cursor as usize & STAGE_BUF_MASK;
        self.in_hi_l[cur] = hi_in_l;
        self.in_hi_r[cur] = hi_in_r;
        self.in_cursor = ((cur + 1) & STAGE_BUF_MASK) as u32;

        // Coherent time-aligned hi-band direct arrival: each output ear reads both stereo
        // input channels at that ear's single arrival time (`direct_delay + itd_{l,r}`) so
        // internal stereo blending never cross-mixes two different ITD delays into one ear.
        let hi_l_at_l = read_linear_pow2(&self.in_hi_l, cur, g.direct_delay + g.itd_l);
        let hi_r_at_l = read_linear_pow2(&self.in_hi_r, cur, g.direct_delay + g.itd_l);
        let hi_r_at_r = read_linear_pow2(&self.in_hi_r, cur, g.direct_delay + g.itd_r);
        let hi_l_at_r = read_linear_pow2(&self.in_hi_l, cur, g.direct_delay + g.itd_r);

        // 1. Close Spot Mic (time-aligned to Direct Tree so Spot+Tree blend has zero comb).
        let mut spot_l = 0.0_f32;
        let mut spot_r = 0.0_f32;
        if spot_mix > 1e-4 {
            let spot_pan = (sx * 0.72).clamp(-0.92, 0.92);
            let sp_angle = (spot_pan + 1.0) * std::f32::consts::FRAC_PI_4;
            spot_l = (hi_l_at_l * 0.78 + hi_r_at_l * 0.22) * sp_angle.cos() * 1.414;
            spot_r = (hi_r_at_r * 0.78 + hi_l_at_r * 0.22) * sp_angle.sin() * 1.414;
        }

        // 2. Decca Tree: time-aligned direct stereo image + allpass-decorrelated room pickup
        // (never sums raw multi-ms delayed Tree L/C/R taps into one channel).
        let mut tree_l_out = 0.0_f32;
        let mut tree_r_out = 0.0_f32;
        if tree_mix > 1e-4 {
            let tree_pan = (sx * 0.65).clamp(-0.88, 0.88);
            let tr_angle = (tree_pan + 1.0) * std::f32::consts::FRAC_PI_4;
            let dir_l_raw = (hi_l_at_l * 0.72 + hi_r_at_l * 0.28)
                * tr_angle.cos()
                * 1.414
                * g.tree_gain;
            let dir_r_raw = (hi_r_at_r * 0.72 + hi_l_at_r * 0.28)
                * tr_angle.sin()
                * 1.414
                * g.tree_gain;
            self.air_tree_dir[0] += (dir_l_raw - self.air_tree_dir[0]) * g.tree_air_a;
            self.air_tree_dir[1] += (dir_r_raw - self.air_tree_dir[1]) * g.tree_air_a;

            // Allpass-decorrelated room pickup for Decca Tree spatial envelopment
            let td_l = read_linear_pow2(&self.in_hi_l, cur, g.tree_diff_delay);
            let td_r = read_linear_pow2(&self.in_hi_r, cur, g.tree_diff_delay);
            let shadow_l = (1.0 - 0.16 * sx).clamp(0.78, 1.22);
            let shadow_r = (1.0 + 0.16 * sx).clamp(0.78, 1.22);
            let diff_in_l = (td_l * 0.65 + td_r * 0.35) * g.tree_gain * shadow_l;
            let diff_in_r = (td_r * 0.65 + td_l * 0.35) * g.tree_gain * shadow_r;
            self.air_tree_diff[0] += (diff_in_l - self.air_tree_diff[0]) * g.tree_air_a;
            self.air_tree_diff[1] += (diff_in_r - self.air_tree_diff[1]) * g.tree_air_a;

            let mut ap_l = self.air_tree_diff[0];
            let mut ap_r = self.air_tree_diff[1];
            for i in 0..2 {
                ap_l = allpass_tick(&mut self.tree_diff_l[i], ap_l, 0.42);
                ap_r = allpass_tick(&mut self.tree_diff_r[i], ap_r, 0.42);
            }

            tree_l_out = self.air_tree_dir[0] * 0.82 + ap_l * 0.18;
            tree_r_out = self.air_tree_dir[1] * 0.82 + ap_r * 0.18;
        }

        // 3. Wide Outriggers: allpass-decorrelated wide lateral room pickup
        let mut outr_l = 0.0_f32;
        let mut outr_r = 0.0_f32;
        if out_mix > 1e-4 {
            let ol_tap = read_linear_pow2(&self.in_hi_l, cur, g.out_diff_delay);
            let or_tap = read_linear_pow2(&self.in_hi_r, cur, g.out_diff_delay);
            let bias_l = (1.0 - 0.22 * sx).clamp(0.72, 1.28);
            let bias_r = (1.0 + 0.22 * sx).clamp(0.72, 1.28);
            let ol_raw = (ol_tap * 0.72 + or_tap * 0.28) * g.out_gain * bias_l;
            let or_raw = (or_tap * 0.72 + ol_tap * 0.28) * g.out_gain * bias_r;

            self.air_out[0] += (ol_raw - self.air_out[0]) * g.out_air_a;
            self.air_out[1] += (or_raw - self.air_out[1]) * g.out_air_a;

            let mut ap_l = self.air_out[0];
            let mut ap_r = self.air_out[1];
            for i in 0..2 {
                ap_l = allpass_tick(&mut self.out_diff_l[i], ap_l, 0.46);
                ap_r = allpass_tick(&mut self.out_diff_r[i], ap_r, 0.46);
            }
            outr_l = ap_l * 0.26;
            outr_r = ap_r * 0.26;
        }

        // 4. 8 Image-Source Early Reflections -> 2-pole HF absorption -> 2-stage stereo allpass
        let mut er_l = 0.0_f32;
        let mut er_r = 0.0_f32;
        if early_mix > 1e-4 {
            let mut sum_l = 0.0_f32;
            let mut sum_r = 0.0_f32;
            for i in 0..8 {
                let s_l = read_linear_pow2(&self.in_hi_l, cur, g.early_delay_l[i]);
                let s_r = read_linear_pow2(&self.in_hi_r, cur, g.early_delay_r[i]);
                let mono_l = 0.65 * s_l + 0.35 * s_r;
                let mono_r = 0.65 * s_r + 0.35 * s_l;
                sum_l += mono_l * g.early_gain_l[i];
                sum_r += mono_r * g.early_gain_r[i];
            }
            // 2-pole air/wall HF absorption
            self.early_lp1[0] += (sum_l * 0.22 - self.early_lp1[0]) * g.early_lp_a;
            self.early_lp2[0] += (self.early_lp1[0] - self.early_lp2[0]) * g.early_lp_a;
            self.early_lp1[1] += (sum_r * 0.22 - self.early_lp1[1]) * g.early_lp_a;
            self.early_lp2[1] += (self.early_lp1[1] - self.early_lp2[1]) * g.early_lp_a;

            // Gentle stereo 2-stage allpass scatter (eliminates slaps without tubular ring)
            let mut ap_l = self.early_lp2[0];
            let mut ap_r = self.early_lp2[1];
            for i in 0..2 {
                ap_l = allpass_tick(&mut self.er_diff_l[i], ap_l, 0.45);
                ap_r = allpass_tick(&mut self.er_diff_r[i], ap_r, 0.45);
            }
            er_l = ap_l;
            er_r = ap_r;
        }

        // 5. Scoring-Stage Late Hall: room-scaled pre-delay + 4-stage diffusion +
        //    8-channel LFO-modulated Householder FDN with dual-band RT60 damping.
        let mut hall_l = 0.0_f32;
        let mut hall_r = 0.0_f32;
        if hall_mix > 1e-4 {
            let pre_l = self.hall_pre_l.read_frac(g.hall_predelay);
            let pre_r = self.hall_pre_r.read_frac(g.hall_predelay);

            // High-pass sub-85 Hz rumble before entering hall FDN
            self.hall_hp[0] += (pre_l - self.hall_hp[0]) * g.hp_a;
            self.hall_hp[1] += (pre_r - self.hall_hp[1]) * g.hp_a;
            let mut dl = (pre_l - self.hall_hp[0]) * 0.72 + er_l * early_mix * 0.28;
            let mut dr = (pre_r - self.hall_hp[1]) * 0.72 + er_r * early_mix * 0.28;

            // 4-stage stereo allpass input diffusion
            for i in 0..4 {
                dl = allpass_tick(&mut self.diff_l[i], dl, 0.55);
                dr = allpass_tick(&mut self.diff_r[i], dr, 0.55);
            }

            // Fractional-delay reads modulated by 8 quadrature/coprime slow LFOs
            let inv_rate = 1.0 / f64::from(rate);
            let mut taps = [0.0_f32; 8];
            for i in 0..8 {
                let ph = self.fdn_lfo_phase[i];
                let mod_samples = (TAU * ph).sin() as f32 * g.fdn_lfo_depth[i];
                self.fdn_lfo_phase[i] = (ph + FDN_LFO_HZ[i] * inv_rate).rem_euclid(1.0);
                taps[i] = self.fdn[i].read_frac(g.fdn_delays[i] + mod_samples);
            }

            // Orthogonal Householder feedback mixing matrix: M = I - (2/N) 11^T
            let mean = taps.iter().sum::<f32>() * 0.25;
            #[allow(clippy::needless_range_loop)]
            for i in 0..8 {
                let mixed = taps[i] - mean;
                // Dual-band damping: warm timber low band (<360 Hz) + air-damped high band
                self.fdn_low[i] += (mixed - self.fdn_low[i]) * g.fdn_low_split_a;
                let high = mixed - self.fdn_low[i];
                self.fdn_lp[i] += (high - self.fdn_lp[i]) * g.fdn_damp_a;
                let damped = self.fdn_low[i] * g.fdn_g_low[i] + self.fdn_lp[i] * g.fdn_g_mid[i];
                let feed = if i % 2 == 0 { dl } else { dr };
                self.fdn[i].push(feed * 0.34 + damped);
            }

            // Decorrelated stereo tap extraction (orthogonal signs)
            hall_l = (taps[0] - taps[2] + taps[4] - taps[6]) * 0.42;
            hall_r = (taps[1] - taps[3] + taps[5] - taps[7]) * 0.42;
        }

        // Combine hi-band virtual mic layers and apply M/S stereo width control
        let hi_l = spot_l * spot_mix
            + tree_l_out * tree_mix
            + outr_l * out_mix
            + er_l * early_mix
            + hall_l * hall_mix;
        let hi_r = spot_r * spot_mix
            + tree_r_out * tree_mix
            + outr_r * out_mix
            + er_r * early_mix
            + hall_r * hall_mix;

        let mid = 0.5 * (hi_l + hi_r);
        let side = 0.5 * (hi_l - hi_r) * width;

        // Recombine phase-coherent sub-145 Hz mono band (scaled to match direct mic layers;
        // zero when all direct mic layers are muted such as on a pure hall bus).
        let sub_gain = spot_mix + tree_mix * g.tree_gain * 0.78 + out_mix * g.out_gain * 0.10;
        let sub_m = sub_dir * sub_gain;

        let l = (sub_m + mid + side) * gain;
        let r = (sub_m + mid - side) * gain;

        let energy = l.abs().max(r.abs()).max(input[0].abs()).max(input[1].abs());
        self.tail_energy = (self.tail_energy * 0.9992).max(energy);

        [l, r]
    }
}
