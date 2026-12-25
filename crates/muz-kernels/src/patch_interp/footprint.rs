//! The one table of what each instruction reads, owns and how its value
//! varies. Validation, the arena plan, the voice tail, tile eligibility and the
//! native code generator all read it, so a new `PatchOp` variant is described
//! once here; only the interpreter's `eval_with` and the code generator's
//! `lower`, which give each instruction its meaning, match on the variant.

use muz_types::{PatchOp, PatchProgram};

/// How an instruction's value varies over a run of samples with no events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Class {
    /// Known when the program is built: this value.
    Constant(f32),
    /// Fixed for a voice between events (note, tempo, held keys, expression).
    Voice,
    /// Device parameter `index`: fixed unless it is ramping.
    Param(usize),
    /// Advances every sample (note age, song position).
    Clock,
    /// A function of its input registers alone.
    Pure,
    /// Keeps state from one sample to the next.
    Stateful,
    /// Must run one sample at a time with the rest of the program: audio
    /// inputs, delay lines and sample readers.
    PerSample,
}

/// How long an envelope keeps a voice sounding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Tail {
    /// Seconds of release after the note ends.
    Release(f32),
    /// Seconds a one-shot envelope runs from the note's start.
    OneShot(f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Footprint {
    inputs: [u16; 5],
    count: u8,
    pub(crate) class: Class,
    /// State-arena slots the instruction owns, as `(first, count)`.
    pub(crate) state: Option<(u16, usize)>,
    /// Whether the instruction keeps a plan node.
    pub(crate) node: bool,
    /// The delay line the instruction reads or writes.
    pub(crate) delay: Option<u16>,
    /// Whether that line is a waveguide string, which owns its slot outright
    /// and is laid out after the state slots.
    pub(crate) string: bool,
    /// Whether the instruction keeps a wavetable band selection.
    pub(crate) band: bool,
    /// The note-expression slot the instruction reads.
    pub(crate) expression: Option<usize>,
    /// How long the instruction keeps its voice sounding, for envelopes.
    pub(crate) tail: Option<Tail>,
    /// A register read after every instruction has run, which may therefore
    /// name a later instruction.
    pub(crate) deferred: Option<u16>,
    /// Whether the instruction's constant operands are acceptable.
    pub(crate) constants_ok: bool,
}

impl Footprint {
    fn of(class: Class, inputs: &[u16]) -> Self {
        let mut all = [0; 5];
        all[..inputs.len()].copy_from_slice(inputs);
        Self {
            inputs: all,
            count: inputs.len() as u8,
            class,
            state: None,
            node: false,
            delay: None,
            string: false,
            band: false,
            expression: None,
            tail: None,
            deferred: None,
            constants_ok: true,
        }
    }
    /// A function of `inputs` alone.
    fn pure(inputs: &[u16]) -> Self {
        Self::of(Class::Pure, inputs)
    }
    /// Stateful, reading `inputs`.
    fn reads(inputs: &[u16]) -> Self {
        Self::of(Class::Stateful, inputs)
    }
    fn state(mut self, slot: u16, count: usize) -> Self {
        self.state = Some((slot, count));
        self
    }
    fn per_sample(mut self) -> Self {
        self.class = Class::PerSample;
        self
    }
    // An envelope: `release` seconds after its gate, or `one_shot` seconds
    // from the note's start when it is a one-shot.
    fn tail(mut self, is_one_shot: bool, release: f32, one_shot: f32) -> Self {
        self.tail = Some(if is_one_shot {
            Tail::OneShot(one_shot)
        } else {
            Tail::Release(release)
        });
        self
    }
    fn node(mut self, node: bool) -> Self {
        self.node = node;
        self
    }
    // Delay lines run one sample at a time.
    fn delay(mut self, slot: u16) -> Self {
        self.delay = Some(slot);
        self.per_sample()
    }
    fn when(mut self, ok: bool) -> Self {
        self.constants_ok &= ok;
        self
    }

    /// Registers the instruction reads while it runs; each must precede it.
    pub(crate) fn inputs(&self) -> &[u16] {
        &self.inputs[..usize::from(self.count)]
    }
}

/// The frequency ratio of a `detune` of `cents`, as every backend computes it.
#[inline]
pub(crate) fn detune_ratio(cents: f32) -> f32 {
    2f32.powf(cents / 1200.)
}

pub(crate) fn footprint(op: &PatchOp, p: &PatchProgram) -> Footprint {
    use PatchOp::*;
    let none = Footprint::reads(&[]);
    let voice = Footprint::of(Class::Voice, &[]);
    match *op {
        Const(x) => Footprint::of(Class::Constant(x), &[]),
        DetuneRatio { cents } => Footprint::of(Class::Constant(detune_ratio(cents)), &[]),
        Param(idx) => Footprint::of(Class::Param(usize::from(idx.0)), &[]),
        NoteFreq | NoteVelocity | NoteGate | TargetFreq | Tempo | SampleRate => voice,
        NoteExpr { slot } => Footprint {
            expression: Some(usize::from(slot)),
            ..voice
        },
        KeysHeld { .. } => voice.node(true),
        NoteAge | SongBeats | SongSeconds => Footprint::of(Class::Clock, &[]),
        AudioInL | AudioInR => Footprint::of(Class::PerSample, &[]),
        Add(a, b) | Sub(a, b) | Mul(a, b) | Div(a, b) | Pow(a, b) => Footprint::pure(&[a, b]),
        Tanh(x) | Abs(x) | Recip(x) | Exp2(x) | Log2(x) | Sqrt(x) => Footprint::pure(&[x]),
        Clip { src, min, max } => Footprint::pure(&[src]).when(min <= max),
        Clamp { src, min, max } => Footprint::pure(&[src, min, max]),
        NoiseWhite { state_slot } => none.state(state_slot, 1),
        OscSine { state_slot, freq } | OscSaw { state_slot, freq } => {
            Footprint::reads(&[freq]).state(state_slot, 1)
        }
        OscTriangle { state_slot, freq } => {
            Footprint::reads(&[freq]).state(state_slot, 1).node(true)
        }
        OscSquare {
            state_slot,
            freq,
            duty,
        } => Footprint::reads(&[freq, duty]).state(state_slot, 1),
        Osc {
            state_slot,
            waveform,
            freq,
            duty,
            fm,
            phase,
        } => Footprint::reads(&[freq, duty, fm, phase])
            .state(state_slot, 1)
            .node(true)
            .when(waveform <= 3),
        Wavetable {
            state_slot,
            table_idx,
            freq,
            position,
            warp_mode,
            warp,
        } => Footprint {
            band: true,
            ..Footprint::reads(&[freq, position, warp])
                .state(state_slot, 1)
                .when(usize::from(table_idx) < p.wavetables.len() && warp_mode <= 4)
        },
        Shape {
            state_slot,
            table_idx,
            src,
            adaa,
        } => Footprint::reads(&[src])
            .state(state_slot, 1)
            .node(adaa)
            .when(usize::from(table_idx) < p.shape_tables.len()),
        BowJunction {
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
        } => Footprint::reads(&[v_h, v_bow, force, v_hr, z_eff])
            .state(state_slot, 1)
            .node(true)
            // A non-finite friction constant would make `clamp` panic.
            .when([mu_s, mu_d, v0, noise].iter().all(|x| x.is_finite())),
        Resonator {
            state_slot,
            input,
            freq_hz,
            decay_s,
        } => Footprint::reads(&[input, freq_hz, decay_s])
            .state(state_slot, 1)
            .node(true),
        OnePoleLp {
            state_slot,
            input,
            cutoff_hz,
        }
        | OnePoleHp {
            state_slot,
            input,
            cutoff_hz,
        }
        | Allpass1 {
            state_slot,
            input,
            freq_hz: cutoff_hz,
        } => Footprint::reads(&[input, cutoff_hz]).state(state_slot, 1),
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
        } => Footprint::reads(&[input, cutoff_hz, q]).state(state_slot, 2),
        FilterNotch {
            state_slot,
            input,
            cutoff_hz,
            q,
        } => Footprint::reads(&[input, cutoff_hz, q])
            .state(state_slot, 1)
            .node(true),
        EnvAdsr {
            state_slot,
            attack_s,
            decay_s,
            release_s,
            one_shot,
            ..
        } => none.state(state_slot, 4).tail(
            one_shot,
            release_s.clamp(0., 30.),
            attack_s.clamp(0., 30.) + decay_s.clamp(0.0001, 60.),
        ),
        Mseg {
            state_slot,
            ref attack,
            ref release,
            one_shot,
            ..
        } => {
            let length = |segments: &[(f32, f32, f32)]| segments.iter().map(|e| e.0.max(0.)).sum();
            none.state(state_slot, 1)
                .node(true)
                .tail(one_shot, length(release), length(attack))
        }
        Slew {
            state_slot,
            input,
            rise_s,
            fall_s,
        } => Footprint::reads(&[input, rise_s, fall_s])
            .state(state_slot, 1)
            .node(true),
        Hold {
            state_slot,
            input,
            rate_hz,
        } => Footprint::reads(&[input, rate_hz])
            .state(state_slot, 1)
            .node(true),
        ZoneReader {
            state_slot,
            first_zone,
            zone_count,
            speed,
            channel,
        } => Footprint::reads(&[speed])
            .state(state_slot, 1)
            .node(true)
            .per_sample()
            .when(
                channel <= 2 && first_zone as usize + zone_count as usize <= p.sample_zones.len(),
            ),
        WaveguideString {
            delay_slot,
            excite,
            freq_hz,
            feedback,
            damping,
        } => Footprint {
            string: true,
            ..Footprint::reads(&[excite, freq_hz, feedback, damping]).delay(delay_slot)
        },
        DelayRead {
            delay_slot,
            delay_s,
            max_s,
            interp,
        } => Footprint::reads(&[delay_s])
            .delay(delay_slot)
            .node(matches!(interp, 1 | 2))
            .when((0. ..=super::MAX_DELAY_READ_S).contains(&max_s) && interp <= 2),
        DelayWrite {
            delay_slot,
            input,
            feedback,
            damping,
        } => {
            let mut f = Footprint::reads(&[feedback, damping]).delay(delay_slot);
            f.deferred = Some(input);
            f
        }
    }
}

/// What a whole program needs, read from the table: arena sizes and how long
/// its envelopes keep a voice sounding.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Needs {
    /// Device parameters read: one past the highest index.
    pub(crate) params: usize,
    /// Note-expression slots read: one past the highest slot.
    pub(crate) expression: usize,
    /// Delay lines read or written: one past the highest slot.
    pub(crate) lines: usize,
    /// Whether any delay line is a waveguide string.
    pub(crate) strings: bool,
    /// The longest release of an envelope that follows its gate, in seconds.
    pub(crate) release: f32,
    /// The longest one-shot envelope, in seconds.
    pub(crate) one_shot: f32,
}

pub(crate) fn needs(p: &PatchProgram) -> Needs {
    let mut n = Needs::default();
    for op in &p.ops {
        let f = footprint(op, p);
        if let Class::Param(index) = f.class {
            n.params = n.params.max(index + 1);
        }
        if let Some(slot) = f.expression {
            n.expression = n.expression.max(slot + 1);
        }
        if let Some(slot) = f.delay {
            n.lines = n.lines.max(usize::from(slot) + 1);
        }
        n.strings |= f.string;
        match f.tail {
            Some(Tail::Release(s)) => n.release = n.release.max(s),
            Some(Tail::OneShot(s)) => n.one_shot = n.one_shot.max(s),
            None => {}
        }
    }
    n
}
