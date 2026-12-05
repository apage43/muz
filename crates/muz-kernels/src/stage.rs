//! Scoring-stage orchestral acoustics kernel (`fx.stage`).
//!
//! Models a large timber-and-stone orchestral scoring stage with:
//! - Physical 2D stage seating `(stage_x, stage_y)` scaled by `room_size`
//! - Virtual Close Spot, Decca Tree (L/C/R), and Wide Outrigger (L/R) mic array
//!   with exact speed-of-sound TOA delays, inverse-distance attenuation, and air absorption
//! - 8 first/second-order image-source early reflections (stage floor, canopy, walls)
//! - 8-channel Hadamard FDN scoring-stage late hall with frequency-dependent RT60
//!   so sections can either carry per-track stage positioning (`hall_mix = 0`) or feed
//!   a shared coherent scoring-stage hall bus (`hall_mix = 1`).

use crate::{
    engine::{Engine, Unit},
    processor::db_gain,
    state::{Derived, State},
};
use muz_rt::{SnapshotError, SnapshotReader, SnapshotWriter};
use muz_types::NodeId;
use muz_types::devices::param::fx_stage;
use std::f64::consts::TAU;

/// 4096-sample ring buffers for TOA mic array & early reflections (~85 ms @ 48 kHz, ~29 m path).
const STAGE_BUF_LEN: usize = 8192;
const STAGE_BUF_MASK: usize = STAGE_BUF_LEN - 1;

/// Mutually prime FDN delay lengths (samples at 48 kHz) tuned for a grand scoring stage.
const FDN_BASE_DELAYS: [f32; 8] = [
    1559.0, 1789.0, 2027.0, 2293.0, 2579.0, 2879.0, 3191.0, 3539.0,
];
const DIFF_BASE_DELAYS: [f32; 4] = [137.0, 193.0, 257.0, 331.0];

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
    /// Direct mic TOA delays (samples) for [Tree L, Tree C, Tree R, Out L, Out R].
    mic_delay: [f32; 5],
    /// Direct mic inverse-distance gains for [Tree L, Tree C, Tree R, Out L, Out R].
    mic_gain: [f32; 5],
    /// Distance air-absorption 1-pole LP coefficients for Tree & Outriggers.
    tree_air_a: f32,
    out_air_a: f32,
    /// Image-source early reflections: 8 taps -> (delay_l, delay_r, gain_l, gain_r).
    early_delay_l: [f32; 8],
    early_delay_r: [f32; 8],
    early_gain_l: [f32; 8],
    early_gain_r: [f32; 8],
    early_lp_a: f32,
    /// FDN scoring-stage late hall parameters.
    fdn_delays: [usize; 8],
    fdn_g_mid: [f32; 8],
    fdn_g_low: [f32; 8],
    fdn_damp_a: f32,
    fdn_low_split_a: f32,
    hp_a: f32,
    sub_mono_a: f32,
}

pub struct Stage {
    /// Stereo input ring buffers for exact TOA Decca Tree, Outriggers, and image sources.
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    in_cursor: u32,
    /// Air-absorption filter states for Tree (L/C/R), Outriggers (L/R), and Early (L/R).
    air_tree: [f32; 3],
    air_out: [f32; 2],
    early_lp: [f32; 2],
    /// Sub-140 Hz acoustic-diffraction omnidirectional coherence filter.
    sub_lp: [f32; 2],
    /// Scoring-stage late FDN state.
    diff_l: [DelayLine; 4],
    diff_r: [DelayLine; 4],
    fdn: [DelayLine; 8],
    fdn_lp: [f32; 8],
    fdn_low: [f32; 8],
    hall_hp: [f32; 2],
    /// Energy tracker for fast silence bypass.
    tail_energy: f32,
    geom: Derived<StageGeom>,
}

payload!(
    Stage,
    in_l,
    in_r,
    in_cursor,
    air_tree,
    air_out,
    early_lp,
    sub_lp,
    diff_l,
    diff_r,
    fdn,
    fdn_lp,
    fdn_low,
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
            in_l: vec![0.0; STAGE_BUF_LEN],
            in_r: vec![0.0; STAGE_BUF_LEN],
            in_cursor: 0,
            air_tree: [0.0; 3],
            air_out: [0.0; 2],
            early_lp: [0.0; 2],
            sub_lp: [0.0; 2],
            diff_l: Default::default(),
            diff_r: Default::default(),
            fdn: Default::default(),
            fdn_lp: [0.0; 8],
            fdn_low: [0.0; 8],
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
            (rt60 * 1000.0).round() as u32,
            (damp * 1000.0).round() as u32,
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

        // Reference distance = 3.8 m so front desks sit ~unity and rear basses attenuate naturally.
        let d_ref = 3.8_f64;
        let mut avg_tree_d = 0.0;
        let mut avg_out_d = 0.0;
        for (i, &mic) in mics.iter().enumerate() {
            let d = dist3(src, mic).max(1.2);
            // Subtract minimal podium offset (1.2m) so direct latency stays tight (~4..28 ms)
            let toa_s = ((d - 1.2) / c_sound).max(1.0 / r);
            g.mic_delay[i] = (toa_s * r) as f32;
            // Gentle acoustic rolloff (power 0.72 rather than harsh 1.0 free-field) for orchestral balance
            g.mic_gain[i] = (d_ref / d).powf(0.72).clamp(0.28, 1.35) as f32;
            if i < 3 {
                avg_tree_d += d / 3.0;
            } else {
                avg_out_d += d * 0.5;
            }
        }

        // Physical distance-proportional air absorption LP cutoff
        let tree_cut =
            (17_500.0 - avg_tree_d * 720.0 - f64::from(damp) * 2800.0).clamp(3800.0, r * 0.44);
        let out_cut =
            (15_500.0 - avg_out_d * 680.0 - f64::from(damp) * 3000.0).clamp(3200.0, r * 0.44);
        g.tree_air_a = (1.0 - (-TAU * tree_cut / r).exp()) as f32;
        g.out_air_a = (1.0 - (-TAU * out_cut / r).exp()) as f32;

        // 8 deterministic 1st/2nd-order image-source reflections (floor, canopy, walls, corners)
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
            g.early_delay_l[i] =
                (((dl - 1.2) / c_sound) * r).clamp(4.0, (STAGE_BUF_LEN - 4) as f32 as f64) as f32;
            g.early_delay_r[i] =
                (((dr - 1.2) / c_sound) * r).clamp(4.0, (STAGE_BUF_LEN - 4) as f32 as f64) as f32;
            // Alternating polarity for diffuse image summation without comb peak buildup
            let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
            g.early_gain_l[i] = (sign * refl * (d_ref / dl).powf(0.85)) as f32;
            g.early_gain_r[i] = (sign * refl * (d_ref / dr).powf(0.85)) as f32;
        }
        let early_cut = (7800.0 - f64::from(damp) * 3800.0).clamp(2200.0, r * 0.42);
        g.early_lp_a = (1.0 - (-TAU * early_cut / r).exp()) as f32;

        // 8-channel Hadamard FDN scoring-stage late hall with warm low-mid RT60 boost
        let scale = (r / 48_000.0) * (0.65 + 0.55 * s);
        for (i, &base) in FDN_BASE_DELAYS.iter().enumerate() {
            let cap = self.fdn[i].samples.len().saturating_sub(2).max(1);
            let d = ((f64::from(base) * scale).round() as usize).clamp(16, cap);
            g.fdn_delays[i] = d;
            let t_loop = d as f64 / r;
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
        g.sub_mono_a = (1.0 - (-TAU * 145.0 / r).exp()) as f32;
    }
}

impl Unit for Stage {
    const MAGIC: u32 = 0x53544732; // "STG2"
    const STATIC_SILENCE: bool = true;

    fn reset(&mut self, rate: u32) {
        let r = rate.max(8000) as f32;
        self.in_l.resize(STAGE_BUF_LEN, 0.0);
        self.in_r.resize(STAGE_BUF_LEN, 0.0);
        self.in_l.fill(0.0);
        self.in_r.fill(0.0);
        self.in_cursor = 0;
        self.air_tree = [0.0; 3];
        self.air_out = [0.0; 2];
        self.early_lp = [0.0; 2];
        self.sub_lp = [0.0; 2];

        let max_scale = (r / 48_000.0) * 1.9;
        for (line, &base) in self.fdn.iter_mut().zip(&FDN_BASE_DELAYS) {
            line.reset((base * max_scale).ceil() as usize + 8);
        }
        for (i, &base) in DIFF_BASE_DELAYS.iter().enumerate() {
            let n = (base * (r / 48_000.0)).round().max(8.0) as usize;
            self.diff_l[i].reset(n);
            self.diff_r[i].reset(n + 11); // slight L/R prime offset for stereo decorrelation
        }
        self.fdn_lp = [0.0; 8];
        self.fdn_low = [0.0; 8];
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

        // Push stereo input into TOA ring buffer
        let cur = self.in_cursor as usize & STAGE_BUF_MASK;
        self.in_l[cur] = input[0];
        self.in_r[cur] = input[1];
        self.in_cursor = ((cur + 1) & STAGE_BUF_MASK) as u32;

        // 1. Close Spot Mic: preserves internal section desk width, positioned toward `stage_x`
        let spot_pan = (sx * 0.72).clamp(-0.92, 0.92);
        let sp_angle = (spot_pan + 1.0) * std::f32::consts::FRAC_PI_4;
        let spot_l = (input[0] * 0.78 + input[1] * 0.22) * sp_angle.cos() * 1.414;
        let spot_r = (input[1] * 0.78 + input[0] * 0.22) * sp_angle.sin() * 1.414;

        // 2. Decca Tree (L / C / R) with exact TOA delays, distance attenuation, and podium shadowing
        let mut tree_l_out = 0.0_f32;
        let mut tree_r_out = 0.0_f32;
        if tree_mix > 1e-4 {
            let shadow_l = (1.0 - 0.18 * sx).clamp(0.75, 1.25);
            let shadow_r = (1.0 + 0.18 * sx).clamp(0.75, 1.25);
            let tl_raw = (read_linear_pow2(&self.in_l, cur, g.mic_delay[0]) * 0.70
                + read_linear_pow2(&self.in_r, cur, g.mic_delay[0]) * 0.30)
                * g.mic_gain[0]
                * shadow_l;
            let tc_raw = 0.5
                * (read_linear_pow2(&self.in_l, cur, g.mic_delay[1])
                    + read_linear_pow2(&self.in_r, cur, g.mic_delay[1]))
                * g.mic_gain[1];
            let tr_raw = (read_linear_pow2(&self.in_r, cur, g.mic_delay[2]) * 0.70
                + read_linear_pow2(&self.in_l, cur, g.mic_delay[2]) * 0.30)
                * g.mic_gain[2]
                * shadow_r;

            self.air_tree[0] += (tl_raw - self.air_tree[0]) * g.tree_air_a;
            self.air_tree[1] += (tc_raw - self.air_tree[1]) * g.tree_air_a;
            self.air_tree[2] += (tr_raw - self.air_tree[2]) * g.tree_air_a;

            // Classic Decca Tree panning: L (88% L), C (center -3 dB), R (88% R)
            tree_l_out =
                (self.air_tree[0] * 0.88 + self.air_tree[1] * 0.62 + self.air_tree[2] * 0.12)
                    * 0.56;
            tree_r_out =
                (self.air_tree[2] * 0.88 + self.air_tree[1] * 0.62 + self.air_tree[0] * 0.12)
                    * 0.56;
        }

        // 3. Wide Outriggers (L / R)
        let mut outr_l = 0.0_f32;
        let mut outr_r = 0.0_f32;
        if out_mix > 1e-4 {
            let ol_raw = (read_linear_pow2(&self.in_l, cur, g.mic_delay[3]) * 0.80
                + read_linear_pow2(&self.in_r, cur, g.mic_delay[3]) * 0.20)
                * g.mic_gain[3];
            let or_raw = (read_linear_pow2(&self.in_r, cur, g.mic_delay[4]) * 0.80
                + read_linear_pow2(&self.in_l, cur, g.mic_delay[4]) * 0.20)
                * g.mic_gain[4];

            self.air_out[0] += (ol_raw - self.air_out[0]) * g.out_air_a;
            self.air_out[1] += (or_raw - self.air_out[1]) * g.out_air_a;
            outr_l = self.air_out[0] * 0.72;
            outr_r = self.air_out[1] * 0.72;
        }

        // 4. 8 Image-Source Early Reflections (floor, canopy, stone/wood walls)
        let mut er_l = 0.0_f32;
        let mut er_r = 0.0_f32;
        if early_mix > 1e-4 || hall_mix > 1e-4 {
            let mut sum_l = 0.0_f32;
            let mut sum_r = 0.0_f32;
            for i in 0..8 {
                let s_l = read_linear_pow2(&self.in_l, cur, g.early_delay_l[i]);
                let s_r = read_linear_pow2(&self.in_r, cur, g.early_delay_r[i]);
                let mono_l = 0.65 * s_l + 0.35 * s_r;
                let mono_r = 0.65 * s_r + 0.35 * s_l;
                sum_l += mono_l * g.early_gain_l[i];
                sum_r += mono_r * g.early_gain_r[i];
            }
            self.early_lp[0] += (sum_l * 0.36 - self.early_lp[0]) * g.early_lp_a;
            self.early_lp[1] += (sum_r * 0.36 - self.early_lp[1]) * g.early_lp_a;
            er_l = self.early_lp[0];
            er_r = self.early_lp[1];
        }

        // 5. Scoring-Stage Late Hall (8-channel Hadamard FDN with warm low-mid RT60)
        let mut hall_l = 0.0_f32;
        let mut hall_r = 0.0_f32;
        if hall_mix > 1e-4 {
            // High-pass sub-85 Hz rumble before entering hall FDN so basses stay thunderous & clean
            self.hall_hp[0] += (input[0] - self.hall_hp[0]) * g.hp_a;
            self.hall_hp[1] += (input[1] - self.hall_hp[1]) * g.hp_a;
            let mut dl = (input[0] - self.hall_hp[0]) * 0.72 + er_l * 0.35;
            let mut dr = (input[1] - self.hall_hp[1]) * 0.72 + er_r * 0.35;

            // 4-stage stereo allpass input diffusion (zero ringing, silky orchestral bloom)
            for i in 0..4 {
                let yl = self.diff_l[i].read(self.diff_l[i].samples.len()) - 0.55 * dl;
                self.diff_l[i].push(dl + 0.55 * yl);
                dl = yl;

                let yr = self.diff_r[i].read(self.diff_r[i].samples.len()) - 0.55 * dr;
                self.diff_r[i].push(dr + 0.55 * yr);
                dr = yr;
            }

            let taps: [f32; 8] = std::array::from_fn(|i| self.fdn[i].read(g.fdn_delays[i]));

            // Orthogonal Householder / Hadamard feedback mixing matrix: M = I - (2/N) 11^T
            let mean = taps.iter().sum::<f32>() * 0.25;
            // The index walks several parallel arrays at once.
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

        // Combine all virtual mic layers
        let mut l = spot_l * spot_mix
            + tree_l_out * tree_mix
            + outr_l * out_mix
            + er_l * early_mix
            + hall_l * hall_mix;
        let mut r = spot_r * spot_mix
            + tree_r_out * tree_mix
            + outr_r * out_mix
            + er_r * early_mix
            + hall_r * hall_mix;

        // Stereo width control via M/S scaling, preserving physical omnidirectional
        // sub-145 Hz acoustic diffraction coherence (keeps Contrabass/Cello phase-locked!).
        self.sub_lp[0] += (l - self.sub_lp[0]) * g.sub_mono_a;
        self.sub_lp[1] += (r - self.sub_lp[1]) * g.sub_mono_a;
        let sub_m = 0.5 * (self.sub_lp[0] + self.sub_lp[1]);
        let hi_l = l - self.sub_lp[0];
        let hi_r = r - self.sub_lp[1];
        let mid = 0.5 * (hi_l + hi_r);
        let side = 0.5 * (hi_l - hi_r) * width;
        l = (sub_m + mid + side) * gain;
        r = (sub_m + mid - side) * gain;

        let energy = l.abs().max(r.abs()).max(input[0].abs()).max(input[1].abs());
        self.tail_energy = self.tail_energy * 0.9992 + energy * 0.0008;

        [l, r]
    }
}
