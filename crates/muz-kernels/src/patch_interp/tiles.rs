use super::*;

const WIDTH: usize = 64;
type Tile = [f32; WIDTH];

pub(super) struct Tiles {
    values: Vec<Tile>,
    scalar: Vec<bool>,
    ramp_scalar: Vec<bool>,
    parameters: Vec<Tile>,
}

impl Tiles {
    pub(super) fn new(p: &PatchProgram) -> Option<Self> {
        use PatchOp::*;
        if p.is_fx || !p.feedback_edges.is_empty() || p.delay_line_slots != 0 {
            return None;
        }
        let mut occupied = vec![false; usize::from(p.state_f32_slots)];
        let mut ramp_scalar = Vec::with_capacity(p.ops.len());
        let mut count = 0;
        let mut scalar = Vec::with_capacity(p.ops.len());
        let mut values = Vec::with_capacity(p.ops.len());
        for op in &p.ops {
            // Each stateful instruction must own its memory across the whole tile.
            let span = match *op {
                OscSine { state_slot, .. }
                | OscSaw { state_slot, .. }
                | OscSquare { state_slot, .. }
                | OscTriangle { state_slot, .. }
                | NoiseWhite { state_slot }
                | OnePoleLp { state_slot, .. }
                | OnePoleHp { state_slot, .. }
                | Allpass1 { state_slot, .. }
                | Osc { state_slot, .. }
                | Wavetable { state_slot, .. }
                | Shape { state_slot, .. }
                | Resonator { state_slot, .. }
                | FilterNotch { state_slot, .. }
                | Slew { state_slot, .. }
                | Hold { state_slot, .. } => Some((state_slot, 1)),
                FilterSvfLp { state_slot, .. }
                | FilterSvfHp { state_slot, .. }
                | FilterSvfBp { state_slot, .. } => Some((state_slot, 2)),
                EnvAdsr { state_slot, .. } => Some((state_slot, 4)),
                ZoneReader { .. }
                | WaveguideString { .. }
                | DelayWrite { .. }
                | DelayRead { .. }
                | AudioInL
                | AudioInR => return None,
                _ => None,
            };
            if let Some((slot, len)) = span {
                for used in occupied.get_mut(usize::from(slot)..usize::from(slot) + len)? {
                    if std::mem::replace(used, true) {
                        return None;
                    }
                }
            }
            let invariant = |scalar: &[bool], ramping: bool| {
                let fixed = |i: u16| scalar[usize::from(i)];
                match *op {
                    Const(_)
                    | DetuneRatio { .. }
                    | NoteFreq
                    | NoteVelocity
                    | NoteGate
                    | TargetFreq
                    | SampleRate
                    | Tempo
                    | KeysHeld { .. }
                    | NoteExpr { .. } => true,
                    Param(_) => !ramping,
                    Add(a, b) | Sub(a, b) | Mul(a, b) | Div(a, b) => fixed(a) && fixed(b),
                    Abs(a)
                    | Exp2(a)
                    | Log2(a)
                    | Tanh(a)
                    | Sqrt(a)
                    | Recip(a)
                    | Clip { src: a, .. } => fixed(a),
                    Clamp { src, min, max } => fixed(src) && fixed(min) && fixed(max),
                    _ => false,
                }
            };
            scalar.push(invariant(&scalar, false));
            ramp_scalar.push(invariant(&ramp_scalar, true));
            if let Param(idx) = *op {
                count = count.max(idx.0 as usize + 1);
            }
            values.push(
                [match *op {
                    Const(x) => x,
                    DetuneRatio { cents } => 2f32.powf(cents / 1200.),
                    _ => 0.,
                }; WIDTH],
            );
        }
        Some(Self {
            values,
            scalar,
            ramp_scalar,
            parameters: vec![[0.; WIDTH]; count],
        })
    }

    fn voice(
        &mut self,
        frame: &mut StepContext<'_>,
        ramping: bool,
        beats: &Tile,
        seconds: &Tile,
        age: u64,
        n: usize,
        mix: &mut [[f32; 2]; WIDTH],
    ) {
        use PatchOp::*;
        let p = frame.p;
        let scalar = if ramping {
            &self.ramp_scalar
        } else {
            &self.scalar
        };
        for (i, op) in p.ops.iter().enumerate() {
            let (prior, rest) = self.values.split_at_mut(i);
            let dest = &mut rest[0][..n];
            match *op {
                Const(_) | DetuneRatio { .. } => {}
                Param(idx) if ramping => {
                    dest.copy_from_slice(&self.parameters[idx.0 as usize][..n])
                }
                _ if scalar[i] => dest.fill(frame.eval_with(i, op, |j| prior[usize::from(j)][0])),
                OscSaw { state_slot, freq } | OscSine { state_slot, freq }
                    if scalar[freq as usize] =>
                {
                    let step = (finite(prior[freq as usize][0]) / frame.c.note[3]).clamp(0., 0.5);
                    let phase = &mut frame.s[state_slot as usize];
                    for v in dest {
                        let x = *phase;
                        *phase = advance_phase(x, step);
                        *v = match op {
                            OscSaw { .. } => 2. * x - 1. - blep(x, step),
                            _ => (x * TAU).sin(),
                        };
                    }
                }
                OscTriangle { state_slot, freq } if scalar[freq as usize] => {
                    let step = (finite(prior[freq as usize][0]) / frame.c.note[3]).clamp(0., 0.45);
                    let phase = &mut frame.s[state_slot as usize];
                    let low = &mut frame.nodes[frame.plan.slots[i]].data[0];
                    for v in dest {
                        *v = triangle(low, *phase, step);
                        *phase = advance_phase(*phase, step);
                    }
                }
                Wavetable {
                    state_slot,
                    table_idx,
                    freq,
                    position,
                    warp_mode,
                    warp,
                } if scalar[freq as usize]
                    && (warp_mode == 0 || scalar[warp as usize])
                    && (0. ..1.).contains(&frame.s[state_slot as usize]) =>
                {
                    let table = &frame.assets.waves[table_idx as usize];
                    let phase = &mut frame.s[state_slot as usize];
                    let step = (finite(prior[freq as usize][0]) / frame.c.note[3]).clamp(0., 0.45);
                    let warp = finite(prior[warp as usize][0]);
                    let dt = warp_phase(*phase, step, warp_mode, warp).1;
                    let band = &mut frame.bands[frame.plan.slots[i]];
                    let mut next_phase = || {
                        let p = *phase;
                        let next = p + step;
                        *phase = if next >= 1. { next - 1. } else { next };
                        if warp_mode == 0 {
                            p
                        } else {
                            warp_phase(p, step, warp_mode, warp).0
                        }
                    };
                    if !table.is_empty() && (scalar[position as usize] || table.len() == 1) {
                        let pos = finite(prior[position as usize][0]).clamp(0., 1.)
                            * (table.len() - 1) as f32;
                        let index = pos as usize;
                        let blend = pos - index as f32;
                        let a = &table[index];
                        a.select_band(dt, band);
                        let first = *band;
                        if blend == 0. {
                            for v in dest {
                                *v = a.sample_band(next_phase(), first);
                            }
                        } else {
                            let b = &table[(index + 1).min(table.len() - 1)];
                            b.select_band(dt, band);
                            for v in dest {
                                let p = next_phase();
                                let lo = a.sample_band(p, first);
                                *v = lo + (b.sample_band(p, *band) - lo) * blend;
                            }
                        }
                    } else {
                        for (k, v) in dest.iter_mut().enumerate() {
                            *v = table_sample(
                                table,
                                next_phase(),
                                dt,
                                prior[position as usize][k],
                                band,
                            );
                        }
                    }
                }
                Tanh(a) => {
                    for (v, &x) in dest.iter_mut().zip(&prior[a as usize]) {
                        *v = x.tanh();
                    }
                }
                Exp2(a) => {
                    for (v, &x) in dest.iter_mut().zip(&prior[a as usize]) {
                        *v = x.clamp(-100., 100.).exp2();
                    }
                }
                Clamp { src, min, max } => {
                    for (k, v) in dest.iter_mut().enumerate() {
                        let (lo, hi) = clamp_bounds(
                            finite(prior[min as usize][k]),
                            finite(prior[max as usize][k]),
                        );
                        *v = prior[src as usize][k].clamp(lo, hi);
                    }
                }
                FilterSvfLp {
                    state_slot,
                    input,
                    cutoff_hz,
                    q,
                }
                | FilterSvfHp {
                    state_slot,
                    input,
                    cutoff_hz,
                    q,
                }
                | FilterSvfBp {
                    state_slot,
                    input,
                    cutoff_hz,
                    q,
                } => {
                    let i = state_slot as usize;
                    let mut filter = FilterState {
                        ic1: frame.s[i],
                        ic2: frame.s[i + 1],
                    };
                    let rate = frame.c.note[3];
                    let mode = match op {
                        FilterSvfHp { .. } => 1,
                        FilterSvfBp { .. } => 2,
                        _ => 0,
                    };
                    let g = |x: f32| (std::f32::consts::PI * (x / rate).clamp(0.00001, 0.48)).tan();
                    let k = |x: f32| x.clamp(0.1, 30.).recip();
                    let fixed_g =
                        scalar[cutoff_hz as usize].then(|| g(prior[cutoff_hz as usize][0]));
                    let fixed_k = scalar[q as usize].then(|| k(prior[q as usize][0]));
                    for (j, v) in dest.iter_mut().enumerate() {
                        *v = filter.with_coefficients(
                            prior[input as usize][j],
                            fixed_g.unwrap_or_else(|| g(prior[cutoff_hz as usize][j])),
                            fixed_k.unwrap_or_else(|| k(prior[q as usize][j])),
                            mode,
                        );
                    }
                    frame.s[i] = filter.ic1;
                    frame.s[i + 1] = filter.ic2;
                }
                EnvAdsr {
                    state_slot,
                    attack_s,
                    decay_s,
                    sustain,
                    release_s,
                    one_shot,
                } => {
                    let state = &mut frame.s[state_slot as usize..];
                    for (k, v) in dest.iter_mut().enumerate() {
                        *v = adsr_step(
                            state,
                            [attack_s, decay_s, sustain, release_s],
                            one_shot,
                            frame.c.note[2],
                            frame.c.voice_age + k as u64,
                            frame.c.note[3],
                        );
                    }
                }
                Resonator {
                    input,
                    freq_hz,
                    decay_s,
                    ..
                } if scalar[freq_hz as usize] && scalar[decay_s as usize] => {
                    let rate = frame.c.note[3];
                    let w = TAU * (finite(prior[freq_hz as usize][0]) / rate).clamp(0., 0.49);
                    let radius =
                        (-6.907755 / (finite(prior[decay_s as usize][0]).max(1e-5) * rate)).exp();
                    let (sin, cos) = w.sin_cos();
                    let st = &mut frame.nodes[frame.plan.slots[i]].data;
                    for (v, &x) in dest.iter_mut().zip(&prior[input as usize]) {
                        let re = radius * (cos * st[0] - sin * st[1]) + finite(x);
                        st[1] = radius * (sin * st[0] + cos * st[1]);
                        st[0] = re;
                        *v = re;
                    }
                }
                SongBeats => dest.copy_from_slice(&beats[..n]),
                SongSeconds => dest.copy_from_slice(&seconds[..n]),
                NoteAge => {
                    for (k, v) in dest.iter_mut().enumerate() {
                        *v = (age + k as u64) as f32 / frame.c.note[3];
                    }
                }
                Add(a, b) => {
                    for (k, v) in dest.iter_mut().enumerate() {
                        *v = prior[a as usize][k] + prior[b as usize][k];
                    }
                }
                Mul(a, b) => {
                    for (k, v) in dest.iter_mut().enumerate() {
                        *v = prior[a as usize][k] * prior[b as usize][k];
                    }
                }
                Sub(a, b) => {
                    for (k, v) in dest.iter_mut().enumerate() {
                        *v = prior[a as usize][k] - prior[b as usize][k];
                    }
                }
                Div(a, b) => {
                    for (k, v) in dest.iter_mut().enumerate() {
                        *v = prior[a as usize][k] / prior[b as usize][k];
                    }
                }
                _ => {
                    for (k, v) in dest.iter_mut().enumerate() {
                        *v = frame.eval_with(i, op, |j| prior[usize::from(j)][k]);
                    }
                }
            }
        }
        let [left, right] = frame.c.gains;
        for (k, pair) in mix[..n].iter_mut().enumerate() {
            pair[0] += finite(self.values[usize::from(p.out_left)][k]) * left;
            pair[1] += finite(self.values[usize::from(p.out_right)][k]) * right;
        }
    }
}

impl<B: Backend> Patch<B> {
    pub(super) fn render_tiles(
        &mut self,
        params: &[f32],
        ramps: &mut [Ramp],
        rate: f32,
        audio: &mut AudioBlock<'_>,
    ) -> bool {
        let Some(tiles) = self.tiles.as_mut() else {
            return false;
        };
        if audio.frames < 8
            || self.active_mask == 0
            || self.notes.iter().any(|n| {
                n.active != 0
                    && (n.pitch.remaining != 0
                        || n.choke_total != 0
                        || (n.gate == 0. && n.tail == u32::MAX))
            })
        {
            return false;
        }
        let factor = self.factor as usize;
        let ppq = CANONICAL_PPQ as f64;
        let ramping = ramps.iter().any(|r| r.remaining != 0);
        for offset in (0..audio.frames).step_by(WIDTH / factor) {
            let count = (audio.frames - offset).min(WIDTH / factor);
            let samples = count * factor;
            if ramping {
                for (r, values) in ramps.iter_mut().zip(&mut tiles.parameters) {
                    for step in values[..samples].chunks_exact_mut(factor) {
                        step.fill(r.value);
                        r.advance();
                    }
                }
            }
            let mut beats = [0.; WIDTH];
            let mut seconds = [0.; WIDTH];
            for k in 0..samples {
                let time =
                    (self.frame + (k / factor) as u64) as f64 + (k % factor) as f64 / factor as f64;
                beats[k] = ((self.transport.start_tick.0 as f64 + time * self.ticks_per_frame)
                    / ppq) as f32;
                seconds[k] = ((self.transport.start_frame as f64 + time) / f64::from(rate)) as f32;
            }
            let mut mix = [[0.; 2]; WIDTH];
            let mut mask = self.active_mask;
            while mask != 0 {
                let i = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let note = &mut self.notes[i];
                let pitch = note.pitch.value + self.bend;
                let hz = |pitch: f32| 440. * ((pitch - 69.) / 12.).exp2();
                let mut frame = StepContext {
                    p: &self.program,
                    plan: &self.plan,
                    assets: &self.assets,
                    s: &mut self.memory[i * self.plan.stride..(i + 1) * self.plan.stride],
                    nodes: &mut self.nodes[i * self.plan.nodes..(i + 1) * self.plan.nodes],
                    bands: &mut self.bands
                        [i * self.plan.wave_count..(i + 1) * self.plan.wave_count],
                    params,
                    c: Context {
                        note: [hz(pitch), note.velocity, note.gate, self.effective_rate],
                        voice: i as u16,
                        pitch,
                        target: hz(note.pitch.target + self.bend),
                        age: 0.,
                        voice_age: note.age,
                        beats: 0.,
                        seconds: 0.,
                        input: [0.; 2],
                        tempo: (self.ticks_per_frame * 60. * f64::from(rate) / ppq) as f32,
                        expression: &self.expression
                            [i * self.expression_stride..(i + 1) * self.expression_stride],
                        gains: note.gains,
                    },
                };
                let live_count = if note.gate == 0. {
                    count.min(note.tail.max(1) as usize)
                } else {
                    count
                };
                tiles.voice(
                    &mut frame,
                    ramping,
                    &beats,
                    &seconds,
                    note.age - note.start,
                    live_count * factor,
                    &mut mix,
                );
                note.age += (live_count * factor) as u64;
                if note.gate == 0. {
                    note.tail = note.tail.saturating_sub(live_count as u32);
                    if note.tail == 0 {
                        note.active = 0;
                        self.active_mask &= !(1 << i);
                    }
                }
            }
            for (k, sub) in mix[..samples].chunks_exact(factor).enumerate() {
                let pair = match sub {
                    [x] => *x,
                    [a, b] => {
                        self.down[0].push(*a);
                        let y = self.down[0].read(&self.coeff);
                        self.down[0].push(*b);
                        y
                    }
                    [a, b, c, d] => {
                        self.down[1].push(*a);
                        self.down[0].push(self.down[1].read(&self.coeff));
                        let y = self.down[0].read(&self.coeff);
                        self.down[1].push(*b);
                        self.down[1].push(*c);
                        self.down[0].push(self.down[1].read(&self.coeff));
                        self.down[1].push(*d);
                        y
                    }
                    _ => unreachable!(),
                };
                for (ch, out) in audio.outputs.iter_mut().enumerate() {
                    out[offset + k] = pair[ch % 2];
                }
            }
            self.frame += count as u64;
            self.clock += count as u64;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tiled_automation_and_release_match_scalar_state() {
        use PatchOp::*;
        for one_shot in [false, true] {
            let program = PatchProgram {
                state_f32_slots: 5,
                oversample: 4,
                ops: vec![
                    NoteFreq,
                    OscTriangle {
                        state_slot: 0,
                        freq: 0,
                    },
                    Param(ParamIdx(0)),
                    Mul(1, 2),
                    EnvAdsr {
                        state_slot: 1,
                        attack_s: 0.001,
                        decay_s: 0.002,
                        sustain: 0.6,
                        release_s: 0.001,
                        one_shot,
                    },
                    Mul(3, 4),
                    SongSeconds,
                    Add(5, 6),
                ],
                out_left: 5,
                out_right: 7,
                ..Default::default()
            };
            let mut tiled = VoicePatchKernel::new(NodeId(1), 48_000, program.clone()).unwrap();
            let mut scalar = VoicePatchKernel::new(NodeId(1), 48_000, program).unwrap();
            scalar.0.unit.tiles = None;
            let event = |sample_offset, kind| GestureEvent {
                sample_offset,
                kind,
            };
            let note = event(
                13,
                GestureKind::NoteOn {
                    voice_slot: 0,
                    voicing_id: DefId(2),
                    tone_id: DefId(2),
                    pitch_midi: 61.25,
                    velocity: 0.7,
                },
            );
            let off = event(
                31,
                GestureKind::NoteOff {
                    voice_slot: 0,
                    tone_id: DefId(2),
                    release_velocity: 0.,
                },
            );
            let automation = event(
                42,
                GestureKind::ParamLinearRamp {
                    param: ParamIdx(0),
                    target: 0.8,
                    duration_frames: 337,
                },
            );
            let expression = |offset, slot, value| {
                event(
                    offset,
                    GestureKind::VoiceExpression {
                        voice_slot: 0,
                        param: ParamIdx(slot),
                        value,
                    },
                )
            };
            let events = if one_shot {
                [
                    vec![note, expression(13, 0, 0.5), off, automation],
                    vec![],
                    vec![],
                    vec![],
                ]
            } else {
                [
                    vec![note, expression(13, 0, 0.5), automation],
                    vec![expression(16, 1, -0.3), expression(16, 4, 0.4)],
                    vec![off],
                    vec![],
                ]
            };
            for (b, events) in events.into_iter().enumerate() {
                let render = |k: &mut VoicePatchKernel| {
                    let mut l = [0.; 256];
                    let mut r = l;
                    k.process(
                        TransportSlice {
                            start_frame: 256 * b as u64,
                            frames: 256,
                            start_tick: ScoreTick(10000 * b as i64),
                            end_tick: ScoreTick(10000 * (b + 1) as i64),
                        },
                        &events,
                        &mut AudioBlock {
                            inputs: &[],
                            sidechain: &[],
                            outputs: &mut [&mut l, &mut r],
                            frames: 256,
                            sample_rate: 48_000,
                        },
                    );
                    (l.map(f32::to_bits), r.map(f32::to_bits))
                };
                assert_eq!(render(&mut tiled), render(&mut scalar));
                let snapshot = |k: &VoicePatchKernel| {
                    let mut bytes = vec![0; k.snapshot_byte_len()];
                    k.write_snapshot(48_000, &mut bytes).unwrap();
                    bytes
                };
                assert_eq!(snapshot(&tiled), snapshot(&scalar));
            }
        }
    }
}
