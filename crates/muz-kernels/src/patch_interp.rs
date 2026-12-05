use crate::{
    engine::{Engine, Unit},
    fx::FilterState,
    mono::{HeldNotes, is_mono},
    patch_jit::{Arenas, Frame, JitReport, JitStage, Native},
    processor::Ramp,
    state::State,
};
use muz_rt::{
    AudioBlock, AudioKernel, SnapshotBlob, SnapshotError, SnapshotReader, SnapshotWriter,
};
use muz_types::*;
use rustfft::{FftPlanner, num_complex::Complex32};
use std::f32::consts::TAU;
use std::path::Path;
mod tiles;
use tiles::Tiles;

const LINE: usize = 4096;
pub(crate) const STRIDE: usize = LINE + 4;

// Delay memory holds the cursor, previous allpass input/output and damping memory.
pub(crate) fn string_step(
    line: &mut [f32],
    excite: f32,
    freq: f32,
    feedback: f32,
    damping: f32,
    rate: f32,
) -> f32 {
    let cursor = (line[0] as usize) % LINE;
    let delay = (rate / freq.max(1.)).clamp(2., (LINE - 1) as f32);
    let tap = line[4 + (cursor + LINE - delay as usize) % LINE];
    let frac = delay.fract();
    let coeff = (1. - frac) / (1. + frac);
    let y = if frac < 1e-5 {
        tap
    } else {
        coeff * (tap - line[2]) + line[1]
    };
    line[1] = tap;
    line[2] = y;
    line[3] += (1. - damping.clamp(0., 0.999)) * (y - line[3]);
    line[4 + cursor] = excite + feedback.clamp(-0.99999, 0.99999) * line[3];
    line[0] = ((cursor + 1) % LINE) as f32;
    y
}

#[inline]
fn triangle(low: &mut f32, phase: f32, step: f32) -> f32 {
    let square = (if phase < 0.5 { 1. } else { -1. }) + blep(phase, step)
        - blep((phase + 0.5).fract(), step);
    let leak = 4. * step;
    *low = leak * square + (1. - leak) * *low;
    *low
}

#[inline]
fn adsr_step(
    state: &mut [f32],
    [attack, decay, sustain, release]: [f32; 4],
    one_shot: bool,
    gate: f32,
    age: u64,
    rate: f32,
) -> f32 {
    if gate > 0. || one_shot {
        let t = age as f32 / rate;
        let attack = attack.clamp(0., 30.);
        let decay = decay.clamp(0.0001, 60.);
        let sustain = sustain.clamp(0., 1.);
        state[0] = if t < attack {
            t / attack
        } else {
            sustain + (1. - sustain) * (-5. * (t - attack) / decay).exp()
        };
        state[1] = 0.;
        state[0]
    } else {
        // Store an integer frame count in the existing ADSR state slots.
        let elapsed = state[1].to_bits().saturating_add(1);
        state[1] = f32::from_bits(elapsed);
        let t_rel = elapsed as f32 / rate;
        state[0] * (-5. * t_rel / release.clamp(0.0001, 30.)).exp()
    }
}

fn voice_gains(expression: &[f32]) -> [f32; 2] {
    let volume = expression[0];
    let level = expression[4];
    let gain = if volume.is_nan() { 1. } else { volume } * if level.is_nan() { 1. } else { level };
    let pan = expression[1];
    if pan == 0. || pan.is_nan() {
        [gain; 2]
    } else {
        let pan = pan.clamp(-1., 1.);
        [gain * (1. - pan).sqrt(), gain * (1. + pan).sqrt()]
    }
}

#[inline]
fn mix32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

#[inline]
fn white_noise_step(slot_ref: &mut f32, state_slot: u16, voice: u16) -> f32 {
    let mut st = slot_ref.to_bits();
    if st == 0 {
        let seed = (u32::from(voice).wrapping_add(1) << 16)
            ^ u32::from(state_slot)
                .wrapping_add(1)
                .wrapping_mul(0x9e37_79b9);
        st = mix32(seed);
        if st == 0 {
            st = 0x6d2b_79f5;
        }
    }
    st ^= st << 13;
    st ^= st >> 17;
    st ^= st << 5;
    *slot_ref = f32::from_bits(st);
    (mix32(st) as i32) as f32 * (1.0 / 2_147_483_648.0)
}

fn node(
    op: &PatchOp,
    v: impl Fn(u16) -> f32,
    s: &mut [f32],
    base: usize,
    rate: f32,
    voice: u16,
) -> f32 {
    use PatchOp::*;
    match op {
        &Tanh(i) => v(i).tanh(),
        &Clip { src, min, max } => v(src).clamp(min, max),
        &OscSine { state_slot, freq }
        | &OscSaw { state_slot, freq }
        | &OscSquare {
            state_slot, freq, ..
        } => {
            let phase = &mut s[state_slot as usize];
            let x = *phase;
            let step = (finite(v(freq)) / rate).clamp(0., 0.5);
            *phase = advance_phase(x, step);
            match op {
                OscSine { .. } => (x * TAU).sin(),
                &OscSquare { duty, .. } => {
                    let width = finite(v(duty)).clamp(0.02, 0.98);
                    (if x < width { 1. } else { -1. }) + blep(x, step)
                        - blep((x - width).rem_euclid(1.), step)
                }
                _ => 2. * x - 1. - blep(x, step),
            }
        }
        &NoiseWhite { state_slot } => {
            white_noise_step(&mut s[state_slot as usize], state_slot, voice)
        }
        &FilterSvfLp {
            state_slot,
            input,
            cutoff_hz,
            q,
        }
        | &FilterSvfHp {
            state_slot,
            input,
            cutoff_hz,
            q,
        }
        | &FilterSvfBp {
            state_slot,
            input,
            cutoff_hz,
            q,
        } => {
            let i = state_slot as usize;
            let mut filter = FilterState {
                ic1: s[i],
                ic2: s[i + 1],
            };
            let mode = match op {
                FilterSvfHp { .. } => 1,
                FilterSvfBp { .. } => 2,
                _ => 0,
            };
            let y = filter.filter(v(input), v(cutoff_hz), v(q), mode, rate);
            s[i] = filter.ic1;
            s[i + 1] = filter.ic2;
            y
        }
        &OnePoleLp {
            state_slot,
            input,
            cutoff_hz,
        } => {
            let p = &mut s[state_slot as usize];
            *p += (v(input) - *p) * -(-TAU * (v(cutoff_hz) / rate).clamp(0., 0.5)).exp_m1();
            *p
        }
        &WaveguideString {
            delay_slot,
            excite,
            freq_hz,
            feedback,
            damping,
        } => string_step(
            &mut s[base + delay_slot as usize * STRIDE..],
            v(excite),
            v(freq_hz),
            v(feedback),
            v(damping),
            rate,
        ),
        _ => 0.0,
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchError {
    InvalidProgram,
    /// The host has no native code generator.
    UnsupportedTarget,
    /// Native code generation stopped at the named stage.
    Jit(JitStage),
}
pub(crate) fn validate(p: &PatchProgram) -> Result<(), PatchError> {
    use PatchOp::*;
    let len = p.ops.len();
    if len > 65536 || usize::from(p.out_left) >= len || usize::from(p.out_right) >= len {
        return Err(PatchError::InvalidProgram);
    }
    for (i, op) in p.ops.iter().enumerate() {
        let reg = |n: u16| usize::from(n) < i;
        let slot = |n: u16, count: usize| usize::from(n) + count <= usize::from(p.state_f32_slots);
        let regs = |r: &[u16]| r.iter().copied().all(reg);
        let ok = match op {
            Const(_) | Param(_) | NoteFreq | NoteVelocity | NoteGate | DetuneRatio { .. } => true,
            &Add(a, b) | &Sub(a, b) | &Mul(a, b) | &Div(a, b) => reg(a) && reg(b),
            &Tanh(a) => reg(a),
            &Clip { src, min, max } => reg(src) && min <= max,
            &NoiseWhite { state_slot } => slot(state_slot, 1),
            &OscSquare {
                state_slot,
                freq,
                duty,
            } => slot(state_slot, 1) && reg(freq) && reg(duty),
            &OscSaw { state_slot, freq }
            | &OscTriangle { state_slot, freq }
            | &OscSine { state_slot, freq } => slot(state_slot, 1) && reg(freq),
            &OnePoleLp {
                state_slot,
                input,
                cutoff_hz,
            } => slot(state_slot, 1) && reg(input) && reg(cutoff_hz),
            &FilterSvfLp {
                state_slot,
                input,
                cutoff_hz,
                q,
            }
            | &FilterSvfBp {
                state_slot,
                input,
                cutoff_hz,
                q,
            }
            | &FilterSvfHp {
                state_slot,
                input,
                cutoff_hz,
                q,
            } => slot(state_slot, 2) && reg(input) && reg(cutoff_hz) && reg(q),
            &EnvAdsr { state_slot, .. } => slot(state_slot, 4),
            &WaveguideString {
                delay_slot,
                excite,
                freq_hz,
                feedback,
                damping,
            } => {
                delay_slot < p.delay_line_slots
                    && [excite, freq_hz, feedback, damping].into_iter().all(reg)
            }
            AudioInL
            | AudioInR
            | TargetFreq
            | NoteAge
            | SongBeats
            | SongSeconds
            | Tempo
            | SampleRate
            | KeysHeld { .. }
            | NoteExpr { .. } => true,
            &Osc {
                state_slot,
                waveform,
                freq,
                duty,
                fm,
                phase,
            } => slot(state_slot, 1) && waveform <= 3 && regs(&[freq, duty, fm, phase]),
            &Wavetable {
                state_slot,
                table_idx,
                freq,
                position,
                warp_mode,
                warp,
            } => {
                slot(state_slot, 1)
                    && usize::from(table_idx) < p.wavetables.len()
                    && warp_mode <= 4
                    && regs(&[freq, position, warp])
            }
            &Shape {
                state_slot,
                table_idx,
                src,
                ..
            } => slot(state_slot, 1) && usize::from(table_idx) < p.shape_tables.len() && reg(src),
            &BowJunction {
                state_slot,
                v_h,
                v_bow,
                force,
                v_hr,
                z_eff,
                mu_s,
                mu_d,
                v0,
                noise,
            } => {
                slot(state_slot, 1)
                    && regs(&[v_h, v_bow, force, v_hr, z_eff])
                    && [mu_s, mu_d, v0, noise].iter().all(|x| x.is_finite())
            }
            &Resonator {
                state_slot,
                input,
                freq_hz,
                decay_s,
            } => slot(state_slot, 1) && regs(&[input, freq_hz, decay_s]),
            &DelayRead {
                delay_slot,
                delay_s,
                max_s,
                interp,
            } => {
                delay_slot < p.delay_line_slots
                    && reg(delay_s)
                    && max_s.is_finite()
                    && max_s >= 0.
                    && interp <= 2
            }
            &DelayWrite {
                delay_slot,
                input,
                feedback,
                damping,
            } => {
                delay_slot < p.delay_line_slots
                    && usize::from(input) < len
                    && regs(&[feedback, damping])
            }
            &OnePoleHp {
                state_slot,
                input,
                cutoff_hz,
            }
            | &Allpass1 {
                state_slot,
                input,
                freq_hz: cutoff_hz,
            } => slot(state_slot, 1) && regs(&[input, cutoff_hz]),
            &FilterNotch {
                state_slot,
                input,
                cutoff_hz,
                q,
            } => slot(state_slot, 1) && regs(&[input, cutoff_hz, q]),
            &Mseg { state_slot, .. } => slot(state_slot, 1),
            &Slew {
                state_slot,
                input,
                rise_s,
                fall_s,
            } => slot(state_slot, 1) && regs(&[input, rise_s, fall_s]),
            &Hold {
                state_slot,
                input,
                rate_hz,
            } => slot(state_slot, 1) && regs(&[input, rate_hz]),
            &Clamp { src, min, max } => regs(&[src, min, max]),
            &Abs(x) | &Recip(x) | &Exp2(x) | &Log2(x) | &Sqrt(x) => reg(x),
            &ZoneReader {
                state_slot,
                speed,
                channel,
            } => slot(state_slot, 1) && channel <= 2 && reg(speed),
        };
        if !ok {
            return Err(PatchError::InvalidProgram);
        }
    }
    for &(a, b) in &p.feedback_edges {
        if usize::from(a) >= len || usize::from(b) >= len {
            return Err(PatchError::InvalidProgram);
        }
    }
    Ok(())
}

// Evaluates every instruction of one voice for one sample into `r`.
pub(crate) trait Backend: Send {
    fn step(&self, r: &mut [f32], frame: &mut StepContext<'_>);
}
pub struct Interpreter;
impl Backend for Interpreter {
    fn step(&self, r: &mut [f32], frame: &mut StepContext<'_>) {
        for i in 0..r.len() {
            r[i] = frame.eval(i, r);
        }
    }
}

state!(
    struct Note {
        active: u32,
        tone: u64,
        pitch: Ramp,
        velocity: f32,
        gains: [f32; 2],
        gate: f32,
        tail: u32,
        age: u64,
        start: u64,
        choke: u32,
        choke_total: u32,
        sustained: bool,
    }
);
state!(
    struct Key {
        tone: u64,
        status: u32,
        time: u64,
    }
);
state!(
    pub(crate) struct NodeState {
        position: f64,
        data: [f32; 6],
    }
);

#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct DelayLayout {
    pub(crate) offset: usize,
    pub(crate) len: usize,
}
struct Assets {
    waves: Vec<Vec<MipFrame>>,
    shapes: Vec<Shape>,
    zones: Vec<Zone>,
}
struct DelayWritePlan {
    op: usize,
    slot: usize,
    input: usize,
    tap: Option<usize>,
}

struct Plan {
    rate: u32,
    delay: Vec<DelayLayout>,
    slots: Vec<usize>,
    wave_count: usize,
    writes: Vec<DelayWritePlan>,
    keys: Vec<(usize, f32)>,
    stride: usize,
    nodes: usize,
}
impl Plan {
    fn new(p: &PatchProgram, rate: u32) -> Self {
        use PatchOp::*;
        let mut lengths = vec![0; p.delay_line_slots as usize];
        let mut taps = vec![None; lengths.len()];
        let mut legacy_delay = false;
        let mut slots = vec![0; p.ops.len()];
        let mut writes = Vec::new();
        let mut keys = Vec::new();
        let mut nodes = 0;
        let mut wave_count = 0;
        for (i, op) in p.ops.iter().enumerate() {
            match *op {
                DelayRead {
                    delay_slot, max_s, ..
                } => {
                    taps[delay_slot as usize].get_or_insert(i);
                    let length = (f64::from(max_s) * f64::from(rate)).ceil() as usize;
                    lengths[delay_slot as usize] =
                        lengths[delay_slot as usize].max(length.saturating_add(4));
                }
                DelayWrite {
                    delay_slot, input, ..
                } => writes.push(DelayWritePlan {
                    op: i,
                    slot: delay_slot as usize,
                    input: input as usize,
                    tap: None,
                }),
                Wavetable { .. } => {
                    slots[i] = wave_count;
                    wave_count += 1;
                }
                WaveguideString { .. } => legacy_delay = true,
                KeysHeld { gap_s } => keys.push((i, gap_s)),
                _ => {}
            }
            if matches!(
                op,
                Osc { .. }
                    | OscTriangle { .. }
                    | Shape { adaa: true, .. }
                    | BowJunction { .. }
                    | Resonator { .. }
                    | FilterNotch { .. }
                    | Mseg { .. }
                    | Slew { .. }
                    | Hold { .. }
                    | ZoneReader { .. }
                    | KeysHeld { .. }
                    | DelayRead { interp: 1 | 2, .. }
            ) {
                slots[i] = nodes;
                nodes += 1;
            }
        }
        for write in &mut writes {
            write.tap = taps[write.slot];
        }
        for &(a, b) in &p.feedback_edges {
            let (a, b) = (a as usize, b as usize);
            if let Some(write) = writes.iter_mut().find(|w| w.op == a || w.op == b) {
                let other = if write.op == a { b } else { a };
                if let DelayRead { delay_slot, .. } = p.ops[other] {
                    write.slot = delay_slot as usize;
                    write.tap = Some(other);
                } else {
                    write.input = other;
                }
            }
        }
        let mut stride = p.state_f32_slots as usize;
        if legacy_delay {
            stride += STRIDE * p.delay_line_slots as usize;
        }
        let delay = lengths
            .into_iter()
            .map(|len| {
                let len = len.max(4);
                let layout = DelayLayout {
                    offset: stride,
                    len,
                };
                stride += len + 4;
                layout
            })
            .collect();
        Self {
            rate,
            delay,
            slots,
            writes,
            wave_count,
            keys,
            stride,
            nodes,
        }
    }
}

struct Shape {
    points: Vec<[f64; 2]>,
    area: Vec<f64>,
}
impl Shape {
    fn new(points: &[[f32; 2]]) -> Self {
        let mut points: Vec<_> = points
            .iter()
            .filter(|p| p.iter().all(|x| x.is_finite()))
            .map(|p| p.map(f64::from))
            .collect();
        points.sort_by(|a, b| a[0].total_cmp(&b[0]));
        points.dedup_by(|a, b| a[0] == b[0]);
        if points.is_empty() {
            points.push([0., 0.]);
        }
        let mut area = vec![0.; points.len()];
        for i in 1..points.len() {
            area[i] = area[i - 1]
                + (points[i][0] - points[i - 1][0]) * (points[i][1] + points[i - 1][1]) * 0.5;
        }
        Self { points, area }
    }
    fn evaluate(&self, x: f64) -> (f64, f64) {
        let i = self.points.partition_point(|p| p[0] <= x).saturating_sub(1);
        let [start, a] = self.points[i];
        let dx = x - start;
        let y = match self.points.get(i + 1) {
            Some([end, b]) if dx > 0. => a + (b - a) * dx / (end - start),
            _ => a,
        };
        (y, self.area[i] + 0.5 * (a + y) * dx)
    }
}

// Harmonic limits for the half-octave bands.
const MIP_MAX_HARMONIC: [usize; 19] = [
    1023, 724, 512, 362, 256, 181, 128, 90, 64, 45, 32, 22, 16, 11, 8, 5, 4, 2, 1,
];

#[derive(Default, Clone, Copy)]
struct BandSelection {
    step: f32,
    index: usize,
    blend: f32,
}

struct MipFrame {
    levels: Vec<Vec<[f32; 4]>>,
    level_indices: [usize; MIP_MAX_HARMONIC.len()],
}
impl MipFrame {
    fn new(samples: &[f32], planner: &mut FftPlanner<f32>) -> Self {
        let n = samples.len().max(2);
        let mut spectrum = vec![Complex32::default(); n];
        for (bin, &sample) in spectrum.iter_mut().zip(samples) {
            bin.re = finite(sample);
        }
        planner.plan_fft_forward(n).process(&mut spectrum);
        let mut levels = Vec::new();
        let mut level_indices = [0; MIP_MAX_HARMONIC.len()];
        let mut previous = 0;
        for (level, max_harmonic) in level_indices.iter_mut().zip(MIP_MAX_HARMONIC) {
            let keep = (n / 2).min(max_harmonic);
            if keep == previous {
                *level = levels.len() - 1;
                continue;
            }
            previous = keep;
            *level = levels.len();
            let length = n.min((keep * 4).next_power_of_two().max(64));
            let mut band = vec![Complex32::default(); length];
            band[0] = spectrum[0];
            for k in 1..=keep {
                band[k] = spectrum[k];
                band[length - k] = spectrum[n - k];
            }
            planner.plan_fft_inverse(length).process(&mut band);
            let cycle: Vec<_> = band.iter().map(|z| z.re / n as f32).collect();
            let mut padded = Vec::with_capacity(length + 3);
            padded.push(cycle[length - 1]);
            padded.extend_from_slice(&cycle);
            padded.extend_from_slice(&cycle[..2]);
            levels.push(
                padded
                    .windows(4)
                    .map(|w| {
                        let [a, b, c, d]: [f32; 4] = w.try_into().unwrap();
                        [b, c - a, 2. * a - 5. * b + 4. * c - d, 3. * (b - c) + d - a]
                    })
                    .collect(),
            );
        }
        Self {
            levels,
            level_indices,
        }
    }
    fn select_band(&self, step: f32, band_selection: &mut BandSelection) {
        if band_selection.step != step {
            // Finish fading each band before its highest partial reaches Nyquist.
            let level = (2. * (step * (1024. / 0.48)).log2() + 1.)
                .clamp(0., (MIP_MAX_HARMONIC.len() - 1) as f32);
            let index = level as usize;
            *band_selection = BandSelection {
                step,
                index,
                blend: level - index as f32,
            };
        }
    }
    fn sample(&self, phase: f32, step: f32, band_selection: &mut BandSelection) -> f32 {
        self.select_band(step, band_selection);
        self.sample_band(phase, *band_selection)
    }
    #[inline]
    fn sample_band(&self, phase: f32, band_selection: BandSelection) -> f32 {
        let read = |wave: &[[f32; 4]]| {
            let n = wave.len();
            let position = f64::from(phase) * n as f64;
            let whole = position as usize;
            let i = if whole < n { whole } else { 0 };
            let t = (position - whole as f64) as f32;
            let [b, c1, c2, c3] = wave[i];
            b + 0.5 * t * (c1 + t * (c2 + t * c3))
        };
        let i = band_selection.index;
        let first = self.level_indices[i];
        let a = read(&self.levels[first]);
        if band_selection.blend == 0. {
            return a;
        }
        let second = self.level_indices[i + 1];
        if first == second {
            return a;
        }
        let b = read(&self.levels[second]);
        a + (b - a) * band_selection.blend
    }
}

#[inline]
fn table_sample(
    table: &[MipFrame],
    phase: f32,
    step: f32,
    position: f32,
    band: &mut BandSelection,
) -> f32 {
    if table.is_empty() {
        return 0.;
    }
    let pos = finite(position).clamp(0., 1.) * (table.len() - 1) as f32;
    let j = pos as usize;
    let frac = pos - j as f32;
    let a = table[j].sample(phase, step, band);
    if frac == 0. {
        return a;
    }
    let b = table[(j + 1).min(table.len() - 1)].sample(phase, step, band);
    a + (b - a) * frac
}

struct Zone {
    spec: SampleZoneSpec,
    rate: f64,
    data: [Vec<f32>; 2],
    start: f64,
    end: f64,
    loop_range: Option<(f64, f64)>,
    gain: f32,
}
impl Zone {
    fn load(spec: &SampleZoneSpec) -> Option<Self> {
        let (rate, left, right) =
            crate::samples::load(&crate::samples::resolve(Path::new(&spec.path))).ok()?;
        let rate = f64::from(rate);
        let limit = left.len() as f64;
        let start = (spec.offset_s * rate).clamp(0., limit);
        let end = (spec.end_s.unwrap_or(limit / rate) * rate).clamp(start, limit);
        if end <= start {
            return None;
        }
        let loop_range = spec.loop_bounds_s.and_then(|(lo, hi)| {
            let lo = (lo * rate).clamp(start, end);
            let hi = (hi * rate).clamp(start, end);
            (hi > lo).then_some((lo, hi))
        });
        Some(Self {
            spec: spec.clone(),
            rate,
            data: [left, right],
            start,
            end,
            loop_range,
            gain: crate::processor::db_gain(spec.gain_db),
        })
    }
    fn read(
        &self,
        state: &mut NodeState,
        channel: u8,
        pitch: f32,
        speed: f32,
        rate: f32,
        held: bool,
    ) -> f32 {
        if state.data[0] == 0. {
            state.position = if self.spec.reverse {
                (self.end - 1.).max(self.start)
            } else {
                self.start
            };
            state.data[0] = 1.;
        }
        let loop_range = self.loop_range.filter(|_| held || self.spec.one_shot);
        if let Some((lo, hi)) = loop_range
            && ((!self.spec.reverse && state.position >= hi)
                || (self.spec.reverse && state.position < lo))
        {
            state.position = lo + (state.position - lo).rem_euclid(hi - lo);
        }
        let pos = state.position;
        if pos < self.start || pos >= self.end {
            return 0.;
        }
        let i = pos as usize;
        let next = if let Some((lo, hi)) = loop_range
            && (i + 1) as f64 >= hi
        {
            lo as usize
        } else {
            (i + 1).min(self.end.ceil() as usize - 1)
        };
        let read = |ch: usize| {
            self.data[ch][i] + (self.data[ch][next] - self.data[ch][i]) * pos.fract() as f32
        };
        let step = self.rate / f64::from(rate)
            * f64::from(speed.clamp(0., 64.))
            * ((f64::from(pitch) - self.spec.root_midi) / 12.)
                .clamp(-12., 12.)
                .exp2()
            / self.spec.stretch.max(0.001);
        state.position += if self.spec.reverse { -step } else { step };
        self.gain
            * match channel {
                1 => read(0),
                2 => read(1),
                _ => 0.5 * (read(0) + read(1)),
            }
    }
    fn matches(&self, pitch: f32, velocity: f32) -> bool {
        let key = pitch.round() as u8;
        let vel = (velocity * 127.).round() as u8;
        (self.spec.lokey..=self.spec.hikey).contains(&key)
            && (self.spec.lovel..=self.spec.hivel).contains(&vel)
    }
}

fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0. }
}
// The comparison forms below fix the sign of a zero result, which `f32::min`
// and `f32::max` leave open, so every backend agrees bit for bit.
#[inline]
pub(crate) fn non_negative(x: f32) -> f32 {
    if x > 0. { x } else { 0. }
}
// Equal bounds, including zeros of either sign, both resolve to `lo`.
#[inline]
pub(crate) fn clamp_bounds(lo: f32, hi: f32) -> (f32, f32) {
    (if hi < lo { hi } else { lo }, if hi > lo { hi } else { lo })
}
#[inline]
pub(crate) fn segment_seconds(seconds: f32) -> f64 {
    f64::from(finite(seconds).max(0.))
}
// Normalizes the exponential segment curve to reach one at the segment end.
#[inline]
pub(crate) fn exponential_curve_scale() -> f32 {
    -(-5f32).exp_m1()
}
#[inline]
fn advance_phase(phase: f32, step: f32) -> f32 {
    let next = phase + step;
    if (0. ..2.).contains(&next) {
        if next >= 1. { next - 1. } else { next }
    } else {
        next.fract()
    }
}

fn blep(phase: f32, step: f32) -> f32 {
    if step == 0. {
        return 0.;
    }
    if phase < step {
        let x = phase / step;
        2. * x - x * x - 1.
    } else if phase > 1. - step {
        let x = (phase - 1.) / step;
        x * x + 2. * x + 1.
    } else {
        0.
    }
}

fn bow(
    state: &mut NodeState,
    relative: f64,
    force: f64,
    impedance: f64,
    friction: [f32; 4],
    rate: f32,
) -> f32 {
    let [stuck, last_slip, rng, noise_low, noise_high, _] = &mut state.data;
    if force <= 1e-7 {
        *stuck = 0.;
        *last_slip = relative as f32;
        return 0.;
    }
    let two_z = 2. * impedance.clamp(1e-4, 1e4);
    let mu_d = f64::from(friction[1]).clamp(1e-4, 10.);
    let mu_s = f64::from(friction[0]).clamp(mu_d + 1e-4, 20.);
    let v0 = f64::from(friction[2]).clamp(1e-4, 100.);
    let depth = friction[3].clamp(0., 0.5);
    let bits = rng.to_bits().wrapping_mul(1664525).wrapping_add(1013904223);
    *rng = f32::from_bits(bits);
    let white = bits as i32 as f32 / 2147483648.;
    *noise_low += (white - *noise_low) * -(-TAU * 6000. / rate).exp_m1();
    *noise_high += (*noise_low - *noise_high) * -(-TAU * 1000. / rate).exp_m1();
    let required = -two_z * relative;
    let limit = mu_s * force;
    let a = relative.abs() - force * mu_d / two_z;
    let b = force * (mu_s - mu_d) / two_z;
    let p = v0 - a;
    let q = v0 * (b - a);
    let disc = p * p - 4. * q;
    if (required.abs() <= limit && (*stuck != 0. || f64::from(*last_slip) * relative < 0.))
        || disc < 0.
        || (q >= 0. && p >= 0.)
    {
        *stuck = 1.;
        *last_slip = 0.;
        return required.clamp(-limit, limit) as f32;
    }
    let root = if p > 0. {
        -2. * q / (p + disc.sqrt())
    } else {
        0.5 * (-p + disc.sqrt())
    };
    let mu = mu_d + (mu_s - mu_d) * v0 / (v0 + root.max(0.));
    let noise = f64::from((depth * 2. * (*noise_low - *noise_high)).clamp(-0.9, 0.9));
    let f = -relative.signum() * (force * mu * (1. + noise)).min(required.abs());
    *last_slip = (relative + f / two_z) as f32;
    *stuck = 0.;
    f as f32
}

fn envelope(
    state: &mut NodeState,
    attack: &[(f32, f32, f32)],
    release: &[(f32, f32, f32)],
    sustain: f32,
    one_shot: bool,
    gate: f32,
    rate: f32,
) -> f32 {
    let [index, start, value, releasing, _, _] = &mut state.data;
    if gate == 0. && !one_shot && *releasing == 0. {
        *releasing = 1.;
        *index = 0.;
        *start = *value;
        state.position = 0.;
    }
    let segments = if *releasing != 0. { release } else { attack };
    loop {
        let Some(&(seconds, target, curve)) = segments.get(*index as usize) else {
            if *releasing == 0. && !one_shot {
                *value = sustain;
            }
            return *value;
        };
        let frames = segment_seconds(seconds) * f64::from(rate);
        let frames = frames.round();
        if frames == 0. {
            *value = target;
            *start = *value;
            *index += 1.;
            continue;
        }
        state.position += 1.;
        let t = (state.position / frames).min(1.) as f32;
        let t = match curve.round() as u32 {
            1 => t * t * (3. - 2. * t),
            2 => -(-5. * t).exp_m1() / exponential_curve_scale(),
            _ => t,
        };
        *value = *start + (target - *start) * t;
        if state.position >= frames {
            *start = *value;
            *index += 1.;
            state.position = 0.;
        }
        return *value;
    }
}

#[derive(Clone, Copy)]
struct Context<'a> {
    note: [f32; 4],
    voice: u16,
    pitch: f32,
    target: f32,
    age: f32,
    voice_age: u64,
    beats: f32,
    seconds: f32,
    tempo: f32,
    input: [f32; 2],
    expression: &'a [f32],
    gains: [f32; 2],
}

pub(crate) struct StepContext<'a> {
    p: &'a PatchProgram,
    plan: &'a Plan,
    assets: &'a Assets,
    s: &'a mut [f32],
    nodes: &'a mut [NodeState],
    bands: &'a mut [BandSelection],
    pub(crate) params: &'a [f32],
    c: Context<'a>,
}

impl StepContext<'_> {
    pub(crate) fn len(&self) -> usize {
        self.p.ops.len()
    }

    // Raw views of this voice for native code. Call `refresh` after any use of
    // `self` so the arena pointers are derived again.
    pub(crate) fn native_frame(&mut self) -> Frame {
        Frame {
            state: self.s.as_mut_ptr(),
            nodes: self.nodes.as_mut_ptr(),
            params: self.params.as_ptr(),
            expression: self.c.expression.as_ptr(),
            delay: self.plan.delay.as_ptr(),
            note: self.c.note,
            target: self.c.target,
            age: self.c.age,
            beats: self.c.beats,
            seconds: self.c.seconds,
            tempo: self.c.tempo,
            input: self.c.input,
            voice_age: self.c.voice_age as f32,
            voice: u32::from(self.c.voice),
            scratch: [0.; 2],
        }
    }

    pub(crate) fn refresh(&mut self, frame: &mut Frame) {
        frame.state = self.s.as_mut_ptr();
        frame.nodes = self.nodes.as_mut_ptr();
    }

    pub(crate) fn arenas(&self, regs: usize) -> Arenas {
        Arenas {
            regs,
            state: self.s.len(),
            nodes: self.nodes.len(),
            params: self.params.len(),
            expression: self.c.expression.len(),
            delays: self
                .plan
                .delay
                .iter()
                .take_while(|d| d.offset + d.len + 4 <= self.s.len())
                .count(),
        }
    }

    pub(crate) fn eval(&mut self, i: usize, r: &[f32]) -> f32 {
        self.eval_with(i, &self.p.ops[i], |j| r[usize::from(j)])
    }
    #[inline]
    fn eval_with(&mut self, i: usize, op: &PatchOp, at: impl Fn(u16) -> f32) -> f32 {
        use PatchOp::*;
        let Self {
            p,
            plan,
            assets,
            s,
            nodes,
            bands,
            params,
            c,
        } = self;
        let [freq, vel, gate, rate] = c.note;
        match *op {
            Const(x) => x,
            Param(idx) => params[idx.0 as usize],
            NoteFreq => freq,
            NoteVelocity => vel,
            NoteGate => gate,
            DetuneRatio { cents } => 2f32.powf(cents / 1200.),
            Add(a, b) => at(a) + at(b),
            Sub(a, b) => at(a) - at(b),
            Mul(a, b) => at(a) * at(b),
            Div(a, b) => at(a) / at(b),
            AudioInL => c.input[0],
            AudioInR => c.input[1],
            TargetFreq => c.target,
            NoteAge => c.age,
            SongBeats => c.beats,
            SongSeconds => c.seconds,
            Tempo => c.tempo,
            SampleRate => rate,
            KeysHeld { .. } => nodes[plan.slots[i]].data[0],
            NoteExpr { slot } => c
                .expression
                .get(slot as usize)
                .copied()
                .filter(|v| v.is_finite())
                .unwrap_or(match slot {
                    0 | 6 => vel,
                    5 => 0.5,
                    2 | 4 => 1.,
                    _ => 0.,
                }),
            EnvAdsr {
                state_slot,
                attack_s,
                decay_s,
                sustain,
                release_s,
                one_shot,
            } => adsr_step(
                &mut s[state_slot as usize..],
                [attack_s, decay_s, sustain, release_s],
                one_shot,
                gate,
                c.voice_age,
                rate,
            ),
            OscTriangle { state_slot, freq } => {
                let step = (finite(at(freq)) / rate).clamp(0., 0.45);
                let phase = &mut s[state_slot as usize];
                let u = *phase;
                *phase = advance_phase(u, step);
                triangle(&mut nodes[plan.slots[i]].data[0], u, step)
            }
            Osc {
                state_slot,
                waveform,
                freq,
                duty,
                fm,
                phase,
            } => {
                let step = (finite(at(freq) + at(fm)) / rate).clamp(0., 0.45);
                let phase_state = &mut s[state_slot as usize];
                let u = (*phase_state + finite(at(phase))).rem_euclid(1.);
                *phase_state = advance_phase(*phase_state, step);
                match waveform {
                    0 => (TAU * u).sin(),
                    1 => 2. * u - 1. - blep(u, step),
                    2 => {
                        let width = finite(at(duty)).clamp(0.02, 0.98);
                        (if u < width { 1. } else { -1. }) + blep(u, step)
                            - blep((u + 1. - width).fract(), step)
                    }
                    _ => triangle(&mut nodes[plan.slots[i]].data[0], u, step),
                }
            }
            Wavetable {
                state_slot,
                table_idx,
                freq,
                position,
                warp_mode,
                warp,
            } => {
                let step = (finite(at(freq)) / rate).clamp(0., 0.45);
                let phase = &mut s[state_slot as usize];
                let table = &assets.waves[table_idx as usize];
                let (u, dt) = warp_phase(*phase, step, warp_mode, finite(at(warp)));
                *phase = advance_phase(*phase, step);
                table_sample(table, u, dt, at(position), &mut bands[plan.slots[i]])
            }
            Shape {
                table_idx,
                src,
                adaa,
                ..
            } => {
                let shape = &assets.shapes[table_idx as usize];
                let x = f64::from(finite(at(src)));
                if !adaa {
                    shape.evaluate(x).0 as f32
                } else {
                    let state = &mut nodes[plan.slots[i]];
                    let last = state.position;
                    state.position = x;
                    let dx = x - last;
                    if state.data[0] == 0. {
                        state.data[0] = 1.;
                        shape.evaluate(x).0 as f32
                    } else if dx.abs() < 1e-5 {
                        shape.evaluate((x + last) * 0.5).0 as f32
                    } else {
                        ((shape.evaluate(x).1 - shape.evaluate(last).1) / dx) as f32
                    }
                }
            }
            BowJunction {
                v_h,
                v_bow,
                force,
                v_hr,
                z_eff,
                mu_s,
                mu_d,
                v0,
                noise,
                ..
            } => bow(
                &mut nodes[plan.slots[i]],
                f64::from(finite(at(v_h) + at(v_hr) - at(v_bow))),
                f64::from(finite(at(force))),
                f64::from(finite(at(z_eff))),
                [mu_s, mu_d, v0, noise],
                rate,
            ),
            Resonator {
                input,
                freq_hz,
                decay_s,
                ..
            } => {
                let w = TAU * (finite(at(freq_hz)) / rate).clamp(0., 0.49);
                let radius = (-6.907755 / (finite(at(decay_s)).max(1e-5) * rate)).exp();
                let (sin, cos) = w.sin_cos();
                let st = &mut nodes[plan.slots[i]].data;
                let re = radius * (cos * st[0] - sin * st[1]) + finite(at(input));
                st[1] = radius * (sin * st[0] + cos * st[1]);
                st[0] = re;
                re
            }
            DelayRead {
                delay_slot,
                delay_s,
                interp,
                max_s,
            } => {
                let d = plan.delay[delay_slot as usize];
                let line = &s[d.offset..d.offset + d.len + 4];
                let max = (max_s * rate).clamp(1., (d.len - 3) as f32);
                let delay = (finite(at(delay_s)) * rate).clamp(1., max);
                let cursor = line[0].to_bits() as usize % d.len;
                let tap = |back: usize| line[4 + (cursor + d.len - back) % d.len];
                let linear = || {
                    let whole = delay as usize;
                    tap(whole) + delay.fract() * (tap(whole + 1) - tap(whole))
                };
                if interp == 1 || interp == 2 {
                    let prev = &mut nodes[plan.slots[i]].data[0];
                    let y = if delay >= 1.5 {
                        let whole = (delay - 0.5).floor() as usize;
                        let delta = delay - whole as f32;
                        tap(whole + 1) + (1. - delta) / (1. + delta) * (tap(whole) - *prev)
                    } else {
                        linear()
                    };
                    *prev = y;
                    y
                } else {
                    linear()
                }
            }
            DelayWrite { input, .. } => {
                if (input as usize) < i {
                    at(input)
                } else {
                    0.
                }
            }
            OnePoleHp {
                state_slot,
                input,
                cutoff_hz,
            } => {
                let st = &mut s[state_slot as usize];
                let x = finite(at(input));
                *st += (x - *st) * -(-TAU * (finite(at(cutoff_hz)) / rate).clamp(0., 0.5)).exp_m1();
                x - *st
            }
            Allpass1 {
                state_slot,
                input,
                freq_hz,
            } => {
                let st = &mut s[state_slot as usize];
                let x = finite(at(input));
                let t = (std::f32::consts::PI * (finite(at(freq_hz)) / rate).clamp(0.00001, 0.49))
                    .tan();
                let a = (t - 1.) / (t + 1.);
                let y = a * x + *st;
                *st = x - a * y;
                y
            }
            FilterNotch {
                input,
                cutoff_hz,
                q,
                ..
            } => {
                let st = &mut nodes[plan.slots[i]].data;
                let mut filter = FilterState {
                    ic1: st[0],
                    ic2: st[1],
                };
                let x = finite(at(input));
                let q = finite(at(q)).clamp(0.1, 30.);
                let y = x - filter.filter(x, finite(at(cutoff_hz)), q, 2, rate) / q;
                st[0] = filter.ic1;
                st[1] = filter.ic2;
                y
            }
            Mseg {
                ref attack,
                ref release,
                sustain,
                one_shot,
                ..
            } => envelope(
                &mut nodes[plan.slots[i]],
                attack,
                release,
                sustain,
                one_shot,
                gate,
                rate,
            ),
            Slew {
                state_slot,
                input,
                rise_s,
                fall_s,
            } => {
                let y = &mut s[state_slot as usize];
                let initialized = &mut nodes[plan.slots[i]].data[0];
                let x = finite(at(input));
                let time = finite(at(if x > *y { rise_s } else { fall_s })).clamp(0., 60.);
                let k = if *initialized == 0. || time == 0. {
                    1.
                } else {
                    -(-1. / (time * rate)).exp_m1()
                };
                *initialized = 1.;
                *y += (x - *y) * k;
                *y
            }
            Hold {
                state_slot,
                input,
                rate_hz,
            } => {
                let phase = &mut s[state_slot as usize];
                let st = &mut nodes[plan.slots[i]].data;
                if *phase >= 1. || st[0] == 0. {
                    *phase = phase.fract();
                    st[0] = 1.;
                    st[1] = at(input);
                }
                *phase += (finite(at(rate_hz)) / rate).clamp(0., 1.);
                st[1]
            }
            Clamp { src, min, max } => {
                let (lo, hi) = clamp_bounds(finite(at(min)), finite(at(max)));
                at(src).clamp(lo, hi)
            }
            Abs(x) => at(x).abs(),
            Recip(x) => {
                if at(x).abs() < 1e-20 {
                    0.
                } else {
                    at(x).recip()
                }
            }
            Exp2(x) => at(x).clamp(-100., 100.).exp2(),
            Log2(x) => at(x).max(1e-20).log2(),
            Sqrt(x) => non_negative(at(x)).sqrt(),
            ZoneReader { channel, speed, .. } => {
                let state = &mut nodes[plan.slots[i]];
                if state.data[1] == 0. {
                    state.data[1] = assets
                        .zones
                        .iter()
                        .position(|z| z.matches(c.pitch, vel))
                        .map_or(-1., |j| (j + 1) as f32);
                }
                assets
                    .zones
                    .get((state.data[1] as usize).wrapping_sub(1))
                    .map_or(0., |zone| {
                        zone.read(state, channel, c.pitch, finite(at(speed)), rate, gate > 0.)
                    })
            }
            _ => node(op, at, s, p.state_f32_slots as usize, rate, c.voice),
        }
    }

    fn finish(self, r: &[f32]) {
        let Self { p, plan, s, c, .. } = self;
        for &DelayWritePlan {
            op,
            slot,
            input,
            tap,
        } in &plan.writes
        {
            let PatchOp::DelayWrite {
                feedback, damping, ..
            } = p.ops[op]
            else {
                unreachable!()
            };
            let d = plan.delay[slot];
            let line = &mut s[d.offset..d.offset + d.len + 4];
            let cursor = line[0].to_bits() as usize % d.len;
            let returned = tap.map_or(0., |i| r[i]);
            let damping = finite(r[damping as usize]);
            // Small values express damping directly. Frequency-valued controls
            // use a one-pole low-pass cutoff in Hz.
            let retain = if damping > 1. {
                (-TAU * (damping / c.note[3]).min(0.49)).exp()
            } else {
                damping.clamp(0., 0.9999)
            };
            line[2] += (1. - retain) * (returned - line[2]);
            line[4 + cursor] = finite(
                finite(r[input]) + finite(r[feedback as usize]).clamp(-0.99999, 0.99999) * line[2],
            );
            line[0] = f32::from_bits(((cursor + 1) % d.len) as u32);
        }
    }
}

fn warp_phase(p: f32, step: f32, mode: u8, warp: f32) -> (f32, f32) {
    let w = warp.clamp(-1., 1.);
    let (phase, stretch) = match mode {
        1 => {
            let b = (1. + 0.85 * w) / (1. - 0.85 * w);
            let u = 2. * p - 1.;
            (
                0.5 * (1. + b * u / (1. + (b - 1.) * u.abs())),
                b.max(1. / b).min(4.),
            )
        }
        2 => {
            let ratio = warp.clamp(1., 16.);
            ((p * ratio).fract(), ratio)
        }
        3 => {
            let x = if w >= 0. {
                p * (1. + w)
            } else {
                (1. - p) * (1. - w)
            };
            let folded = 1. - (1. - x).abs();
            (if w >= 0. { folded } else { 1. - folded }, 1. + w.abs())
        }
        4 => {
            let split = 0.5 + 0.45 * w;
            (
                if p < split {
                    0.5 * p / split
                } else {
                    0.5 + 0.5 * (p - split) / (1. - split)
                },
                (0.5 / split).max(0.5 / (1. - split)),
            )
        }
        _ if (0. ..1.).contains(&p) => return (p, step),
        _ => (p, 1.),
    };
    (phase.rem_euclid(1.), (step * stretch).min(0.45))
}

pub(crate) const FIR_TAPS: usize = 33;
fn halfband() -> [f32; FIR_TAPS] {
    let center = (FIR_TAPS / 2) as i32;
    let mut h = std::array::from_fn(|i| {
        let x = i as i32 - center;
        if x == 0 {
            return 0.5;
        }
        if x % 2 == 0 {
            return 0.;
        }
        let t = TAU * i as f32 / (FIR_TAPS - 1) as f32;
        let window = 0.42 - 0.5 * t.cos() + 0.08 * (2. * t).cos();
        window * (std::f32::consts::FRAC_PI_2 * x as f32).sin() / (std::f32::consts::PI * x as f32)
    });
    // Normalize the odd phase to match the unity DC gain of the center phase.
    let odd: f32 = h.iter().skip(1).step_by(2).sum();
    for x in h.iter_mut().skip(1).step_by(2) {
        *x *= 0.5 / odd;
    }
    h
}

#[derive(Clone, Copy)]
pub(crate) struct Fir {
    ring: [[f32; 2]; FIR_TAPS * 2],
    cursor: u32,
}
impl Default for Fir {
    fn default() -> Self {
        Self {
            ring: [[0.; 2]; FIR_TAPS * 2],
            cursor: 0,
        }
    }
}
impl State for Fir {
    const SIZE: usize = <[[f32; 2]; FIR_TAPS]>::SIZE + u32::SIZE;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        for pair in self.ring[..FIR_TAPS].iter().rev() {
            pair.encode(w)?;
        }
        self.cursor.encode(w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        for pair in self.ring[..FIR_TAPS].iter_mut().rev() {
            pair.decode(r)?;
        }
        self.ring.copy_within(..FIR_TAPS, FIR_TAPS);
        self.cursor.decode(r)
    }
}
impl Fir {
    pub(crate) fn silent(&self) -> bool {
        self.ring[..FIR_TAPS].iter().all(|s| *s == [0.; 2])
    }
    pub(crate) fn advance_zeros(&mut self, frames: usize) {
        self.cursor = ((self.cursor as usize + frames % FIR_TAPS) % FIR_TAPS) as u32;
    }
    pub(crate) fn push(&mut self, x: [f32; 2]) {
        let index = FIR_TAPS - 1 - self.cursor as usize % FIR_TAPS;
        self.ring[index] = x;
        self.ring[index + FIR_TAPS] = x;
        self.cursor = (self.cursor + 1) % FIR_TAPS as u32;
    }
    // The expansion filter receives alternating input samples and explicit zeros.
    pub(crate) fn upsample(&mut self, x: [f32; 2], h: &[f32; FIR_TAPS]) -> [[f32; 2]; 2] {
        self.push(x.map(|v| 2. * v));
        let mut pair = [[0.; 2]; 2];
        let start = FIR_TAPS - self.cursor as usize % FIR_TAPS;
        let samples = &self.ring[start..start + FIR_TAPS];
        for (i, x) in samples.iter().step_by(2).enumerate() {
            for ch in 0..2 {
                pair[0][ch] += h[i * 2] * x[ch];
                if i * 2 + 1 < FIR_TAPS {
                    pair[1][ch] += h[i * 2 + 1] * x[ch];
                }
            }
        }
        self.push([0.; 2]);
        pair
    }
    pub(crate) fn decimate(&mut self, [even, odd]: [[f32; 2]; 2], h: &[f32; FIR_TAPS]) -> [f32; 2] {
        self.push(even);
        let y = self.read(h);
        self.push(odd);
        y
    }
    pub(crate) fn read(&self, h: &[f32; FIR_TAPS]) -> [f32; 2] {
        let mut y = [0.; 2];
        let start = FIR_TAPS - self.cursor as usize % FIR_TAPS;
        for (&gain, sample) in h.iter().zip(&self.ring[start..start + FIR_TAPS]) {
            y[0] += gain * sample[0];
            y[1] += gain * sample[1];
        }
        y
    }
}

pub struct Patch<B> {
    program: PatchProgram,
    backend: B,
    plan: Plan,
    assets: Assets,
    regs: Vec<f32>,
    tiles: Option<Tiles>,
    notes: Vec<Note>,
    mode: VoiceMode,
    held: HeldNotes,
    sustain: bool,
    active_mask: u16,
    ticks_per_frame: f64,
    effective_rate: f32,
    keys: [Key; 64],
    key_cursor: u32,
    clock: u64,
    memory: Vec<f32>,
    nodes: Vec<NodeState>,
    bands: Vec<BandSelection>,
    frequencies: Vec<[(u32, f32); 2]>,
    expression: Vec<f32>,
    expression_stride: usize,
    release: f32,
    one_shot: f32,
    factor: u32,
    coeff: [f32; FIR_TAPS],
    up: [Fir; 2],
    down: [Fir; 2],
    transport: TransportSlice,
    frame: u64,
    bend: f32,
}
impl<B> State for Patch<B> {
    const SIZE: usize = 0;
    fn bytes(&self) -> usize {
        self.notes.bytes()
            + self.held.bytes()
            + self.sustain.bytes()
            + self.keys.bytes()
            + self.key_cursor.bytes()
            + self.clock.bytes()
            + self.memory.bytes()
            + self.nodes.bytes()
            + self.expression.bytes()
            + self.up.bytes()
            + self.down.bytes()
            + self.bend.bytes()
    }
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        self.notes.encode(w)?;
        self.held.encode(w)?;
        self.sustain.encode(w)?;
        self.keys.encode(w)?;
        self.key_cursor.encode(w)?;
        self.clock.encode(w)?;
        self.memory.encode(w)?;
        self.nodes.encode(w)?;
        self.expression.encode(w)?;
        self.up.encode(w)?;
        self.down.encode(w)?;
        self.bend.encode(w)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.notes.decode(r)?;
        self.held.decode(r)?;
        self.sustain.decode(r)?;
        self.keys.decode(r)?;
        self.key_cursor.decode(r)?;
        self.clock.decode(r)?;
        self.memory.decode(r)?;
        self.nodes.decode(r)?;
        self.expression.decode(r)?;
        self.up.decode(r)?;
        self.down.decode(r)?;
        self.bend.decode(r)
    }
}

pub struct PatchKernel<B>(Engine<Patch<B>>);
pub type VoicePatchKernel = PatchKernel<Interpreter>;
pub type PatchJitKernel = PatchKernel<Native>;
impl VoicePatchKernel {
    pub fn new(id: NodeId, rate: u32, p: PatchProgram) -> Result<Self, PatchError> {
        validate(&p)?;
        build(id, rate, p, VoiceMode::Poly, |_, _| Ok(Interpreter))
    }
}
impl PatchJitKernel {
    pub fn new(id: NodeId, rate: u32, p: PatchProgram) -> Result<Self, PatchError> {
        Self::with_voice_mode(id, rate, p, VoiceMode::Poly)
    }

    pub(crate) fn with_voice_mode(
        id: NodeId,
        rate: u32,
        p: PatchProgram,
        mode: VoiceMode,
    ) -> Result<Self, PatchError> {
        validate(&p)?;
        build(id, rate, p, mode, |p, plan| {
            Native::compile(p, &plan.slots, plan.nodes)
        })
    }

    /// How this program's instructions were lowered to native code.
    pub fn jit_report(&self) -> JitReport {
        self.0.unit.backend.report()
    }
}
#[allow(private_bounds)]
impl<B: Backend> PatchKernel<B> {
    pub(crate) fn configure(&mut self, param: ParamIdx, value: f32) {
        self.0.configure(param, value);
    }
    pub(crate) fn active(&self) -> bool {
        self.0.unit.program.is_fx || self.0.unit.active_mask != 0
    }

    pub(crate) fn choke(&mut self, rate: u32) {
        for n in self.0.unit.notes.iter_mut().filter(|n| n.active != 0) {
            n.choke = (rate / 125).max(1);
            n.choke_total = n.choke;
        }
    }
}
impl PatchKernel<Interpreter> {
    pub(crate) fn voice_event(&mut self, kind: GestureKind, rate: u32) {
        self.0.unit.event(kind, rate);
    }
}
impl<B: Backend> AudioKernel for PatchKernel<B> {
    fn node_id(&self) -> NodeId {
        self.0.node_id()
    }
    fn latency_frames(&self) -> u32 {
        match (self.0.unit.factor, self.0.unit.program.is_fx) {
            (2, true) => 16,
            (4, true) => 24,
            (2, false) => 8,
            (4, false) => 12,
            _ => 0,
        }
    }
    fn horizon(&self) -> RenderHorizon {
        self.0.horizon()
    }
    fn reset(&mut self, sample_rate: u32) {
        self.0.reset(sample_rate);
    }
    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) {
        self.0.unit.ticks_per_frame = (transport.end_tick.0 as i128
            - transport.start_tick.0 as i128) as f64
            / f64::from(transport.frames.max(1));
        self.0.unit.transport = transport;
        self.0.unit.frame = 0;
        if !events.is_empty() && self.0.unit.tiles.is_some() && audio.outputs.len() == 2 {
            // Tile each event-free interval. The patch clock remains relative to
            // the original transport block across every interval.
            let mut position = 0;
            let mut pending = events.iter().peekable();
            let (left, right) = audio.outputs.split_at_mut(1);
            while position < audio.frames {
                while let Some(event) = pending.next_if(|e| e.sample_offset as usize <= position) {
                    self.0.apply_event(event.kind);
                }
                let end = pending
                    .peek()
                    .map_or(audio.frames, |e| audio.frames.min(e.sample_offset as usize));
                self.0.process(
                    transport,
                    &[],
                    &mut AudioBlock {
                        inputs: &[],
                        sidechain: &[],
                        outputs: &mut [&mut left[0][position..end], &mut right[0][position..end]],
                        frames: end - position,
                        sample_rate: audio.sample_rate,
                    },
                );
                position = end;
            }
        } else {
            self.0.process(transport, events, audio);
        }
    }
}
impl<B: Backend> SnapshotBlob for PatchKernel<B> {
    fn snapshot_byte_len(&self) -> usize {
        self.0.snapshot_byte_len()
    }
    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        self.0.write_snapshot(rate, dst)
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.0.read_snapshot(rate, src)
    }
}

fn build<B: Backend>(
    id: NodeId,
    rate: u32,
    p: PatchProgram,
    mode: VoiceMode,
    backend: impl FnOnce(&PatchProgram, &Plan) -> Result<B, PatchError>,
) -> Result<PatchKernel<B>, PatchError> {
    let factor = match p.oversample {
        2 => 2,
        4 => 4,
        _ => 1,
    };
    let plan = Plan::new(&p, rate.saturating_mul(factor));
    let backend = backend(&p, &plan)?;
    let mut fft = FftPlanner::new();
    let assets = Assets {
        waves: p
            .wavetables
            .iter()
            .map(|table| table.iter().map(|f| MipFrame::new(f, &mut fft)).collect())
            .collect(),
        shapes: p
            .shape_tables
            .iter()
            .map(|points| Shape::new(points))
            .collect(),
        zones: p.sample_zones.iter().filter_map(Zone::load).collect(),
    };
    let count = p
        .ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::Param(i) => Some(i.0 as usize + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let expression_stride = p
        .ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::NoteExpr { slot } => Some(*slot as usize + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .max(5);
    let release = p
        .ops
        .iter()
        .map(|op| match op {
            PatchOp::EnvAdsr {
                release_s,
                one_shot: false,
                ..
            } => release_s.clamp(0., 30.),
            PatchOp::Mseg {
                release,
                one_shot: false,
                ..
            } => release.iter().map(|e| e.0.max(0.)).sum(),
            _ => 0.,
        })
        .fold(0., f32::max);
    let one_shot = p
        .ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::EnvAdsr {
                attack_s,
                decay_s,
                one_shot: true,
                ..
            } => Some(attack_s.clamp(0., 30.) + decay_s.clamp(0.0001, 60.)),
            PatchOp::Mseg {
                attack,
                one_shot: true,
                ..
            } => Some(attack.iter().map(|e| e.0.max(0.)).sum()),
            _ => None,
        })
        .fold(0., f32::max);
    let voices = if p.is_fx || is_mono(&mode) { 1 } else { 16 };
    let memory = vec![0.; voices * plan.stride];
    let nodes = vec![NodeState::default(); voices * plan.nodes];
    let regs = vec![0.; p.ops.len()];
    Ok(PatchKernel(Engine::build(
        id,
        rate,
        Patch {
            tiles: Tiles::new(&p),
            program: p,
            bands: vec![BandSelection::default(); voices * plan.wave_count],
            frequencies: vec![[(f32::NAN.to_bits(), 0.); 2]; voices],
            plan,
            assets,
            backend,
            regs,
            active_mask: 0,
            ticks_per_frame: 0.,
            effective_rate: rate.max(1) as f32 * factor as f32,
            notes: vec![Note::default(); voices],
            mode,
            held: HeldNotes::default(),
            sustain: false,
            keys: [Key::default(); 64],
            key_cursor: 0,
            clock: 0,
            memory,
            nodes,
            expression: vec![f32::NAN; expression_stride * voices],
            expression_stride,
            release,
            one_shot,
            factor,
            coeff: halfband(),
            up: Default::default(),
            down: Default::default(),
            frame: 0,
            bend: 0.,
            transport: TransportSlice {
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                start_frame: 0,
                frames: 0,
            },
        },
        vec![0.; count],
    )))
}

impl<B: Backend> Patch<B> {
    fn press(&mut self, tone: u64, voice: usize, rate: u32) {
        if self.plan.keys.is_empty() {
            return;
        }
        let mut reuse = None;
        for (i, key) in self.keys.iter().enumerate() {
            if key.status != 0 && key.tone == tone {
                reuse = Some(i);
                continue;
            }
            for &(op, gap) in &self.plan.keys {
                if key.status == 1
                    || key.status == 2
                        && ((self.clock.saturating_sub(key.time)) as f64)
                            < f64::from(gap) * f64::from(rate)
                {
                    self.nodes[voice * self.plan.nodes + self.plan.slots[op]].data[0] += 1.;
                }
            }
        }
        let at = reuse.unwrap_or(self.key_cursor as usize % self.keys.len());
        self.keys[at] = Key {
            tone,
            status: 1,
            time: self.clock,
        };
        if reuse.is_none() {
            self.key_cursor = ((at + 1) % self.keys.len()) as u32;
        }
    }
    fn release_note(&mut self, i: usize, rate: u32) {
        let n = &mut self.notes[i];
        n.gate = 0.;
        n.sustained = false;
        let shot = self
            .assets
            .zones
            .iter()
            .any(|z| z.spec.one_shot && z.matches(n.pitch.value, n.velocity));
        let remaining = (self.one_shot * rate as f32 - n.age as f32 / self.factor as f32).max(0.);
        n.tail = if shot {
            u32::MAX
        } else {
            (self.release * rate as f32).max(remaining).ceil() as u32
        };
        if n.tail == 0 {
            self.active_mask &= !(1 << i);
            n.active = 0;
        }
    }

    fn render(&mut self, params: &[f32], rate: f32, input: [f32; 2], sub: u32) -> [f32; 2] {
        let mut sum = [0.; 2];
        if !self.program.is_fx && self.active_mask == 0 {
            return sum;
        }
        let t = self.transport;
        let subframe = self.frame as f64 + f64::from(sub) / f64::from(self.factor);
        let ticks_per_frame = self.ticks_per_frame;
        let ppq = CANONICAL_PPQ as f64;
        let frames = t.start_frame as f64 + subframe;
        let effective_rate = self.effective_rate;
        let mut mask = if self.program.is_fx {
            1
        } else {
            self.active_mask
        };
        while mask != 0 {
            let i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let n = &mut self.notes[i];
            let begin = i * self.expression_stride;
            let expression = &self.expression[begin..begin + self.expression_stride];
            let pitch = n.pitch.value + self.bend;
            let target = n.pitch.target + self.bend;
            let mut freq = |slot: usize, pitch: f32| {
                let cached = &mut self.frequencies[i][slot];
                if cached.0 != pitch.to_bits() {
                    *cached = (pitch.to_bits(), 440. * ((pitch - 69.) / 12.).exp2());
                }
                cached.1
            };
            let note = [
                freq(0, pitch),
                n.velocity,
                if self.program.is_fx { 1. } else { n.gate },
                effective_rate,
            ];
            let mut frame = StepContext {
                p: &self.program,
                plan: &self.plan,
                assets: &self.assets,
                s: &mut self.memory[i * self.plan.stride..(i + 1) * self.plan.stride],
                nodes: &mut self.nodes[i * self.plan.nodes..(i + 1) * self.plan.nodes],
                bands: &mut self.bands[i * self.plan.wave_count..(i + 1) * self.plan.wave_count],
                params,
                c: Context {
                    note,
                    voice: i as u16,
                    pitch: n.pitch.value + self.bend,
                    target: freq(1, target),
                    age: (n.age - n.start) as f32 / effective_rate,
                    voice_age: n.age,
                    beats: ((t.start_tick.0 as f64 + subframe * ticks_per_frame) / ppq) as f32,
                    seconds: (frames / f64::from(rate)) as f32,
                    tempo: (ticks_per_frame * 60. * f64::from(rate) / ppq) as f32,
                    input,
                    expression,
                    gains: n.gains,
                },
            };
            self.backend.step(&mut self.regs, &mut frame);
            frame.finish(&self.regs);
            let mut gains = if self.program.is_fx { [1.; 2] } else { n.gains };
            if n.choke_total != 0 {
                let choke = n.choke as f32 / n.choke_total as f32;
                gains = gains.map(|gain| gain * choke);
            }
            sum[0] += finite(self.regs[self.program.out_left as usize]) * gains[0];
            sum[1] += finite(self.regs[self.program.out_right as usize]) * gains[1];
            n.age += 1;
        }
        sum
    }
}

impl<B: Backend> Unit for Patch<B> {
    const MAGIC: u32 = 0x50415435;
    fn advance_silence(&mut self, audio: &muz_rt::AudioBlock<'_>) -> bool {
        let frames = audio.frames;
        // Oversampled voices still have a decimation filter tail.
        if self.program.is_fx || self.active_mask != 0 {
            return false;
        }
        if self.factor > 1 {
            let stages = self.factor.ilog2() as usize;
            if self.down[..stages].iter().any(|f| !f.silent()) {
                return false;
            }
            for (stage, fir) in self.down[..stages].iter_mut().enumerate() {
                fir.advance_zeros(frames * (2 << stage));
            }
        }
        self.clock += frames as u64;
        self.frame += frames as u64;
        true
    }
    fn process_span(
        &mut self,
        params: &[f32],
        ramps: &mut [Ramp],
        rate: f32,
        audio: &mut AudioBlock<'_>,
    ) -> bool {
        self.render_tiles(params, ramps, rate, audio)
    }
    fn restored(&mut self) {
        self.active_mask = 0;
        for (i, n) in self.notes.iter().enumerate() {
            if n.active != 0 {
                self.active_mask |= 1 << i;
            }
        }
    }
    fn reset(&mut self, rate: u32) {
        self.effective_rate = rate.max(1) as f32 * self.factor as f32;
        let rate = rate.saturating_mul(self.factor);
        if rate != self.plan.rate {
            self.plan = Plan::new(&self.program, rate);
            self.memory.resize(self.notes.len() * self.plan.stride, 0.);
        }
        self.active_mask = 0;
        self.notes.fill(Note::default());
        self.held = HeldNotes::default();
        self.sustain = false;
        self.keys.fill(Key::default());
        self.key_cursor = 0;
        self.clock = 0;
        self.bend = 0.;
        self.memory.fill(0.);
        self.nodes.fill(NodeState::default());
        self.expression.fill(f32::NAN);
        self.up = Default::default();
        self.down = Default::default();
    }
    fn event(&mut self, event: GestureKind, rate: u32) {
        use GestureKind::*;
        let incoming = event;
        let event = if !self.program.is_fx && is_mono(&self.mode) {
            if let NoteOff { tone_id, .. } = event {
                self.lift(tone_id.0);
            }
            let Some(event) = self.held.route(event, rate) else {
                return;
            };
            event
        } else {
            event
        };
        let retrigger = self.mode == VoiceMode::Mono && !matches!(incoming, NoteGlide { .. });
        match event {
            NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            }
            | NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi: pitch_midi,
                velocity,
                ..
            } => {
                let i = voice_slot as usize % self.notes.len();
                let glide = matches!(event, NoteGlide { .. }) && self.notes[i].active != 0;
                let previous_tone = self.notes[i].tone;
                if self.notes[i].gate > 0.
                    && previous_tone != tone_id.0
                    && !self.held.contains(previous_tone)
                {
                    self.lift(previous_tone);
                }
                if !glide || retrigger {
                    self.memory[i * self.plan.stride..(i + 1) * self.plan.stride].fill(0.);
                    self.nodes[i * self.plan.nodes..(i + 1) * self.plan.nodes]
                        .fill(NodeState::default());
                    self.notes[i].age = 0;
                    if !glide {
                        self.notes[i].pitch = Ramp::default();
                    }
                } else if self.notes[i].tone != tone_id.0 {
                    for &(op, _) in &self.plan.keys {
                        self.nodes[i * self.plan.nodes + self.plan.slots[op]].data[0] = 0.;
                    }
                }
                if !glide || self.notes[i].tone != tone_id.0 {
                    let k = self.expression_stride;
                    self.expression[i * k..(i + 1) * k].fill(f32::NAN);
                    self.press(tone_id.0, i, rate);
                }
                let n = &mut self.notes[i];
                let frames = match event {
                    NoteGlide { glide_frames, .. } if glide => glide_frames,
                    _ => 0,
                };
                if let Some(values) = self.held.expression() {
                    let k = self.expression_stride;
                    for (slot, value) in self.expression[i * k..(i + 1) * k].iter_mut().zip(values)
                    {
                        *slot = value;
                    }
                }
                n.sustained = false;
                n.choke_total = 0;
                n.choke = 0;
                n.pitch.set(pitch_midi as f32, frames);
                self.active_mask |= 1 << i;
                n.active = 1;
                n.tone = tone_id.0;
                n.velocity = velocity;
                let k = self.expression_stride;
                n.gains = voice_gains(&self.expression[i * k..(i + 1) * k]);
                n.start = n.age;
                n.gate = 1.;
            }
            NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                self.lift(tone_id.0);
                let i = voice_slot as usize % self.notes.len();
                let n = &mut self.notes[i];
                if n.tone == tone_id.0 && n.gate != 0. {
                    if self.sustain {
                        n.sustained = true;
                    } else {
                        self.release_note(i, rate);
                    }
                }
            }
            ControlChange { cc: 64, value } => {
                self.sustain = value >= 0.5;
                if !self.sustain {
                    for i in 0..self.notes.len() {
                        if self.notes[i].sustained {
                            self.release_note(i, rate);
                        }
                    }
                }
            }
            ControlChange { cc: 120 | 123, .. } => {
                for key in self.keys.iter_mut().filter(|key| key.status == 1) {
                    key.status = 2;
                    key.time = self.clock;
                }
                for i in 0..self.notes.len() {
                    if self.notes[i].gate > 0. {
                        self.release_note(i, rate);
                    }
                }
            }
            VoiceExpression {
                voice_slot,
                param,
                value,
            } => {
                let k = self.expression_stride;
                let i = voice_slot as usize % self.notes.len();
                if (param.0 as usize) < k && value.is_finite() {
                    let expression = &mut self.expression[i * k..(i + 1) * k];
                    expression[param.0 as usize] = value;
                    if matches!(param.0, 0 | 1 | 4) {
                        self.notes[i].gains = voice_gains(expression);
                    }
                }
            }
            PitchBend { semitones } => self.bend = finite(semitones),
            _ => {}
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, input: [f32; 2]) -> [f32; 2] {
        let rate = rate.max(1.);
        let mut y = [0.; 2];
        for outer in 0..(self.factor.min(2)) {
            let x = if self.factor == 1 || !self.program.is_fx {
                input
            } else {
                self.up[0].push(if outer == 0 {
                    input.map(|x| 2. * x)
                } else {
                    [0.; 2]
                });
                self.up[0].read(&self.coeff)
            };
            if self.factor == 4 {
                for inner in 0..2 {
                    let x = if self.program.is_fx {
                        self.up[1].push(if inner == 0 {
                            x.map(|v| 2. * v)
                        } else {
                            [0.; 2]
                        });
                        self.up[1].read(&self.coeff)
                    } else {
                        x
                    };
                    let wet = self.render(p, rate, x, outer * 2 + inner);
                    self.down[1].push(wet);
                    if inner == 0 {
                        let wet = self.down[1].read(&self.coeff);
                        self.down[0].push(wet);
                    }
                }
            } else {
                let wet = self.render(p, rate, x, outer);
                if self.factor == 1 {
                    y = wet;
                } else {
                    self.down[0].push(wet);
                }
            }
            if outer == 0 && self.factor > 1 {
                y = self.down[0].read(&self.coeff);
            }
        }
        let mut mask = self.active_mask;
        while mask != 0 {
            let i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let n = &mut self.notes[i];
            n.pitch.advance();
            if n.choke_total != 0 {
                n.choke = n.choke.saturating_sub(1);
                if n.choke == 0 {
                    self.active_mask &= !(1 << i);
                    n.active = 0;
                }
            }
            if n.gate == 0. {
                if n.tail == u32::MAX {
                    let nodes = &self.nodes[i * self.plan.nodes..(i + 1) * self.plan.nodes];
                    let playing = self.program.ops.iter().enumerate().any(|(j, op)| {
                        if !matches!(op, PatchOp::ZoneReader { .. }) {
                            return false;
                        }
                        let node = nodes[self.plan.slots[j]];
                        self.assets
                            .zones
                            .get((node.data[1] as usize).wrapping_sub(1))
                            .is_some_and(|z| node.position >= z.start && node.position < z.end)
                    });
                    if !playing {
                        n.tail = (self.release * rate).ceil() as u32;
                    }
                } else {
                    n.tail = n.tail.saturating_sub(1);
                }
                if n.tail == 0 {
                    self.active_mask &= !(1 << i);
                    n.active = 0;
                }
            }
        }
        self.frame += 1;
        self.clock += 1;
        y
    }
}
impl<B> Patch<B> {
    fn lift(&mut self, tone: u64) {
        for key in self
            .keys
            .iter_mut()
            .filter(|k| k.tone == tone && k.status == 1)
        {
            key.status = 2;
            key.time = self.clock;
        }
    }
}
