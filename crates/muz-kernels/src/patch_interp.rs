use crate::{
    engine::{Engine, Unit},
    fx::FilterState,
    patch_jit::Native,
    processor::Ramp,
    state::State,
};
use muz_types::*;
use std::f32::consts::TAU;

pub(crate) const LINE: usize = 4096;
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

pub(crate) fn node(
    op: &PatchOp,
    r: &[f32],
    s: &mut [f32],
    base: usize,
    gate: f32,
    rate: f32,
) -> f32 {
    use PatchOp::*;
    let v = |i: u16| r[i as usize];
    match op {
        &Tanh(i) => v(i).tanh(),
        &Clip { src, min, max } => v(src).clamp(min, max),
        &OscSine { state_slot, freq }
        | &OscSaw { state_slot, freq }
        | &OscTriangle { state_slot, freq }
        | &OscSquare {
            state_slot, freq, ..
        } => {
            let phase = &mut s[state_slot as usize];
            let x = *phase;
            *phase = (x + (v(freq) / rate).clamp(0., 0.5)).fract();
            match op {
                OscSine { .. } => (x * TAU).sin(),
                OscTriangle { .. } => 1. - 4. * (x - 0.5).abs(),
                &OscSquare { duty, .. } => {
                    if x < v(duty) {
                        1.
                    } else {
                        -1.
                    }
                }
                _ => 2. * x - 1.,
            }
        }
        &NoiseWhite { state_slot } => {
            let p = &mut s[state_slot as usize];
            let n = p.to_bits().wrapping_mul(1664525).wrapping_add(1013904223);
            *p = f32::from_bits(n);
            (n as i32) as f32 / 2147483648.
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
        &EnvAdsr {
            state_slot,
            attack_s,
            decay_s,
            sustain,
            release_s,
        } => {
            let i = state_slot as usize;
            let sustain = sustain.clamp(0., 1.);
            if gate > 0. {
                if s[i + 1] == 0. {
                    s[i] = (s[i] + 1. / (rate * attack_s).max(1.)).min(1.);
                    if s[i] >= 1. {
                        s[i + 1] = 1.;
                    }
                } else {
                    s[i] = (s[i] - (1. - sustain) / (rate * decay_s).max(1.)).max(sustain);
                }
                s[i + 2] = s[i];
            } else {
                s[i] = (s[i] - s[i + 2] / (rate * release_s).max(1.)).max(0.);
                s[i + 1] = 0.;
            }
            s[i]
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
    UnsupportedTarget,
}
fn validate(p: &PatchProgram) -> Result<(), PatchError> {
    use PatchOp::*;
    let len = p.ops.len();
    if len > 65536 || usize::from(p.out_left) >= len || usize::from(p.out_right) >= len {
        return Err(PatchError::InvalidProgram);
    }
    for (i, op) in p.ops.iter().enumerate() {
        let reg = |n: u16| usize::from(n) < i;
        let slot = |n: u16, count: usize| usize::from(n) + count <= usize::from(p.state_f32_slots);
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
            _ => return Err(PatchError::UnsupportedTarget),
        };
        if !ok {
            return Err(PatchError::InvalidProgram);
        }
    }
    Ok(())
}
pub(crate) trait Backend: Send {
    fn step(&self, p: &PatchProgram, r: &mut [f32], s: &mut [f32], params: &[f32], note: [f32; 4]);
}
pub struct Interpreter;
impl Backend for Interpreter {
    fn step(
        &self,
        p: &PatchProgram,
        r: &mut [f32],
        s: &mut [f32],
        params: &[f32],
        [freq, vel, gate, rate]: [f32; 4],
    ) {
        use PatchOp::*;
        for (i, op) in p.ops.iter().enumerate() {
            let at = |x: u16| r[x as usize];
            r[i] = match op {
                &Const(x) => x,
                &Param(idx) => params[idx.0 as usize],
                NoteFreq => freq,
                NoteVelocity => vel,
                NoteGate => gate,
                &DetuneRatio { cents } => 2f32.powf(cents / 1200.),
                &Add(a, b) => at(a) + at(b),
                &Sub(a, b) => at(a) - at(b),
                &Mul(a, b) => at(a) * at(b),
                &Div(a, b) => at(a) / at(b),
                _ => node(op, r, s, p.state_f32_slots as usize, gate, rate),
            };
        }
    }
}
state!(
    struct Note {
        active: u32,
        tone: u64,
        pitch: Ramp,
        velocity: f32,
        gate: f32,
        tail: u32,
    }
);
pub struct Patch<B> {
    program: PatchProgram,
    backend: B,
    regs: Vec<f32>,
    notes: [Note; 16],
    memory: Vec<f32>,
    stride: usize,
    expression: Vec<f32>,
    params: Vec<f32>,
    release: f32,
}
impl<B> State for Patch<B> {
    const SIZE: usize = 0;
    fn bytes(&self) -> usize {
        self.notes.bytes() + self.memory.bytes() + self.expression.bytes()
    }
    fn encode(&self, w: &mut muz_rt::SnapshotWriter<'_>) -> Result<(), muz_rt::SnapshotError> {
        self.notes.encode(w)?;
        self.memory.encode(w)?;
        self.expression.encode(w)
    }
    fn decode(&mut self, r: &mut muz_rt::SnapshotReader<'_>) -> Result<(), muz_rt::SnapshotError> {
        self.notes.decode(r)?;
        self.memory.decode(r)?;
        self.expression.decode(r)
    }
}
pub type VoicePatchKernel = Engine<Patch<Interpreter>>;
pub type PatchJitKernel = Engine<Patch<Native>>;
impl VoicePatchKernel {
    pub fn new(id: NodeId, rate: u32, p: PatchProgram) -> Result<Self, PatchError> {
        validate(&p)?;
        Ok(build(id, rate, p, Interpreter))
    }
}
impl PatchJitKernel {
    pub fn new(id: NodeId, rate: u32, p: PatchProgram) -> Result<Self, PatchError> {
        validate(&p)?;
        let native = Native::compile(&p)?;
        Ok(build(id, rate, p, native))
    }
}
fn build<B: Backend>(id: NodeId, rate: u32, p: PatchProgram, backend: B) -> Engine<Patch<B>> {
    let stride = p.state_f32_slots as usize + STRIDE * p.delay_line_slots as usize;
    let count = p
        .ops
        .iter()
        .filter_map(|op| {
            if let PatchOp::Param(i) = op {
                Some(i.0 as usize + 1)
            } else {
                None
            }
        })
        .max()
        .unwrap_or(0);
    let release = p
        .ops
        .iter()
        .filter_map(|op| {
            if let PatchOp::EnvAdsr { release_s, .. } = op {
                Some(*release_s)
            } else {
                None
            }
        })
        .fold(0., f32::max);
    let regs = vec![0.; p.ops.len()];
    Engine::build(
        id,
        rate,
        Patch {
            program: p,
            backend,
            regs,
            notes: Default::default(),
            memory: vec![0.; 16 * stride],
            stride,
            expression: vec![f32::NAN; 16 * count],
            params: vec![0.; count],
            release,
        },
        vec![0.; count],
    )
}
impl<B: Backend> Unit for Patch<B> {
    const MAGIC: u32 = 0x50415432;
    fn reset(&mut self, _: u32) {
        self.notes = Default::default();
        self.memory.fill(0.);
        self.expression.fill(f32::NAN);
    }
    fn event(&mut self, event: GestureKind, rate: u32) {
        use GestureKind::*;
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
                let i = voice_slot as usize % 16;
                let n = &mut self.notes[i];
                let glide = matches!(event, NoteGlide { .. }) && n.active != 0;
                if !glide {
                    self.memory[i * self.stride..(i + 1) * self.stride].fill(0.);
                    let k = self.params.len();
                    self.expression[i * k..(i + 1) * k].fill(f32::NAN);
                }
                let frames = if let NoteGlide { glide_frames, .. } = event {
                    if glide { glide_frames } else { 0 }
                } else {
                    0
                };
                n.pitch.set(pitch_midi as f32, frames);
                n.active = 1;
                n.tone = tone_id.0;
                n.velocity = velocity;
                n.gate = 1.;
            }
            NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                let n = &mut self.notes[voice_slot as usize % 16];
                if n.tone == tone_id.0 && n.gate != 0. {
                    n.gate = 0.;
                    n.tail = (self.release * rate as f32).ceil() as u32;
                    if n.tail == 0 {
                        n.active = 0;
                    }
                }
            }
            VoiceExpression {
                voice_slot,
                param,
                value,
            } => {
                let k = self.params.len();
                if (param.0 as usize) < k {
                    self.expression[(voice_slot as usize % 16) * k + param.0 as usize] = value;
                }
            }
            _ => {}
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        let mut sum = [0.; 2];
        for (i, n) in self
            .notes
            .iter_mut()
            .enumerate()
            .filter(|(_, n)| n.active != 0)
        {
            for (j, param) in self.params.iter_mut().enumerate() {
                let x = self.expression[i * p.len() + j];
                *param = if x.is_nan() { p[j] } else { x };
            }
            let f = 440. * 2f32.powf((n.pitch.value - 69.) / 12.);
            n.pitch.advance();
            self.backend.step(
                &self.program,
                &mut self.regs,
                &mut self.memory[i * self.stride..(i + 1) * self.stride],
                &self.params,
                [f, n.velocity, n.gate, rate],
            );
            sum[0] += self.regs[self.program.out_left as usize];
            sum[1] += self.regs[self.program.out_right as usize];
            if n.gate == 0. {
                n.tail = n.tail.saturating_sub(1);
                if n.tail == 0 {
                    n.active = 0;
                }
            }
        }
        sum
    }
}
